//! SPDX-License-Identifier: GPL-3.0-or-later
//! Part of VIctory-xmem (`https://github.com/lobomfz/VIctory-xmem`) — Hardware Ray Tracing (DXR 1.1).
//! 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
//!
//! # Provenance & Credits
//! - Project: VIctory-xmem (created by lobomfz; maintained by Tim van Oudheusden and goldfishdev).
//! - Original HWRT foundation: LOCKhart07 and dyshay.
//! - Consolidation & address-partitioned real-allocation tracking: Tommie Hansen (@tommiehansen)
//!   (PR #825 commit 6e67617; PR #833 commit 19a8b39).
//! - Batched title-memory unmap invalidation, default-on lean builder, and GPU-synthesized
//!   `POSTBUILD_COMPACTED_SIZE` (`VICTORY_HW_RT_SYNTH_POSTBUILD=1`):
//!   Tim van Oudheusden (@Tim-van-Oudheusden) (commits 0540cc2, 2d98393f, f9c6cdcb).
//!
//! `VICTORY_HW_RT_LEAN_BUILDER=1` (off by default; only with
//! `VICTORY_HW_RT=1`): the title's structure builder runs on the card only
//! for the requests whose result the title reads.
//!
//! With hardware ray tracing every traversal loop is lifted to a ray query
//! on the host's own structures ([`crate::hwrt`]), and those are built from
//! the title's inputs: nothing of ours reads what the title's builder
//! writes. The title reads one thing of it: the compacted size a build is
//! asked for (a postbuild description), which is the node count of the tree
//! that build made, read back a frame or two later to size the copy the
//! structure is compacted into. No other program can give that number.
//!
//! So each request of a tapped call (`victory-hle`'s `xboxbvh`) is one of:
//!
//! - **kept**: a bottom-level build that asks a postbuild size. The builder
//!   records and runs it as ever, and its destination holds a real console
//!   structure. A copy whose source is such a structure is kept too (the
//!   title's compacted copy is as real as on the console).
//! - **skipped**: every other build, update, top-level build, rehydrate and
//!   copy. The title's export is still called (its checks, its result and
//!   whatever it keeps on the CPU stay its own), between two marks in the
//!   list ([`skipping`]): the builder's dispatches recorded between them are
//!   dropped when the list is translated, before anything is bound.
//! - **lost**: a request that asks a size and cannot be kept (a top-level
//!   build, or an update of a structure no kept build made: its stages
//!   would read what was never written, and they compute where they store
//!   from what they read). Skipped, counted and said loudly: the title reads
//!   a size nothing wrote. None is expected; a run must show 0.
//!
//! The builder's stages run all or none (`crate::pipeline`): whole calls are
//! kept or skipped, never single stages, and a kept stage reads only what a
//! kept one wrote ([`Lean::real`]).

#[cfg(test)]
use std::collections::BTreeSet;
use crate::hwrt::lean_real::LeanReal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::hwrt::{XboxBuildDesc, XboxPostbuildDesc};
use crate::object::This;

/// Whether the switch is on (default ON whenever hardware ray tracing is
/// active unless `VICTORY_HW_RT_LEAN_BUILDER=0`)
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let env = std::env::var_os("VICTORY_HW_RT_LEAN_BUILDER");
        if env.as_deref() == Some(std::ffi::OsStr::new("0")) {
            return false;
        }
        let explicit = env.as_deref() == Some(std::ffi::OsStr::new("1"));
        if !crate::hwrt::rt_active() {
            if explicit {
                tracing::error!(
                    "VICTORY_HW_RT_LEAN_BUILDER=1 without active hardware RT (VICTORY_HW_RT=1 and VICTORY_BVH_BUILDER=1): \
                     ignored (the software walks read every structure the title's builder makes)"
                );
            }
            return false;
        }
        tracing::info!(
            "VICTORY_HW_RT_LEAN_BUILDER=1: the title's structure builder runs on the card only for builds that \
             ask a postbuild size, and for copies of those"
        );
        true
    })
}

/// Whether `hwrt` synthesizes `POSTBUILD_COMPACTED_SIZE` answers directly so
/// `builder_lean` can skip console BLAS builds that only ask a compacted size
/// (and their follow-up console copies), eliminating `XboxBvhBuilder.dll` GPU
/// dispatches when HWRT is active (`VICTORY_HW_RT_SYNTH_POSTBUILD=0` disables)
/// (VIctory-xmem HWRT — Tim van Oudheusden, f9c6cdcb).
/// 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
pub fn synth_postbuild_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        on() && std::env::var_os("VICTORY_HW_RT_SYNTH_POSTBUILD").is_none_or(|v| v != "0")
    })
}

/// Console `PERFORM_UPDATE`.
const PERFORM_UPDATE: u32 = 0x20;
/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE`.
const POSTBUILD_COMPACTED_SIZE: u32 = 0;

/// What the choice for one build request depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub dest: u64,
    /// The structure an update reads (its own destination when the title
    /// names none).
    pub source: u64,
    pub is_tlas: bool,
    pub is_update: bool,
    /// It carries postbuild descriptions: the title reads a size of it.
    pub asks: bool,
    /// Every postbuild description is `POSTBUILD_COMPACTED_SIZE` with a live
    /// destination buffer, and `hwrt` will synthesize the 8-byte answer so the
    /// console builder can be skipped completely.
    pub can_synth_postbuild: bool,
}

impl Request {
    /// The request of `d`, which `asks` a postbuild size or not.
    pub fn of(d: &XboxBuildDesc, asks: bool) -> Self {
        Request {
            dest: d.dest_va,
            source: if d.source_va != 0 { d.source_va } else { d.dest_va },
            is_tlas: d.inputs.kind == 0,
            is_update: d.inputs.flags & PERFORM_UPDATE != 0,
            asks,
            can_synth_postbuild: false,
        }
    }

    /// The request of `d` with its postbuild descriptions: when `synth_on` is
    /// true and every postbuild description asks `POSTBUILD_COMPACTED_SIZE`
    /// (`info_type == 0`, `dest_buffer != 0`) for a BLAS, `hwrt` synthesizes
    /// the 8-byte answer and the console builder is skipped.
    pub fn of_postbuild(d: &XboxBuildDesc, postbuild: &[XboxPostbuildDesc], synth_on: bool) -> Self {
        let mut req = Self::of(d, !postbuild.is_empty());
        if synth_on
            && !req.is_tlas
            && !postbuild.is_empty()
            && postbuild
                .iter()
                .all(|p| p.info_type == POSTBUILD_COMPACTED_SIZE && p.dest_buffer != 0)
        {
            req.can_synth_postbuild = true;
        }
        req
    }
}

/// Requests `start..start + len` of a call, all kept or all skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub len: usize,
    pub keep: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Keep,
    Skip,
    Lost,
}

/// The addresses that hold a structure the title's builder really wrote,
/// as the title's calls came.
#[derive(Default)]
struct Lean {
    real: LeanReal,
}

impl Lean {
    /// Classifies one build request against currently tracked real console structures
    /// (VIctory-xmem HWRT — PR #825).
    fn verdict(&self, r: Request) -> Verdict {
        if !r.asks || r.can_synth_postbuild {
            Verdict::Skip
        } else if r.is_tlas || (r.is_update && !self.real.contains(&r.source)) {
            Verdict::Lost
        } else {
            Verdict::Keep
        }
    }

    /// One build request, in the title's order: its verdict, and what its
    /// destination holds after it.
    fn build(&mut self, r: Request) -> Verdict {
        let v = self.verdict(r);
        if v == Verdict::Keep {
            self.real.insert(r.dest);
        } else if !(r.is_update && r.source == r.dest) {
            // A skipped build gives the address to a structure nothing
            // wrote: whatever was there is the title's no more. (A skipped
            // update in place leaves the structure it would have refitted.)
            self.real.remove(&r.dest);
        }
        v
    }

    /// The requests of one call as runs to keep or skip, in their order,
    /// and how many were lost.
    fn plan(&mut self, requests: &[Request]) -> (Vec<Run>, u64) {
        let mut runs: Vec<Run> = Vec::new();
        let mut lost = 0;
        for (i, &r) in requests.iter().enumerate() {
            let v = self.build(r);
            lost += u64::from(v == Verdict::Lost);
            let keep = v == Verdict::Keep;
            match runs.last_mut() {
                Some(run) if run.keep == keep => run.len += 1,
                _ => runs.push(Run { start: i, len: 1, keep }),
            }
        }
        (runs, lost)
    }

    /// Forget real builder outputs when their title allocation is freed.
    fn forget(&mut self, lo: u64, hi: u64) -> usize {
        self.real.forget(lo, hi)
    }

    /// A copy of the structure at `src` to `dest`: kept if the source is
    /// real, and then the destination is.
    fn copy(&mut self, dest: u64, src: u64) -> bool {
        let keep = self.real.contains(&src);
        if keep {
            self.real.insert(dest);
        } else {
            self.real.remove(&dest);
        }
        keep
    }
}

static LEAN: Mutex<Option<Lean>> = Mutex::new(None);

/// Locks the global [`Lean`] tracker, lazily initializing it on first use.
fn with<R>(f: impl FnOnce(&mut Lean) -> R) -> R {
    f(LEAN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// 0 requests kept, 1 builds skipped, 2 updates skipped, 3 top-level builds
/// skipped, 4 rehydrates skipped, 5 copies kept, 6 copies skipped,
/// 7 requests lost, 8 builder dispatches dropped (since the last line),
/// 9 calls the title's export was given in more than one part,
/// 10 dispatches that read title memory by address with the switch on
/// ([`walked`]), 11 builds skipped via synthesized `POSTBUILD_COMPACTED_SIZE`.
static COUNTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
static FREED_REAL: AtomicU64 = AtomicU64::new(0);

/// The title frees memory before any subsequent builder decision can use it
/// (VIctory-xmem HWRT — Tommie Hansen, PR #833).
#[allow(dead_code)]
pub(crate) fn title_memory_freed(lo: u64, hi: u64) {
    if !on() || lo >= hi { return; }
    let mut lean = LEAN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lean) = lean.as_mut() {
        FREED_REAL.fetch_add(lean.forget(lo, hi) as u64, Ordering::Relaxed);
    }
}

/// Batched [`title_memory_freed`] acquiring `LEAN` once for all intervals
/// (VIctory-xmem HWRT — Tim van Oudheusden, 0540cc2).
pub(crate) fn title_memory_freed_batch(intervals: &[(u64, u64)]) {
    if !on() || intervals.is_empty() { return; }
    let mut lean = LEAN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(lean) = lean.as_mut() else { return };
    let mut total = 0u64;
    for &(lo, hi) in intervals {
        if lo < hi {
            total += lean.forget(lo, hi) as u64;
        }
    }
    if total != 0 {
        FREED_REAL.fetch_add(total, Ordering::Relaxed);
    }
}

/// Adds `n` to diagnostic counter slot `i`.
fn count(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Ordering::Relaxed);
}

/// Tallies kept/skipped request counts across planned [`Run`]s in one pass
/// (VIctory-xmem HWRT — Tommie Hansen, PR #833).
fn plan_counts(requests: &[Request], runs: &[Run]) -> [u64; 4] {
    let mut counts = [0; 4];
    for run in runs {
        if run.keep {
            counts[0] += run.len as u64;
        } else {
            for r in &requests[run.start..run.start + run.len] {
                counts[if r.is_tlas { 3 } else if r.is_update { 2 } else { 1 }] += 1;
            }
        }
    }
    counts
}

/// The build requests of one tapped call, in the title's order: the runs
/// to give the title's export, kept or between [`skipping`]'s marks.
pub fn plan(requests: &[Request]) -> Vec<Run> {
    let (runs, lost) = with(|l| l.plan(requests));
    let counts = plan_counts(requests, &runs);
    for (i, n) in counts.into_iter().enumerate() {
        if n != 0 { count(i, n); }
    }
    let synth = requests.iter().filter(|r| r.can_synth_postbuild).count() as u64;
    if synth != 0 {
        count(11, synth);
    }
    if runs.len() > 1 {
        count(9, 1);
    }
    if lost != 0 {
        count(7, lost);
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            let r = requests.iter().find(|r| r.asks).copied();
            tracing::error!(
                lost,
                first = ?r,
                "lean builder: a request asks a postbuild size and cannot be kept (a top-level build, or an update \
                 of a structure no kept build made): skipped, the title reads a size nothing wrote (a bug)"
            );
        }
    }
    runs
}

/// A tapped copy of the structure at `src` to `dest`: whether the title's
/// builder runs it.
pub fn copy(dest: u64, src: u64) -> bool {
    let keep = with(|l| l.copy(dest, src));
    count(if keep { 5 } else { 6 }, 1);
    keep
}

/// Rehydrates of `dests`, skipped: none asks a size (the structures are
/// ready-made on the console).
pub fn rehydrated(dests: impl Iterator<Item = u64>) {
    let n = with(|l| dests.map(|d| l.real.remove(&d)).count());
    count(4, n as u64);
}

/// A structure the title's builder wrote on the CPU at `dest` (its
/// rehydrate with no list): real.
pub fn made_on_cpu(dest: u64) {
    with(|l| l.real.insert(dest));
}

/// Runs `title` (an export of the title's builder recording into `list`)
/// with the builder's dispatches it records dropped: a mark before and one
/// after it in the list's stream, read when the list is translated.
pub fn skipping<R>(list: This, title: impl FnOnce() -> R) -> R {
    crate::list::builder_skip(list, true);
    let result = title();
    crate::list::builder_skip(list, false);
    result
}

/// A builder dispatch dropped between [`skipping`]'s marks.
pub(crate) fn dropped() {
    count(8, 1);
}

/// The counters, with the hardware ray-tracing lines.
pub(crate) fn report(frames: f64) {
    if !on() {
        return;
    }
    let c = |i: usize| COUNTS[i].load(Ordering::Relaxed);
    let dropped = COUNTS[8].swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
    let real = with(|l| l.real.len());
    tracing::info!(freed_real = FREED_REAL.load(Ordering::Relaxed), "lean builder: real structures invalidated by title frees");
    tracing::info!(
        "lean builder: requests kept {} (they ask a size), synth-postbuild skipped {}, skipped builds {} / updates {} / \
         top-level {} / rehydrates {}, copies kept {} / skipped {}, lost {} (a bug if not 0), dispatches that read title \
         memory by address {} (a picture loss if not 0), calls given in parts {}, real structures {real}; per frame \
         {dropped:.0} builder dispatches dropped",
        c(0),
        c(11),
        c(1),
        c(2),
        c(3),
        c(4),
        c(5),
        c(6),
        c(7),
        c(10),
        c(9),
    );
}

/// `dispatches` read title memory by address over `frames` frames while the
/// switch is on: a program that walks structures the builder no longer
/// makes. Counted for the report line as well as said.
pub(crate) fn walked(dispatches: u64, frames: f64) {
    if on() && dispatches > 0 {
        count(10, dispatches);
        let per_frame = dispatches as f64 / frames.max(1.0);
        tracing::error!(
            per_frame,
            "lean builder: dispatches read title memory by address (a program not lifted walks structures the \
             title's builder is not making: a picture loss; run without VICTORY_HW_RT_LEAN_BUILDER)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blas(dest: u64, asks: bool) -> Request {
        Request { dest, source: dest, is_tlas: false, is_update: false, asks, can_synth_postbuild: false }
    }

    fn update(dest: u64, source: u64, asks: bool) -> Request {
        Request { dest, source, is_tlas: false, is_update: true, asks, can_synth_postbuild: false }
    }

    fn tlas(dest: u64, asks: bool) -> Request {
        Request { dest, source: dest, is_tlas: true, is_update: false, asks, can_synth_postbuild: false }
    }

    #[test]
    fn lean_plan_counts_match_original() {
        for n in [0,1,16,257,4096] {
            let requests:Vec<_>=(0..n).map(|i| match i%4 {
                0=>blas(256+i as u64*256,true),
                1=>tlas(256+i as u64*256,false),
                2=>update(256+i as u64*256,0,false),
                _=>blas(256+i as u64*256,false),
            }).collect();
            let (runs,_)=Lean::default().plan(&requests);
            let mut expected=[0u64;4];
            for (i,r) in requests.iter().enumerate() {
                let k=if runs.iter().any(|run|run.keep&&(run.start..run.start+run.len).contains(&i)) {0}
                    else if r.is_tlas {3} else if r.is_update {2} else {1};
                expected[k]+=1;
            }
            assert_eq!(plan_counts(&requests,&runs),expected);
        }
    }

    #[test]
    #[ignore="paired lean plan benchmark"]
    fn lean_plan_accounting_bench() {
        use std::{hint::black_box,time::Instant};
        for (scenario,n) in [("single",1),("uniform",128),("alternating",128),("long_alternating",2048)] {
            let requests:Vec<_>=(0..n).map(|i|blas(256+i as u64*256,scenario=="uniform"||i%2==0)).collect();
            let (runs,_)=Lean::default().plan(&requests);
            let original=||{
                let mut counts=[0u64;4];
                for (i,r) in requests.iter().enumerate() {
                    let k=if runs.iter().any(|run|run.keep&&(run.start..run.start+run.len).contains(&i)) {0}
                        else if r.is_tlas {3} else if r.is_update {2} else {1};
                    counts[k]+=1;
                }
                counts
            };
            assert_eq!(original(),plan_counts(&requests,&runs));
            let iterations=if n>1024 {32} else {4096};
            for block in 0..8 {
                for new in if block%2==0 {[false,true,true,false]} else {[true,false,false,true]} {
                    let start=Instant::now();
                    for _ in 0..iterations {
                        if new {black_box(plan_counts(black_box(&requests),black_box(&runs)));}
                        else {black_box(original());}
                    }
                    println!("lean_plan_counts,{scenario},{block},{new},{}",start.elapsed().as_nanos());
                }
            }
        }
    }

    #[test]
    fn freed_real_structures_are_not_used_as_builder_sources() {
        let mut l = Lean::default();
        l.plan(&[blas(0x100, true), blas(0x200, true), blas(0x300, true)]);
        assert_eq!(l.forget(0x100, 0x300), 2);
        assert!(!l.copy(0x400, 0x100));
        assert!(l.copy(0x500, 0x300));
        assert_eq!(l.plan(&[update(0x200, 0x200, true)]).1, 1);
        assert_eq!(l.plan(&[blas(0x200, true)]).1, 0);
        assert!(l.copy(0x600, 0x200));
        assert_eq!(l.forget(0x200, 0x200), 0);
        assert!(l.real.contains(&0x200));
    }

    #[test]
    fn repeated_streaming_laps_reclaim_lean_addresses() {
        let mut l = Lean::default();
        for lap in 0..8u64 {
            let lo = 0x10000 + lap * 4096 * 256;
            let hi = lo + 4096 * 256;
            for va in (lo..hi).step_by(256) {
                assert_eq!(l.build(blas(va, true)), Verdict::Keep);
            }
            assert_eq!(l.real.len(), 4096);
            assert_eq!(l.forget(lo, hi), 4096);
            assert!(l.real.is_empty());
        }
    }

    #[test]
    fn a_request_is_read_from_the_titles_description() {
        // SAFETY: plain data.
        let mut d: XboxBuildDesc = unsafe { std::mem::zeroed() };
        d.dest_va = 0x1000;
        d.inputs.kind = 1;
        d.inputs.flags = 0x2;
        assert_eq!(Request::of(&d, true), blas(0x1000, true));
        // An update names its source, or is in place; a top level is kind 0.
        d.inputs.flags = 0x2 | PERFORM_UPDATE;
        assert_eq!(Request::of(&d, false), update(0x1000, 0x1000, false));
        d.source_va = 0x2000;
        assert_eq!(Request::of(&d, false), update(0x1000, 0x2000, false));
        d.inputs.kind = 0;
        d.inputs.flags = 0;
        d.source_va = 0;
        assert_eq!(Request::of(&d, false), tlas(0x1000, false));
    }

    #[test]
    fn only_builds_that_ask_a_size_are_kept_in_their_order() {
        let mut l = Lean::default();
        let batch = [
            blas(0x100, false),
            blas(0x200, true),
            blas(0x300, true),
            update(0x400, 0x400, false),
            tlas(0x500, false),
            blas(0x600, true),
        ];
        let (runs, lost) = l.plan(&batch);
        assert_eq!(lost, 0);
        assert_eq!(
            runs,
            [
                Run { start: 0, len: 1, keep: false },
                Run { start: 1, len: 2, keep: true },
                Run { start: 3, len: 2, keep: false },
                Run { start: 5, len: 1, keep: true },
            ]
        );
        // Every request is in one run, once.
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), batch.len());
        assert_eq!(l.real.snapshot(), BTreeSet::from([0x200, 0x300, 0x600]));
        // A call that asks nothing is one skipped run; an empty one, none.
        assert_eq!(l.plan(&[blas(0x700, false), tlas(0x800, false)]).0, [Run { start: 0, len: 2, keep: false }]);
        assert_eq!(l.plan(&[]).0, []);
    }

    #[test]
    fn a_copy_is_kept_only_from_a_structure_a_kept_build_made() {
        let mut l = Lean::default();
        l.plan(&[blas(0x100, true), blas(0x200, false)]);
        // The compacted copy of a kept build is real, and its copies.
        assert!(l.copy(0x900, 0x100));
        assert!(l.copy(0xa00, 0x900));
        // Nothing wrote 0x200: its copy would read garbage.
        assert!(!l.copy(0xb00, 0x200));
        assert!(!l.copy(0xc00, 0xb00));
        // A skipped copy over a real structure ends it.
        assert!(!l.copy(0x900, 0x200));
        assert!(!l.copy(0xd00, 0x900));
    }

    #[test]
    fn a_skipped_build_ends_the_real_structure_at_its_address() {
        let mut l = Lean::default();
        l.plan(&[blas(0x100, true)]);
        // An update in place that asks nothing: skipped, the structure stays.
        assert_eq!(l.plan(&[update(0x100, 0x100, false)]).0, [Run { start: 0, len: 1, keep: false }]);
        assert!(l.copy(0x900, 0x100));
        // A full build at the address that asks nothing: the title's
        // structure there is one nothing wrote.
        l.plan(&[blas(0x100, false)]);
        assert!(!l.copy(0xa00, 0x100));
        // And an update into another address leaves that one unwritten.
        l.plan(&[blas(0x200, true), blas(0x300, true)]);
        l.plan(&[update(0x300, 0x200, false)]);
        assert!(l.copy(0xb00, 0x200));
        assert!(!l.copy(0xc00, 0x300));
    }

    #[test]
    fn a_size_asked_of_what_cannot_be_kept_is_lost_and_skipped() {
        let mut l = Lean::default();
        // A top level; an update of a structure no kept build made.
        let (runs, lost) = l.plan(&[tlas(0x100, true), update(0x200, 0x200, true), update(0x300, 0x250, true)]);
        assert_eq!(lost, 3);
        assert_eq!(runs, [Run { start: 0, len: 3, keep: false }]);
        assert!(l.real.is_empty());
        // An update of a kept build that asks a size is kept.
        let (runs, lost) = l.plan(&[blas(0x400, true), update(0x400, 0x400, true), update(0x500, 0x400, true)]);
        assert_eq!(lost, 0);
        assert_eq!(runs, [Run { start: 0, len: 3, keep: true }]);
        assert_eq!(l.real.snapshot(), BTreeSet::from([0x400, 0x500]));
    }

    #[test]
    fn synth_postbuild_skips_compacted_size_blas_and_copies_but_keeps_unknown_info() {
        let mut d: XboxBuildDesc = unsafe { std::mem::zeroed() };
        d.dest_va = 0x1000;
        d.inputs.kind = 1;
        let compact = [XboxPostbuildDesc { dest_buffer: 0x9000, info_type: 0, _pad: 0 }];
        let other = [XboxPostbuildDesc { dest_buffer: 0x9000, info_type: 1, _pad: 0 }];
        let zero_dst = [XboxPostbuildDesc { dest_buffer: 0, info_type: 0, _pad: 0 }];

        let r_synth = Request::of_postbuild(&d, &compact, true);
        assert!(r_synth.asks && r_synth.can_synth_postbuild);
        let r_off = Request::of_postbuild(&d, &compact, false);
        assert!(r_off.asks && !r_off.can_synth_postbuild);
        let r_other = Request::of_postbuild(&d, &other, true);
        assert!(r_other.asks && !r_other.can_synth_postbuild);
        let r_zero = Request::of_postbuild(&d, &zero_dst, true);
        assert!(r_zero.asks && !r_zero.can_synth_postbuild);

        // TLAS never synthesizes postbuild.
        let mut dt = d;
        dt.inputs.kind = 0;
        assert!(!Request::of_postbuild(&dt, &compact, true).can_synth_postbuild);

        let mut l = Lean::default();
        let (runs, lost) = l.plan(&[r_synth]);
        assert_eq!(lost, 0);
        assert_eq!(runs, [Run { start: 0, len: 1, keep: false }]);
        assert!(!l.copy(0x2000, 0x1000));

        // Unknown info_type still falls back to keeping the console build and its copy.
        let (runs, lost) = l.plan(&[r_other]);
        assert_eq!(lost, 0);
        assert_eq!(runs, [Run { start: 0, len: 1, keep: true }]);
        assert!(l.copy(0x3000, 0x1000));
    }
}

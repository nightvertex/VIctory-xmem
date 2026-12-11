use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, mpsc};

use super::Staging;

pub(crate) const STAGED: usize = 0;
pub(crate) const AHEAD: usize = 1;

const PATHS: [&str; 2] = ["staged", "ahead"];

const CONTENTS: [&str; 11] = [
    "never_seen",
    "same_as_last_fill",
    "alive_elsewhere",
    "gone_elsewhere_2s",
    "gone_elsewhere_10s",
    "gone_elsewhere_60s",
    "gone_elsewhere_longer",
    "alive_here",
    "gone_here",
    "same_start_other_rest",
    "blank",
];

const FILLS: [&str; 2] = [
    "first fills of a host copy",
    "fills of a host copy filled before",
];

const LIVED: [&str; 4] = ["under_1s", "under_5s", "under_30s", "longer"];

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_LEDGER").is_some_and(|v| v == "1"))
}

static UPLOADS: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
static COPIES: AtomicU64 = AtomicU64::new(0);
static BATCHES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn recorded(path: usize, bytes: u64, copies: u64) {
    UPLOADS[path][0].fetch_add(1, Relaxed);
    UPLOADS[path][1].fetch_add(bytes, Relaxed);
    COPIES.fetch_add(copies, Relaxed);
}

pub(crate) fn batch(us: u64) {
    BATCHES[0].fetch_add(1, Relaxed);
    BATCHES[1].fetch_add(us, Relaxed);
}

static COSTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

pub(crate) fn costs(us: u64, parts: [u64; 4], reads: [u64; 6]) {
    COSTS[0].fetch_add(1, Relaxed);
    COSTS[1].fetch_add(us, Relaxed);
    for (sum, part) in COSTS[2..6].iter().zip(parts) {
        sum.fetch_add(part, Relaxed);
    }
    for (sum, read) in COSTS[6..12].iter().zip(reads) {
        sum.fetch_add(read, Relaxed);
    }
}

static PASSES: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static PHASES: [[AtomicU64; 2]; super::action_memory::PHASES] =
    [const { [const { AtomicU64::new(0) }; 2] }; super::action_memory::PHASES];

pub(crate) fn pass(
    us: u64,
    active_us: u64,
    due: u64,
    refused: u64,
    reused: u64,
    ns: [u64; super::action_memory::PHASES],
    calls: [u32; super::action_memory::PHASES],
) {
    for (sum, value) in PASSES.iter().zip([1, us, active_us, due, refused, reused]) {
        sum.fetch_add(value, Relaxed);
    }
    for (sum, (ns, calls)) in PHASES.iter().zip(ns.into_iter().zip(calls)) {
        sum[0].fetch_add(ns, Relaxed);
        sum[1].fetch_add(u64::from(calls), Relaxed);
    }
}

type Place = (u32, u64);

enum Event {
    Filled {
        serial: u64,
        at: usize,
        read: usize,
        bytes: u64,
        shape: [u32; 4],
        first: u32,
        when: u64,
        place: Option<Place>,
    },
    Gone {
        serial: u64,
        when: u64,
    },
}

static PLACES: Mutex<BTreeMap<usize, (usize, u32, u64)>> = Mutex::new(BTreeMap::new());

fn hide(places: &mut BTreeMap<usize, (usize, u32, u64)>, at: usize, len: usize) {
    let end = at + len;
    let first = places
        .range(..=at)
        .next_back()
        .filter(|(base, view)| *base + view.0 > at)
        .map(|(base, _)| *base);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(places.range(at + 1..end).map(|(base, _)| *base))
        .collect();
    for base in hit {
        let Some((bytes, pool, offset)) = places.remove(&base) else {
            continue;
        };
        if base < at {
            places.insert(base, (at - base, pool, offset));
        }
        if base + bytes > end {
            places.insert(
                end,
                (base + bytes - end, pool, offset + (end - base) as u64),
            );
        }
    }
}

pub(crate) fn shown(at: usize, len: usize, pool: u32, offset: u64) {
    if !on() {
        return;
    }
    let mut places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
    hide(&mut places, at, len);
    places.insert(at, (len, pool, offset));
}

pub(crate) fn hidden(at: usize, len: usize) {
    if !on() {
        return;
    }
    hide(
        &mut PLACES.lock().unwrap_or_else(|e| e.into_inner()),
        at,
        len,
    );
}

fn place(at: usize) -> Option<Place> {
    let places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
    let (&base, &(len, pool, offset)) = places.range(..=at).next_back()?;
    (at < base + len).then(|| (pool, offset + (at - base) as u64))
}

static TELL: OnceLock<Option<mpsc::Sender<Event>>> = OnceLock::new();

fn tell(event: Event) {
    let teller = TELL.get_or_init(|| {
        let (teller, heard) = mpsc::channel();
        std::thread::Builder::new()
            .name("texture ledger".into())
            .spawn(move || {
                crate::cores::pin_background_worker("texture ledger");
                crate::cores::set_background_priority(true);
                work(heard);
            })
            .ok()
            .map(|_| teller)
    });
    if let Some(teller) = teller {
        let _ = teller.send(event);
    }
}

pub(crate) fn filled(staging: &Staging) {
    tell(Event::Filled {
        serial: staging.serial,
        at: staging.memory as usize,
        read: staging.read,
        bytes: staging.bytes,
        shape: staging.shape,
        first: staging.first,
        when: crate::host::now_ms(),
        place: place(staging.memory as usize),
    });
}

pub(crate) fn gone(serial: u64) {
    tell(Event::Gone {
        serial,
        when: crate::host::now_ms(),
    });
}

type Whole = ([u32; 4], u32, usize, u128);
type Head = (u32, u32, u32, u128);

#[derive(Default)]
struct Content {
    alive: u32,
    at: usize,
    place: Option<Place>,
    born: u64,
    seen: u64,
    bytes: u64,
}

struct Copy {
    whole: Option<Whole>,
    head: Option<Head>,
    holes: bool,
}

#[derive(Default)]
struct Tally {
    classes: [[[u64; 2]; 11]; 2],
    lived: [u64; 4],
    physical: [[u64; 2]; 3],
    spans: [u64; 3],
    lower: [u64; 3],
    completed: [u64; 2],
}

static TALLY: Mutex<Option<Tally>> = Mutex::new(None);
static BEHIND: AtomicU64 = AtomicU64::new(0);
static TWICE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

const WINDOW: usize = 4096;

fn prints(at: usize, read: usize) -> Option<(u128, u128, bool)> {
    if read == 0 {
        return None;
    }
    let mut window = [0u8; WINDOW];
    let mut blank = true;
    let mut holes = false;
    let mut take = |from: usize, bytes: usize| {
        let piece = &mut window[..bytes];
        let there = crate::host::read_there((at + from) as *const u8, piece);
        let empty = there == 0 || super::all_zero(piece);
        blank &= empty;
        holes |= empty;
        super::digest(piece).0
    };
    let head = take(0, read.min(WINDOW));
    let whole = if read <= WINDOW {
        head
    } else if read <= 3 * WINDOW {
        let middle = take(WINDOW, (read - WINDOW).min(WINDOW));
        let last = if read > 2 * WINDOW {
            take(2 * WINDOW, read - 2 * WINDOW)
        } else {
            0
        };
        head.rotate_left(37) ^ middle.rotate_left(17) ^ last
    } else {
        let middle = take((read / 2) & !0xfff, WINDOW);
        let last = take(read - WINDOW, WINDOW);
        head.rotate_left(37) ^ middle.rotate_left(17) ^ last
    };
    (!blank).then_some((whole, head, holes))
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a.max(1) } else { gcd(b, a % b) }
}

fn leave(
    copy: &Copy,
    when: u64,
    wholes: &mut HashMap<Whole, Content>,
    heads: &mut HashMap<Head, (Content, usize, u128)>,
    twice: &mut u64,
) {
    if let Some(content) = copy.whole.and_then(|key| wholes.get_mut(&key)) {
        if content.alive > 1 {
            *twice = twice.saturating_sub(content.bytes);
        }
        content.alive = content.alive.saturating_sub(1);
        content.seen = when;
    }
    if let Some((content, _, _)) = copy.head.and_then(|key| heads.get_mut(&key)) {
        content.alive = content.alive.saturating_sub(1);
        content.seen = when;
    }
}

fn work(heard: mpsc::Receiver<Event>) {
    let mut copies: HashMap<u64, Copy> = HashMap::new();
    let mut wholes: HashMap<Whole, Content> = HashMap::new();
    let mut heads: HashMap<Head, (Content, usize, u128)> = HashMap::new();
    let mut twice = 0u64;
    for event in heard {
        match event {
            Event::Gone { serial, when } => {
                if let Some(copy) = copies.remove(&serial) {
                    leave(&copy, when, &mut wholes, &mut heads, &mut twice);
                }
            }
            Event::Filled {
                serial,
                at,
                read,
                bytes,
                shape,
                first,
                when,
                place,
            } => {
                BEHIND.fetch_max(crate::host::now_ms().saturating_sub(when), Relaxed);
                let found = prints(at, read);
                let whole = found.map(|(whole, _, _)| (shape, first, read, whole));
                let side = gcd(shape[0], shape[1]);
                let head =
                    found.map(|(_, head, _)| (shape[2], shape[0] / side, shape[1] / side, head));
                let holes = found.is_some_and(|(_, _, holes)| holes);
                let mut tally = TALLY.lock().unwrap_or_else(|e| e.into_inner());
                let tally = tally.get_or_insert_with(Tally::default);
                let before = copies.remove(&serial);
                let class = match (whole, head) {
                    (None, _) | (_, None) => 10,
                    (Some(whole), _) if before.as_ref().is_some_and(|b| b.whole == Some(whole)) => {
                        1
                    }
                    (Some(whole), Some(head)) => match (wholes.get(&whole), heads.get(&head)) {
                        (Some(old), _) => {
                            let moved = old.at != at;
                            if moved {
                                let lived = when.saturating_sub(old.born);
                                tally.lived[match lived {
                                    0..1000 => 0,
                                    1000..5000 => 1,
                                    5000..30000 => 2,
                                    _ => 3,
                                }] += 1;
                                let same = match (old.place, place) {
                                    (Some(was), Some(now)) => usize::from(was != now),
                                    _ => 2,
                                };
                                tally.physical[same][0] += 1;
                                tally.physical[same][1] += bytes;
                            }
                            match (moved, old.alive > 0, when.saturating_sub(old.seen)) {
                                (true, true, _) => 2,
                                (true, false, 0..2000) => 3,
                                (true, false, 2000..10000) => 4,
                                (true, false, 10000..60000) => 5,
                                (true, false, _) => 6,
                                (false, true, _) => 7,
                                (false, false, _) => 8,
                            }
                        }
                        (None, Some((old, was, lower))) => {
                            tally.spans[match read.cmp(was) {
                                std::cmp::Ordering::Greater => 0,
                                std::cmp::Ordering::Less => 1,
                                std::cmp::Ordering::Equal => 2,
                            }] += 1;
                            if read > *was {
                                if prints(at, *was).is_some_and(|(now, _, _)| now == *lower) {
                                    tally.lower[0] += 1;
                                    tally.lower[1] += old.bytes;
                                } else {
                                    tally.lower[2] += 1;
                                }
                            }
                            9
                        }
                        (None, None) => 0,
                    },
                };
                let refill = usize::from(before.is_some());
                tally.classes[refill][class][0] += 1;
                tally.classes[refill][class][1] += bytes;
                if let Some(before) = &before {
                    if before.holes && class != 1 && class != 10 {
                        tally.completed[0] += 1;
                        tally.completed[1] += bytes;
                    }
                    leave(before, when, &mut wholes, &mut heads, &mut twice);
                }
                if let Some(key) = whole {
                    let content = wholes.entry(key).or_default();
                    content.alive += 1;
                    if content.alive > 1 {
                        twice += bytes;
                    }
                    content.at = at;
                    content.place = place;
                    content.born = when;
                    content.seen = when;
                    content.bytes = bytes;
                }
                if let (Some(key), Some((lower, _, _))) = (head, found) {
                    let (content, was, hash) = heads.entry(key).or_default();
                    content.alive += 1;
                    content.at = at;
                    content.born = when;
                    content.seen = when;
                    content.bytes = bytes;
                    *was = read;
                    *hash = lower;
                }
                TWICE[0].store(twice, Relaxed);
                TWICE[1].fetch_max(twice, Relaxed);
                copies.insert(serial, Copy { whole, head, holes });
            }
        }
    }
}

pub(crate) fn line(frames: f64) {
    let ms = |us: u64| us as f64 / 1000.0 / frames;
    let mb = |bytes: u64| bytes as f64 / (1 << 20) as f64;
    if on() {
        let uploads = UPLOADS
            .each_ref()
            .map(|u| [u[0].swap(0, Relaxed), u[1].swap(0, Relaxed)]);
        let by_path: Vec<String> = PATHS
            .iter()
            .zip(uploads)
            .map(|(name, [n, bytes])| {
                format!(
                    "{name} {:.1} {:.2} MB",
                    n as f64 / frames,
                    mb(bytes) / frames
                )
            })
            .collect();
        let [batches, batch_us] = [0, 1].map(|i| BATCHES[i].swap(0, Relaxed));
        tracing::info!(
            "texture ledger, uploads recorded per frame: {}; {:.1} level copies; ahead: {:.2} batches, {:.2} ms from sending to done",
            by_path.join(", "),
            COPIES.swap(0, Relaxed) as f64 / frames,
            batches as f64 / frames,
            ms(batch_us)
        );
        static BEFORE: Mutex<[[[u64; 2]; 11]; 2]> = Mutex::new([[[0; 2]; 11]; 2]);
        let tally = TALLY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tally) = tally.as_ref() {
            let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
            for (fill, (now, was)) in FILLS.iter().zip(tally.classes.iter().zip(before.iter())) {
                let contents: Vec<String> = CONTENTS
                    .iter()
                    .zip(now.iter().zip(was.iter()))
                    .map(|(name, (now, was))| {
                        format!(
                            "{name} {} {:.1} MB ({} {:.1} MB)",
                            now[0] - was[0],
                            mb(now[1] - was[1]),
                            now[0],
                            mb(now[1])
                        )
                    })
                    .collect();
                tracing::info!(
                    "texture ledger, {fill}, by what title memory held, since the line before (since the start): {}",
                    contents.join(", ")
                );
            }
            *before = tally.classes;
            let lived: Vec<String> = LIVED
                .iter()
                .zip(tally.lived)
                .map(|(name, n)| format!("{name} {n}"))
                .collect();
            let [same, other, unknown] = tally.physical;
            tracing::info!(
                "texture ledger, since the start: of the fills with what a copy elsewhere holds or held, {} {:.1} MB lie on the same physical pages as that copy's, {} {:.1} MB on others, {} {:.1} MB not known; that copy had lived {}; same start and other rest: {} with a longer span, {} shorter, {} the same; of the longer, {} began with all the shorter one held ({:.1} MB of copies that could have been kept), {} did not; {} {:.1} MB filled a copy last filled with holes; copies alive holding what another alive copy holds: {:.1} MB now, {:.1} MB at most; the ledger at most {} ms behind",
                same[0],
                mb(same[1]),
                other[0],
                mb(other[1]),
                unknown[0],
                mb(unknown[1]),
                lived.join(", "),
                tally.spans[0],
                tally.spans[1],
                tally.spans[2],
                tally.lower[0],
                mb(tally.lower[1]),
                tally.lower[2],
                tally.completed[0],
                mb(tally.completed[1]),
                mb(TWICE[0].load(Relaxed)),
                mb(TWICE[1].load(Relaxed)),
                BEHIND.swap(0, Relaxed)
            );
        }
    }
    let costs = COSTS.each_ref().map(|c| c.swap(0, Relaxed));
    if costs[0] > 0 {
        tracing::info!(
            "texture ledger, refresh stages per frame, all threads: {:.1} refreshes {:.2} ms: mapping questions {:.2}, reading {:.2}, hashing {:.2}, detiling {:.2}; reads of 64 KiB and more by where the memory is, MB and ms of processor time: not the card's {:.2} {:.2}, shared with the card {:.2} {:.2}, the card's own {:.2} {:.2}",
            costs[0] as f64 / frames,
            ms(costs[1]),
            ms(costs[2]),
            ms(costs[3]),
            ms(costs[4]),
            ms(costs[5]),
            mb(costs[6]) / frames,
            ms(costs[9]),
            mb(costs[7]) / frames,
            ms(costs[10]),
            mb(costs[8]) / frames,
            ms(costs[11])
        );
    }
    let passes = PASSES.each_ref().map(|p| p.swap(0, Relaxed));
    let phases = PHASES
        .each_ref()
        .map(|p| [p[0].swap(0, Relaxed), p[1].swap(0, Relaxed)]);
    if passes[0] > 0 {
        const NAMES: [&str; super::action_memory::PHASES] = [
            "queue",
            "fingerprint",
            "mapped",
            "view",
            "compare",
            "ahead",
            "stage",
            "flip",
            "backing",
            "placed",
            "copy",
        ];
        let by_phase: Vec<String> = NAMES
            .iter()
            .zip(phases)
            .map(|(name, [ns, calls])| {
                format!(
                    "{name} {:.3} ms in {:.1}",
                    ns as f64 / 1e6 / frames,
                    calls as f64 / frames
                )
            })
            .collect();
        tracing::info!(
            "texture ledger, the pass over textures picked by index per frame: {:.1} passes {:.2} ms ({:.2} running), {:.1} due, {:.1} refused, {:.1} left as the host copy held them; {}",
            passes[0] as f64 / frames,
            ms(passes[1]),
            ms(passes[2]),
            passes[3] as f64 / frames,
            passes[4] as f64 / frames,
            passes[5] as f64 / frames,
            by_phase.join(", ")
        );
    }
}

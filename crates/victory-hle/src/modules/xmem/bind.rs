use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Open,
    Replace,
    Unchanged,
    Close,
    Empty,
}

fn mode(physical: &Physical, op: &Op) -> Mode {
    match (physical.views.get(&op.at), &op.slice) {
        (Some(existing), Some(wanted))
            if Arc::ptr_eq(&existing.section, &wanted.section)
                && existing.index == wanted.index =>
        {
            Mode::Unchanged
        }
        (Some(_), Some(_)) => Mode::Replace,
        (Some(_), None) => Mode::Close,
        (None, Some(_)) => Mode::Open,
        (None, None) => Mode::Empty,
    }
}

fn compatible(first: &Op, next: &Op, n: usize) -> bool {
    first.at.checked_add(n * PAGE) == Some(next.at)
        && match (&first.slice, &next.slice) {
            (Some(a), Some(b)) => {
                Arc::ptr_eq(&a.section, &b.section) && a.index.checked_add(n) == Some(b.index)
            }
            (None, None) => true,
            _ => false,
        }
}

pub(super) fn apply(physical: &mut Physical, ops: &mut Vec<Op>) -> bool {
    let mut ops = ops.drain(..).peekable();
    let mut groups: Vec<(Vec<Op>, Mode)> = Vec::new();
    while let Some(first) = ops.next() {
        let kind = mode(physical, &first);
        let mut group = vec![first];
        while ops
            .peek()
            .is_some_and(|p| mode(physical, p) == kind && compatible(&group[0], p, group.len()))
        {
            group.push(ops.next().unwrap());
        }
        if kind != Mode::Empty && kind != Mode::Unchanged {
            groups.push((group, kind));
        }
    }
    if groups.is_empty() {
        return true;
    }

    // Phase 1: unmap/clear watches & old views for all Replace/Close runs in
    // one batched call per subsystem.
    let unmap_ranges: Vec<(usize, usize)> = groups
        .iter()
        .filter(|&(_, kind)| *kind != Mode::Open)
        .map(|(group, _)| (group[0].at, group.len() * PAGE))
        .collect();
    if !unmap_ranges.is_empty() {
        victory_gpu::title_memory_unmapping_batch(&unmap_ranges);
    }

    // Phase 2: execute UM driver unbinds/binds and update `physical.views`.
    let mut ok = true;
    let mut mapped: Vec<(usize, usize, usize, u64, bool)> = Vec::new();
    let mut total_pages = 0u64;
    let mut total_runs = 0u64;
    let mut total_replacements = 0u64;
    for (group, kind) in &groups {
        let base = group[0].at;
        let len = group.len() * PAGE;
        let Some(first) = &group[0].slice else {
            match victory_gpu::um::lazy::unbind(base, len) {
                Some(gone) => {
                    for op in group {
                        physical.views.remove(&op.at);
                    }
                    if !gone {
                        tracing::warn!(
                            at = format_args!("{base:#x}"),
                            pages = group.len(),
                            "the driver did not map pages in the table"
                        );
                        ok = false;
                    }
                }
                None => {
                    tracing::warn!(
                        at = format_args!("{base:#x}"),
                        pages = group.len(),
                        "the driver did not map pages in the table"
                    );
                    ok = false;
                }
            }
            continue;
        };
        first.section.settle(base);
        match victory_gpu::um::lazy::bind(first.section.um, (first.index * PAGE) as u64, len, base)
        {
            Some(true) => {
                for op in group {
                    let s = op.slice.as_ref().unwrap();
                    physical.views.insert(op.at, s.clone());
                }
                mapped.push((
                    base,
                    len,
                    first.section.handle as usize,
                    (first.index * PAGE) as u64,
                    *kind == Mode::Open,
                ));
                total_pages += group.len() as u64;
                total_runs += 1;
                if *kind == Mode::Replace {
                    total_replacements += group.len() as u64;
                }
            }
            _ => {
                tracing::warn!(
                    at = format_args!("{base:#x}"),
                    pages = group.len(),
                    "the driver did not map pages in the table"
                );
                ok = false;
            }
        }
    }

    // Phase 3: register all newly mapped views, open guards, and wake placed
    // texture slots in one batched pass.
    if !mapped.is_empty() {
        victory_gpu::title_memory_mapped_batch(&mapped);
    }

    if total_runs != 0 {
        static CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
        let pages = CALLS[0].fetch_add(total_pages, Ordering::Relaxed) + total_pages;
        if total_replacements != 0 {
            CALLS[2].fetch_add(total_replacements, Ordering::Relaxed);
        }
        let prev = CALLS[1].fetch_add(total_runs, Ordering::Relaxed);
        let runs = prev + total_runs;
        if prev.leading_zeros() != runs.leading_zeros() {
            tracing::info!(
                pages,
                runs,
                replacements = CALLS[2].load(Ordering::Relaxed),
                "lazy page binding runs"
            );
        }
    }
    ok
}

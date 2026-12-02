//! Color block arguments and parameters together after linear scan. These assignments are
//! finalized before frame offsets, parallel moves, and precise GC maps are constructed.
use std::collections::BTreeMap;

use super::{Gp, Interval, Loc, Ty};

// Coloring is optional. Oversized functions and expensive interference graphs keep their
// original assignment. These bounds cover per-value scratch, edge vectors, live segment
// tables and intersection/packing work independently of the input module's admission limits.
const MAX_VALUES: usize = 131_072;
const MAX_EDGES: usize = 262_144;
const MAX_SEGMENTS: usize = 262_144;
const MAX_WORK: usize = 16_000_000;

pub(super) struct JoinEdges {
    edges: Vec<(u32, u32, u32)>,
    active: bool,
}

impl JoinEdges {
    pub(super) fn new(enabled: bool, values: usize) -> Self {
        Self {
            edges: Vec::new(),
            active: enabled && values <= MAX_VALUES,
        }
    }

    pub(super) fn add(&mut self, parameter: u32, argument: u32, weight: u32) {
        if !self.active || argument == parameter {
            return;
        }
        if self.edges.len() == MAX_EDGES {
            self.edges.clear();
            self.active = false;
        } else {
            self.edges.push((parameter, argument, weight));
        }
    }
}

struct Work(usize);
impl Work {
    fn take(&mut self, count: usize) -> Option<()> {
        self.0 = self.0.checked_sub(count)?;
        Some(())
    }
}

// Disjoint half-open intervals. The last segment starting below the new end is the
// only one we need to check. Reuse at a boundary is how edge copies disappear.
type Occupied = BTreeMap<u32, u32>;

fn segments<'a>(
    iv: &Interval,
    pool: &'a [(u32, u32)],
    single: &'a [(u32, u32); 1],
) -> &'a [(u32, u32)] {
    if iv.seg_len == 0 {
        single
    } else {
        &pool[iv.seg_off as usize..iv.seg_off as usize + iv.seg_len as usize]
    }
}

fn fits(occupied: &Occupied, iv: &Interval, pool: &[(u32, u32)], work: &mut Work) -> Option<bool> {
    let fallback = [(iv.start, iv.end)];
    let ranges = segments(iv, pool, &fallback);
    work.take(ranges.len())?;
    Some(ranges.iter().all(|&(start, end)| {
        start == end
            || occupied
                .range(..end)
                .next_back()
                .is_none_or(|(_, &prev_end)| prev_end <= start)
    }))
}

fn mark(occupied: &mut Occupied, iv: &Interval, pool: &[(u32, u32)], add: bool) -> Option<()> {
    for &(start, end) in segments(iv, pool, &[(iv.start, iv.end)]) {
        if start == end {
            continue;
        }
        if add {
            if occupied.insert(start, end).is_some() {
                return None;
            }
        } else if occupied.remove(&start) != Some(end) {
            return None;
        }
    }
    Some(())
}

fn recolor_registers(
    gps: &[Interval],
    pool: &[(u32, u32)],
    edges: &[(u32, u32, u32)],
    abi: &[Option<Gp>],
    locs: &mut [Loc],
    work: &mut Work,
) -> Option<()> {
    let mut incoming = vec![Vec::new(); locs.len()];
    for &(p, a, weight) in edges {
        incoming[p as usize].push((a, weight));
        incoming[a as usize].push((p, weight));
    }
    let mut occupied: [Occupied; 16] = Default::default();
    let mut pinned = vec![false; locs.len()];
    for loc in &*locs {
        if let Loc::RematAddr { base_val, .. } = loc {
            pinned[base_val.0 as usize] = true;
        }
    }
    for iv in gps {
        if let Loc::Gp(g) = locs[iv.val as usize] {
            mark(&mut occupied[g.id() as usize], iv, pool, true)?;
        }
    }
    for _ in 0..3 {
        let mut changed = false;
        for iv in gps {
            let index = iv.val as usize;
            let Loc::Gp(current) = locs[index] else {
                continue;
            };
            if pinned[index] || incoming[index].is_empty() {
                continue;
            }
            // Count all incident edge copies, including existing agreements, before moving
            // a register. Physical operands of rematerialized addresses keep their binding.
            let mut votes: Vec<(Loc, u64)> = Vec::new();
            for &(other, weight) in &incoming[index] {
                let other = locs[other as usize];
                work.take(1 + votes.len())?;
                if let Some((_, total)) = votes.iter_mut().find(|(l, _)| *l == other) {
                    *total += u64::from(weight);
                } else {
                    votes.push((other, u64::from(weight)));
                }
            }
            if let Some(hint) = abi[index]
                && let Some((_, w)) = votes.iter_mut().find(|(l, _)| *l == Loc::Gp(hint))
            {
                *w += 2;
            }
            let current_votes = votes
                .iter()
                .find(|(l, _)| *l == Loc::Gp(current))
                .map_or(0, |(_, w)| *w);
            super::super::sort::sort_by_u64_u64_key(&mut votes, |&(_, w)| (u64::MAX - w, 0));
            for (other, w) in votes {
                if w <= current_votes {
                    break;
                }
                let Loc::Gp(reg) = other else {
                    continue;
                };
                if iv.clob_gp & (1 << reg.id()) != 0
                    || !fits(&occupied[reg.id() as usize], iv, pool, work)?
                {
                    continue;
                }
                mark(&mut occupied[current.id() as usize], iv, pool, false)?;
                mark(&mut occupied[reg.id() as usize], iv, pool, true)?;
                locs[index] = Loc::Gp(reg);
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    Some(())
}

fn representative(parent: &mut [usize], mut v: usize) -> usize {
    while parent[v] != v {
        parent[v] = parent[parent[v]];
        v = parent[v];
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn pack_spills(
    intervals: &[Interval],
    fps: &[Interval],
    pool: &[(u32, u32)],
    locs: &mut [Loc],
    edges: &[(u32, u32, u32)],
    uses: &[u32],
    frame: i32,
    work: &mut Work,
) -> Option<i32> {
    let mut parent: Vec<_> = (0..locs.len()).collect();
    let mut groups = vec![Vec::new(); locs.len()];
    let mut live = vec![Occupied::new(); locs.len()];
    let mut reserved = vec![false; usize::try_from(frame).ok()?.div_ceil(8)];
    let mut frame_floor = 0;
    for iv in intervals.iter().chain(fps) {
        let val = iv.val as usize;
        let Loc::Spill(offset) = locs[val] else {
            continue;
        };
        if iv.ty == Ty::V128 {
            let slot = offset as usize / 8;
            reserved[slot] = true;
            reserved[slot + 1] = true;
            frame_floor = frame_floor.max(offset + 16);
        } else {
            groups[val].push(iv);
            mark(&mut live[val], iv, pool, true)?;
        }
    }
    let mut weights = BTreeMap::new();
    for &(p, a, weight) in edges {
        if groups[p as usize].is_empty() || groups[a as usize].is_empty() {
            continue;
        }
        *weights.entry((a.min(p), a.max(p))).or_insert(0u64) += u64::from(weight);
    }
    let mut pairs: Vec<(u64, u64, u32)> = weights
        .into_iter()
        .map(|((a, b), weight)| (u64::MAX - weight, u64::from(a), b))
        .collect();
    super::super::sort::sort_u64_u64_u32(&mut pairs);
    for (_, a, b) in pairs {
        let mut a = representative(&mut parent, a as usize);
        let mut b = representative(&mut parent, b as usize);
        if a == b {
            continue;
        }
        if live[a].len() < live[b].len() {
            std::mem::swap(&mut a, &mut b);
        }
        let mut disjoint = true;
        for &iv in &groups[b] {
            if !fits(&live[a], iv, pool, work)? {
                disjoint = false;
                break;
            }
        }
        if disjoint {
            let moved = std::mem::take(&mut groups[b]);
            for iv in &moved {
                mark(&mut live[a], iv, pool, true)?;
            }
            live[b].clear();
            groups[a].extend(moved);
            parent[b] = a;
        }
    }
    let mut order: Vec<(u64, u64, u32)> = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| !group.is_empty())
        .map(|(index, group)| {
            let weight = group
                .iter()
                .map(|iv| u64::from(uses[iv.val as usize]) + 1)
                .sum::<u64>();
            let start = group.iter().map(|iv| iv.start).min().unwrap();
            (u64::from(start), u64::MAX - weight, index as u32)
        })
        .collect();
    super::super::sort::sort_u64_u64_u32(&mut order);
    let mut colors: Vec<Occupied> = Vec::new();
    for (_, _, index) in order {
        let index = index as usize;
        let mut slot = 0;
        loop {
            work.take(1)?;
            if reserved.get(slot) != Some(&true) {
                let mut free = true;
                if let Some(color) = colors.get(slot) {
                    for &iv in &groups[index] {
                        if !fits(color, iv, pool, work)? {
                            free = false;
                            break;
                        }
                    }
                }
                if free {
                    break;
                }
            }
            slot += 1;
        }
        if colors.len() <= slot {
            colors.resize_with(slot + 1, Occupied::new);
        }
        let offset = i32::try_from(slot.checked_mul(8)?).ok()?;
        for &iv in &groups[index] {
            mark(&mut colors[slot], iv, pool, true)?;
            locs[iv.val as usize] = Loc::Spill(offset);
        }
    }
    let bytes = i32::try_from(colors.len().checked_mul(8)?).ok()?;
    Some(frame_floor.max(bytes))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply(
    edges: JoinEdges,
    gps: &[Interval],
    fps: &[Interval],
    pool: &[(u32, u32)],
    locs: &mut Vec<Loc>,
    uses: &[u32],
    abi: &[Option<Gp>],
    spill_limit: i64,
    frame: &mut i32,
) {
    if !edges.active
        || edges.edges.is_empty()
        || gps
            .len()
            .saturating_add(fps.len())
            .saturating_add(pool.len())
            > MAX_SEGMENTS
    {
        return;
    }
    // Publish only a complete coloring. Frame size and location table always use the same
    // assignment, including when the bounded optional search runs out of work.
    let mut tentative = locs.clone();
    let mut work = Work(MAX_WORK);
    if recolor_registers(gps, pool, &edges.edges, abi, &mut tentative, &mut work).is_some() {
        if *frame == 0 {
            *locs = tentative;
        } else if let Some(bytes) = pack_spills(
            gps,
            fps,
            pool,
            &mut tentative,
            &edges.edges,
            uses,
            *frame,
            &mut work,
        ) && bytes <= *frame
            && i64::from(bytes) <= spill_limit
        {
            *locs = tentative;
            *frame = bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(val: u32, start: u32, end: u32) -> Interval {
        Interval {
            val,
            start,
            end,
            seg_off: 0,
            seg_len: 0,
            ty: Ty::I64,
            clob_gp: 0,
            clob_xmm: 0,
            score: 0,
            remat: None,
            remat_addr: None,
            remat_hoisted: false,
        }
    }

    #[test]
    fn joining_endpoints_of_an_interference_path_keeps_the_admitted_frame() {
        // Original interference graph A-B-C-D needs two slots. Coalescing A with D
        // makes a triangle, requiring three slots despite their own disjoint lifetimes.
        let intervals = [
            interval(0, 0, 2),
            interval(1, 1, 4),
            interval(2, 3, 6),
            interval(3, 5, 7),
        ];
        let original = vec![Loc::Spill(0), Loc::Spill(8), Loc::Spill(0), Loc::Spill(8)];
        let mut locs = original.clone();
        let mut frame = 16;
        let mut edges = JoinEdges::new(true, 4);
        edges.add(0, 3, 32);
        apply(
            edges,
            &intervals,
            &[],
            &[],
            &mut locs,
            &[1; 4],
            &[None; 4],
            i64::MAX,
            &mut frame,
        );
        assert_eq!(frame, 16);
        assert_eq!(locs, original);
    }
}

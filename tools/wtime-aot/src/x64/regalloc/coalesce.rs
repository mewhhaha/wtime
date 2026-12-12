//! Color block arguments, parameters, `Op::Copy`, and 2-address ALU register-tie edges
//! together after linear scan (for both GP and XMM registers, including pairwise common-register
//! coalescing). All assignments are finalized before callee-saved masks, frame offsets, parallel
//! moves, and precise GC root maps are constructed.
use std::collections::BTreeMap;

use super::{Gp, Interval, Loc, Ty, Xmm};

// Coloring is optional. Oversized functions and expensive interference graphs keep their
// original assignment. These bounds cover per-value scratch, edge vectors, live segment
// tables and intersection/packing work independently of the input module's admission limits.
const MAX_VALUES: usize = 131_072;
const MAX_EDGES: usize = 262_144;
const MAX_SEGMENTS: usize = 262_144;
const MAX_WORK: usize = 16_000_000;
const XMM_CALLEE_MASK: u32 = 0x3f00; // Xmm8..Xmm13

pub(super) struct JoinEdges {
    /// True copy & block-param join edges (used for GP/XMM register coalescing AND spill packing).
    edges: Vec<(u32, u32, u32)>,
    /// Lower-priority 2-address ALU operand-to-result tie edges (GP/XMM register coalescing only).
    tie_edges: Vec<(u32, u32, u32)>,
    active: bool,
    ties_active: bool,
}

impl JoinEdges {
    pub(super) fn new(enabled: bool, values: usize) -> Self {
        let ok = enabled && values <= MAX_VALUES;
        Self {
            edges: Vec::new(),
            tie_edges: Vec::new(),
            active: ok,
            ties_active: ok,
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

    pub(super) fn add_tie(&mut self, dst: u32, src: u32, weight: u32) {
        if !self.ties_active || dst == src {
            return;
        }
        if self.tie_edges.len() == MAX_EDGES {
            self.tie_edges.clear();
            self.ties_active = false;
        } else {
            self.tie_edges.push((dst, src, weight));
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

fn intervals_disjoint(
    a: &Interval,
    b: &Interval,
    pool: &[(u32, u32)],
    work: &mut Work,
) -> Option<bool> {
    let fa = [(a.start, a.end)];
    let fb = [(b.start, b.end)];
    let sa = segments(a, pool, &fa);
    let sb = segments(b, pool, &fb);
    work.take(sa.len() + sb.len())?;
    let (mut i, mut j) = (0usize, 0usize);
    while i < sa.len() && j < sb.len() {
        let (as0, ae0) = sa[i];
        let (bs0, be0) = sb[j];
        if as0 == ae0 {
            i += 1;
            continue;
        }
        if bs0 == be0 {
            j += 1;
            continue;
        }
        if ae0 <= bs0 {
            i += 1;
        } else if be0 <= as0 {
            j += 1;
        } else {
            return Some(false);
        }
    }
    Some(true)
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

#[inline]
fn gp_allowed_for(iv: &Interval, reg: Gp, gp_pool_mask: u16, gp_callee_mask: u16) -> bool {
    let bit = 1u16 << reg.id();
    (gp_pool_mask & bit) != 0
        && (iv.clob_gp & bit) == 0
        && !(iv.remat.is_some() && !iv.remat_hoisted && (gp_callee_mask & bit) != 0)
}

#[inline]
fn xmm_allowed_for(iv: &Interval, reg: Xmm, xmm_pool_mask: u32) -> bool {
    let bit = 1u32 << reg.id();
    (xmm_pool_mask & bit) != 0
        && (iv.clob_xmm & bit) == 0
        && !(iv.remat.is_some() && (XMM_CALLEE_MASK & bit) != 0)
}

// Both register classes consult the same weighted neighbors. Recoloring
// never changes register class. Keep copy edges before ties and preserve
// input order within each list, including duplicate edges and equal votes.
struct Neighbors {
    offsets: Vec<usize>,
    edges: Vec<(u32, u32)>,
}

impl Neighbors {
    fn new(values: usize, copies: &[(u32, u32, u32)], ties: &[(u32, u32, u32)]) -> Self {
        let edges = copies.iter().chain(ties);
        let mut offsets = vec![0; values + 1];
        for &(a, b, _) in edges.clone() {
            offsets[a as usize] += 1;
            offsets[b as usize] += 1;
        }
        let mut end = 0;
        for offset in &mut offsets {
            end += *offset;
            *offset = end;
        }
        // Fill backwards so the end offsets become the final starts.
        let mut data = vec![(0, 0); end];
        for &(a, b, w) in edges.rev() {
            offsets[b as usize] -= 1;
            data[offsets[b as usize]] = (a, w);
            offsets[a as usize] -= 1;
            data[offsets[a as usize]] = (b, w);
        }
        Self {
            offsets,
            edges: data,
        }
    }
}

impl std::ops::Index<usize> for Neighbors {
    type Output = [(u32, u32)];

    fn index(&self, value: usize) -> &Self::Output {
        &self.edges[self.offsets[value]..self.offsets[value + 1]]
    }
}

#[allow(clippy::too_many_arguments)]
fn recolor_gp_registers(
    incoming: &Neighbors,
    gps: &[Interval],
    pool: &[(u32, u32)],
    copy_edges: &[(u32, u32, u32)],
    tie_edges: &[(u32, u32, u32)],
    gp_pool: &[Gp],
    gp_callee_mask: u16,
    abi: &[Option<Gp>],
    locs: &mut [Loc],
    work: &mut Work,
) -> Option<()> {
    if gps.is_empty() || gp_pool.is_empty() {
        return Some(());
    }
    let gp_pool_mask = gp_pool.iter().fold(0u16, |m, g| m | (1u16 << g.id()));
    let mut occupied: [Occupied; 16] = Default::default();
    let mut pinned = vec![false; locs.len()];
    for loc in &*locs {
        if let Loc::RematAddr { base_val, .. } = loc {
            pinned[base_val.0 as usize] = true;
        }
    }
    let mut val_to_iv = vec![u32::MAX; locs.len()];
    for (idx, iv) in gps.iter().enumerate() {
        val_to_iv[iv.val as usize] = idx as u32;
        if let Loc::Gp(g) = locs[iv.val as usize] {
            mark(&mut occupied[g.id() as usize], iv, pool, true)?;
        }
    }

    let mut votes: Vec<(Loc, u64)> = Vec::new();
    let mut run_single_pass = |max_iters: usize,
                               occupied: &mut [Occupied; 16],
                               locs: &mut [Loc],
                               work: &mut Work|
     -> Option<()> {
        for _ in 0..max_iters {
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
                votes.clear();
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
                for &(other, w) in &votes {
                    if w <= current_votes {
                        break;
                    }
                    let Loc::Gp(reg) = other else {
                        continue;
                    };
                    if !gp_allowed_for(iv, reg, gp_pool_mask, gp_callee_mask)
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
    };

    run_single_pass(3, &mut occupied, locs, work)?;

    // Pairwise common-register coalescing: when `u` (in `ru`) and `v` (in `rv`) are disjoint
    // across a copy/phi/tie edge and neither fits directly in the other's register, move BOTH
    // onto a 3rd allocatable GP register `cand` free across both lifetimes when net weighted
    // edge agreements strictly improve without adding cold callee-saved pushes.
    let mut pair_weights: BTreeMap<(u32, u32), u64> = BTreeMap::new();
    for &(a, b, w) in copy_edges.iter().chain(tie_edges.iter()) {
        if a == b || pinned[a as usize] || pinned[b as usize] {
            continue;
        }
        if matches!(locs[a as usize], Loc::Gp(_))
            && matches!(locs[b as usize], Loc::Gp(_))
            && locs[a as usize] != locs[b as usize]
        {
            *pair_weights.entry((a.min(b), a.max(b))).or_insert(0) += u64::from(w);
        }
    }
    if !pair_weights.is_empty() {
        let mut pairs: Vec<(u64, u64, u32)> = pair_weights
            .into_iter()
            .map(|((u, v), w)| (u64::MAX - w, u64::from(u), v))
            .collect();
        super::super::sort::sort_u64_u64_u32(&mut pairs);
        let mut any_pair_changed = false;
        for (inv_w, u64_val, v) in pairs {
            let edge_w = u64::MAX - inv_w;
            let u = u64_val as u32;
            let (Loc::Gp(ru), Loc::Gp(rv)) = (locs[u as usize], locs[v as usize]) else {
                continue;
            };
            if ru == rv || pinned[u as usize] || pinned[v as usize] {
                continue;
            }
            let iu_idx = val_to_iv[u as usize];
            let iv_idx = val_to_iv[v as usize];
            if iu_idx == u32::MAX || iv_idx == u32::MAX {
                continue;
            }
            let iv_u = &gps[iu_idx as usize];
            let iv_v = &gps[iv_idx as usize];
            if !intervals_disjoint(iv_u, iv_v, pool, work)? {
                continue;
            }
            work.take(incoming[u as usize].len() + incoming[v as usize].len() + 1)?;
            let mut cur_score = 0u64;
            for &(nbr, w) in &incoming[u as usize] {
                if nbr != v && locs[nbr as usize] == Loc::Gp(ru) {
                    cur_score += u64::from(w);
                }
            }
            for &(nbr, w) in &incoming[v as usize] {
                if nbr != u && locs[nbr as usize] == Loc::Gp(rv) {
                    cur_score += u64::from(w);
                }
            }
            if abi[u as usize] == Some(ru) {
                cur_score += 2;
            }
            if abi[v as usize] == Some(rv) {
                cur_score += 2;
            }

            let mut best: Option<(Gp, u64, u8)> = None;
            for &cand in gp_pool {
                if !gp_allowed_for(iv_u, cand, gp_pool_mask, gp_callee_mask)
                    || !gp_allowed_for(iv_v, cand, gp_pool_mask, gp_callee_mask)
                {
                    continue;
                }
                let is_callee = (gp_callee_mask & (1u16 << cand.id())) != 0;
                let already_used = !occupied[cand.id() as usize].is_empty();
                if is_callee && !already_used && edge_w < 16 {
                    continue;
                }
                work.take(incoming[u as usize].len() + incoming[v as usize].len() + 1)?;
                let mut new_score = edge_w;
                for &(nbr, w) in &incoming[u as usize] {
                    if nbr != v && locs[nbr as usize] == Loc::Gp(cand) {
                        new_score += u64::from(w);
                    }
                }
                for &(nbr, w) in &incoming[v as usize] {
                    if nbr != u && locs[nbr as usize] == Loc::Gp(cand) {
                        new_score += u64::from(w);
                    }
                }
                if abi[u as usize] == Some(cand) {
                    new_score += 2;
                }
                if abi[v as usize] == Some(cand) {
                    new_score += 2;
                }
                if new_score <= cur_score {
                    continue;
                }
                let gain = new_score - cur_score;
                let pref = u8::from(!is_callee || already_used);
                if let Some((_, best_gain, best_pref)) = best
                    && (gain, pref) <= (best_gain, best_pref)
                {
                    continue;
                }
                let fits_both = if cand == ru {
                    fits(&occupied[ru.id() as usize], iv_v, pool, work)?
                } else if cand == rv {
                    fits(&occupied[rv.id() as usize], iv_u, pool, work)?
                } else {
                    fits(&occupied[cand.id() as usize], iv_u, pool, work)?
                        && fits(&occupied[cand.id() as usize], iv_v, pool, work)?
                };
                if fits_both {
                    best = Some((cand, gain, pref));
                }
            }
            if let Some((cand, _, _)) = best {
                if cand != ru {
                    mark(&mut occupied[ru.id() as usize], iv_u, pool, false)?;
                    mark(&mut occupied[cand.id() as usize], iv_u, pool, true)?;
                    locs[u as usize] = Loc::Gp(cand);
                }
                if cand != rv {
                    mark(&mut occupied[rv.id() as usize], iv_v, pool, false)?;
                    mark(&mut occupied[cand.id() as usize], iv_v, pool, true)?;
                    locs[v as usize] = Loc::Gp(cand);
                }
                any_pair_changed = true;
            }
        }
        if any_pair_changed {
            run_single_pass(1, &mut occupied, locs, work)?;
        }
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn recolor_xmm_registers(
    incoming: &Neighbors,
    fps: &[Interval],
    pool: &[(u32, u32)],
    copy_edges: &[(u32, u32, u32)],
    tie_edges: &[(u32, u32, u32)],
    xmm_pool: &[Xmm],
    abi_xmm: &[Option<Xmm>],
    locs: &mut [Loc],
    work: &mut Work,
) -> Option<()> {
    if fps.is_empty() || xmm_pool.is_empty() {
        return Some(());
    }
    let xmm_pool_mask = xmm_pool.iter().fold(0u32, |m, x| m | (1u32 << x.id()));
    if !fps.iter().any(|iv| {
        matches!(locs[iv.val as usize], Loc::Xmm(_)) && !incoming[iv.val as usize].is_empty()
    }) {
        return Some(());
    }
    let mut occupied: [Occupied; 32] = std::array::from_fn(|_| Occupied::new());
    let mut val_to_iv = vec![u32::MAX; locs.len()];
    for (idx, iv) in fps.iter().enumerate() {
        val_to_iv[iv.val as usize] = idx as u32;
        if let Loc::Xmm(x) = locs[iv.val as usize] {
            mark(&mut occupied[x.id() as usize], iv, pool, true)?;
        }
    }

    let mut votes: Vec<(Loc, u64)> = Vec::new();
    let mut run_single_pass = |max_iters: usize,
                               occupied: &mut [Occupied; 32],
                               locs: &mut [Loc],
                               work: &mut Work|
     -> Option<()> {
        for _ in 0..max_iters {
            let mut changed = false;
            for iv in fps {
                let index = iv.val as usize;
                let Loc::Xmm(current) = locs[index] else {
                    continue;
                };
                if incoming[index].is_empty() {
                    continue;
                }
                votes.clear();
                for &(other, weight) in &incoming[index] {
                    let other = locs[other as usize];
                    work.take(1 + votes.len())?;
                    if let Some((_, total)) = votes.iter_mut().find(|(l, _)| *l == other) {
                        *total += u64::from(weight);
                    } else {
                        votes.push((other, u64::from(weight)));
                    }
                }
                if let Some(hint) = abi_xmm[index]
                    && let Some((_, w)) = votes.iter_mut().find(|(l, _)| *l == Loc::Xmm(hint))
                {
                    *w += 2;
                }
                let current_votes = votes
                    .iter()
                    .find(|(l, _)| *l == Loc::Xmm(current))
                    .map_or(0, |(_, w)| *w);
                super::super::sort::sort_by_u64_u64_key(&mut votes, |&(_, w)| (u64::MAX - w, 0));
                for &(other, w) in &votes {
                    if w <= current_votes {
                        break;
                    }
                    let Loc::Xmm(reg) = other else {
                        continue;
                    };
                    if !xmm_allowed_for(iv, reg, xmm_pool_mask)
                        || !fits(&occupied[reg.id() as usize], iv, pool, work)?
                    {
                        continue;
                    }
                    mark(&mut occupied[current.id() as usize], iv, pool, false)?;
                    mark(&mut occupied[reg.id() as usize], iv, pool, true)?;
                    locs[index] = Loc::Xmm(reg);
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
        Some(())
    };

    run_single_pass(3, &mut occupied, locs, work)?;

    // Pairwise common-register XMM coalescing (avoids loop-backedge `movsd`/`movaps`).
    let mut pair_weights: BTreeMap<(u32, u32), u64> = BTreeMap::new();
    for &(a, b, w) in copy_edges.iter().chain(tie_edges.iter()) {
        if a == b {
            continue;
        }
        if matches!(locs[a as usize], Loc::Xmm(_))
            && matches!(locs[b as usize], Loc::Xmm(_))
            && locs[a as usize] != locs[b as usize]
        {
            *pair_weights.entry((a.min(b), a.max(b))).or_insert(0) += u64::from(w);
        }
    }
    if !pair_weights.is_empty() {
        let mut pairs: Vec<(u64, u64, u32)> = pair_weights
            .into_iter()
            .map(|((u, v), w)| (u64::MAX - w, u64::from(u), v))
            .collect();
        super::super::sort::sort_u64_u64_u32(&mut pairs);
        let mut any_pair_changed = false;
        for (inv_w, u64_val, v) in pairs {
            let edge_w = u64::MAX - inv_w;
            let u = u64_val as u32;
            let (Loc::Xmm(ru), Loc::Xmm(rv)) = (locs[u as usize], locs[v as usize]) else {
                continue;
            };
            if ru == rv {
                continue;
            }
            let iu_idx = val_to_iv[u as usize];
            let iv_idx = val_to_iv[v as usize];
            if iu_idx == u32::MAX || iv_idx == u32::MAX {
                continue;
            }
            let iv_u = &fps[iu_idx as usize];
            let iv_v = &fps[iv_idx as usize];
            if !intervals_disjoint(iv_u, iv_v, pool, work)? {
                continue;
            }
            work.take(incoming[u as usize].len() + incoming[v as usize].len() + 1)?;
            let mut cur_score = 0u64;
            for &(nbr, w) in &incoming[u as usize] {
                if nbr != v && locs[nbr as usize] == Loc::Xmm(ru) {
                    cur_score += u64::from(w);
                }
            }
            for &(nbr, w) in &incoming[v as usize] {
                if nbr != u && locs[nbr as usize] == Loc::Xmm(rv) {
                    cur_score += u64::from(w);
                }
            }
            if abi_xmm[u as usize] == Some(ru) {
                cur_score += 2;
            }
            if abi_xmm[v as usize] == Some(rv) {
                cur_score += 2;
            }

            let mut best: Option<(Xmm, u64, u8)> = None;
            for &cand in xmm_pool {
                if !xmm_allowed_for(iv_u, cand, xmm_pool_mask)
                    || !xmm_allowed_for(iv_v, cand, xmm_pool_mask)
                {
                    continue;
                }
                let is_callee = (XMM_CALLEE_MASK & (1u32 << cand.id())) != 0;
                let already_used = !occupied[cand.id() as usize].is_empty();
                if is_callee && !already_used && edge_w < 64 {
                    continue;
                }
                work.take(incoming[u as usize].len() + incoming[v as usize].len() + 1)?;
                let mut new_score = edge_w;
                for &(nbr, w) in &incoming[u as usize] {
                    if nbr != v && locs[nbr as usize] == Loc::Xmm(cand) {
                        new_score += u64::from(w);
                    }
                }
                for &(nbr, w) in &incoming[v as usize] {
                    if nbr != u && locs[nbr as usize] == Loc::Xmm(cand) {
                        new_score += u64::from(w);
                    }
                }
                if abi_xmm[u as usize] == Some(cand) {
                    new_score += 2;
                }
                if abi_xmm[v as usize] == Some(cand) {
                    new_score += 2;
                }
                if new_score <= cur_score {
                    continue;
                }
                let gain = new_score - cur_score;
                let pref = u8::from(!is_callee || already_used);
                if let Some((_, best_gain, best_pref)) = best
                    && (gain, pref) <= (best_gain, best_pref)
                {
                    continue;
                }
                let fits_both = if cand == ru {
                    fits(&occupied[ru.id() as usize], iv_v, pool, work)?
                } else if cand == rv {
                    fits(&occupied[rv.id() as usize], iv_u, pool, work)?
                } else {
                    fits(&occupied[cand.id() as usize], iv_u, pool, work)?
                        && fits(&occupied[cand.id() as usize], iv_v, pool, work)?
                };
                if fits_both {
                    best = Some((cand, gain, pref));
                }
            }
            if let Some((cand, _, _)) = best {
                if cand != ru {
                    mark(&mut occupied[ru.id() as usize], iv_u, pool, false)?;
                    mark(&mut occupied[cand.id() as usize], iv_u, pool, true)?;
                    locs[u as usize] = Loc::Xmm(cand);
                }
                if cand != rv {
                    mark(&mut occupied[rv.id() as usize], iv_v, pool, false)?;
                    mark(&mut occupied[cand.id() as usize], iv_v, pool, true)?;
                    locs[v as usize] = Loc::Xmm(cand);
                }
                any_pair_changed = true;
            }
        }
        if any_pair_changed {
            run_single_pass(1, &mut occupied, locs, work)?;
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
    gp_pool: &[Gp],
    gp_callee_mask: u16,
    abi_gp: &[Option<Gp>],
    xmm_pool: &[Xmm],
    abi_xmm: &[Option<Xmm>],
    spill_limit: i64,
    frame: &mut i32,
) {
    let has_copy = edges.active && !edges.edges.is_empty();
    let has_tie = edges.ties_active && !edges.tie_edges.is_empty();
    if (!has_copy && !has_tie)
        || gps
            .len()
            .saturating_add(fps.len())
            .saturating_add(pool.len())
            > MAX_SEGMENTS
    {
        return;
    }
    let copy_slice: &[(u32, u32, u32)] = if has_copy { &edges.edges } else { &[] };
    let tie_slice: &[(u32, u32, u32)] = if has_tie { &edges.tie_edges } else { &[] };
    // Publish only a complete coloring. Frame size and location table always use the same
    // assignment, including when the bounded optional search runs out of work.
    let mut tentative = locs.clone();
    let mut work = Work(MAX_WORK);
    let incoming = Neighbors::new(locs.len(), copy_slice, tie_slice);
    if recolor_gp_registers(
        &incoming,
        gps,
        pool,
        copy_slice,
        tie_slice,
        gp_pool,
        gp_callee_mask,
        abi_gp,
        &mut tentative,
        &mut work,
    )
    .is_some()
        && recolor_xmm_registers(
            &incoming,
            fps,
            pool,
            copy_slice,
            tie_slice,
            xmm_pool,
            abi_xmm,
            &mut tentative,
            &mut work,
        )
        .is_some()
    {
        drop(incoming);
        if *frame == 0 || copy_slice.is_empty() {
            *locs = tentative;
        } else if let Some(bytes) = pack_spills(
            gps,
            fps,
            pool,
            &mut tentative,
            copy_slice,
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
    fn equal_votes_prefer_first_copy_even_with_repeated_and_reversed_edges() {
        // v1 and v2 overlap, so only one can share v0's register. Both get
        // four votes. v2 wins by encounter order despite its higher index.
        let intervals = [interval(0, 0, 2), interval(1, 2, 4), interval(2, 2, 4)];
        let mut locs = vec![Loc::Gp(Gp::Rax), Loc::Gp(Gp::Rcx), Loc::Gp(Gp::Rdx)];
        let mut edges = JoinEdges::new(true, 3);
        edges.add(2, 0, 1);
        edges.add(0, 1, 4);
        edges.add(2, 0, 1);
        edges.add_tie(0, 2, 2);
        apply(
            edges,
            &intervals,
            &[],
            &[],
            &mut locs,
            &[1; 3],
            &[Gp::Rax, Gp::Rcx, Gp::Rdx],
            0,
            &[None; 3],
            &[],
            &[None; 3],
            i64::MAX,
            &mut 0,
        );
        assert_eq!(locs, [Loc::Gp(Gp::Rdx), Loc::Gp(Gp::Rcx), Loc::Gp(Gp::Rdx)]);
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
            &[Gp::Rax, Gp::Rcx, Gp::Rdx],
            0,
            &[None; 4],
            &[],
            &[None; 4],
            i64::MAX,
            &mut frame,
        );
        assert_eq!(frame, 16);
        assert_eq!(locs, original);
    }

    #[test]
    fn pairwise_common_register_coalesces_blocked_gp_and_xmm_pairs() {
        // GP: v0 (Rax, [0, 4)) and v1 (Rcx, [4, 8)) are joined by a loop-weight edge.
        // v2 (Rcx, [0, 3)) blocks v0 from taking Rcx; v3 (Rax, [5, 8)) blocks v1 from taking Rax.
        // Single-sided recoloring cannot coalesce v0 & v1, but pairwise coalescing moves BOTH to Rdx!
        let gp_ivs = [
            interval(0, 0, 4),
            interval(1, 4, 8),
            interval(2, 0, 3),
            interval(3, 5, 8),
        ];
        let mut locs = vec![
            Loc::Gp(Gp::Rax),
            Loc::Gp(Gp::Rcx),
            Loc::Gp(Gp::Rcx),
            Loc::Gp(Gp::Rax),
        ];
        let mut frame = 0;
        let mut edges = JoinEdges::new(true, 4);
        edges.add(0, 1, 64);
        apply(
            edges,
            &gp_ivs,
            &[],
            &[],
            &mut locs,
            &[2; 4],
            &[Gp::Rax, Gp::Rcx, Gp::Rdx],
            0,
            &[None; 4],
            &[],
            &[None; 4],
            i64::MAX,
            &mut frame,
        );
        assert_eq!(
            locs[0], locs[1],
            "pairwise coalescing must unify blocked disjoint GP endpoints onto shared Rdx"
        );
        assert_eq!(locs[0], Loc::Gp(Gp::Rdx));

        // XMM: same blocked-pair scenario on f64 intervals -> unified onto Xmm2!
        let mut fp_ivs = [
            interval(0, 0, 4),
            interval(1, 4, 8),
            interval(2, 0, 3),
            interval(3, 5, 8),
        ];
        for iv in &mut fp_ivs {
            iv.ty = Ty::F64;
        }
        let mut fp_locs = vec![
            Loc::Xmm(Xmm::Xmm0),
            Loc::Xmm(Xmm::Xmm1),
            Loc::Xmm(Xmm::Xmm1),
            Loc::Xmm(Xmm::Xmm0),
        ];
        let mut fp_edges = JoinEdges::new(true, 4);
        fp_edges.add(0, 1, 64);
        apply(
            fp_edges,
            &[],
            &fp_ivs,
            &[],
            &mut fp_locs,
            &[2; 4],
            &[],
            0,
            &[None; 4],
            &[Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2],
            &[None; 4],
            i64::MAX,
            &mut frame,
        );
        assert_eq!(
            fp_locs[0], fp_locs[1],
            "pairwise coalescing must unify blocked disjoint XMM endpoints onto shared Xmm2"
        );
        assert_eq!(fp_locs[0], Loc::Xmm(Xmm::Xmm2));
    }
}

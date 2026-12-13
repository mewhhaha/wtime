//! Color block arguments, parameters, `Op::Copy`, and 2-address ALU register-tie edges
//! together after linear scan (for both GP and XMM registers, including pairwise common-register
//! coalescing). All assignments are finalized before callee-saved masks, frame offsets, parallel
//! moves, and precise GC root maps are constructed.

use super::{Gp, Interval, Loc, Ty, Xmm};

// Coloring is optional. Oversized functions and expensive interference graphs keep their
// original assignment. These bounds cover per-value scratch, edge vectors, live segment
// tables and intersection/packing work independently of the input module's admission limits.
const MAX_VALUES: usize = 131_072;
const MAX_EDGES: usize = 262_144;
const MAX_SEGMENTS: usize = 262_144;
const MAX_WORK: usize = 16_000_000;
const XMM_CALLEE_MASK: u32 = 0x3f00; // Xmm8..Xmm13
const OCCUPIED_CHUNK_MAX: usize = 128;
const OCCUPIED_CHUNK_SPLIT: usize = 64;

#[derive(Default)]
pub(super) struct JoinEdges {
    /// True copy & block-param join edges (used for GP/XMM register coalescing AND spill packing).
    edges: Vec<(u32, u32, u32)>,
    /// Lower-priority 2-address ALU operand-to-result tie edges (GP/XMM register coalescing only).
    tie_edges: Vec<(u32, u32, u32)>,
    active: bool,
    ties_active: bool,
}

impl JoinEdges {
    #[cfg(test)]
    pub(super) fn new(enabled: bool, values: usize) -> Self {
        let mut s = Self::default();
        s.reset(enabled, values);
        s
    }

    pub(super) fn reset(&mut self, enabled: bool, values: usize) {
        let ok = enabled && values <= MAX_VALUES;
        self.edges.clear();
        if self.edges.capacity() > 16_384 && values <= 4096 {
            self.edges.shrink_to(4096);
        }
        self.tie_edges.clear();
        if self.tie_edges.capacity() > 16_384 && values <= 4096 {
            self.tie_edges.shrink_to(4096);
        }
        self.active = ok;
        self.ties_active = ok;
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
    #[inline]
    fn take(&mut self, count: usize) -> Option<()> {
        self.0 = self.0.checked_sub(count)?;
        Some(())
    }
}

/// Disjoint half-open intervals `[start, end)` stored in contiguous sorted chunks.
/// Most registers have `<= 128` segments and stay in a single flat `Vec<(u32, u32)>`;
/// huge functions split chunks at 128 entries to keep insert/remove O(1) amortized.
#[derive(Default)]
struct Occupied {
    chunk_first: Vec<u32>,
    chunks: Vec<Vec<(u32, u32)>>,
    len: usize,
}

impl Occupied {
    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn from_segments(mut segs: Vec<(u32, u32)>) -> Option<Self> {
        segs.retain(|&(s, e)| s != e);
        if segs.is_empty() {
            return Some(Self::default());
        }
        if segs.len() > 1 && !segs.windows(2).all(|w| w[0].0 < w[1].0) {
            super::super::sort::sort_u32_pairs(&mut segs);
        }
        for w in segs.windows(2) {
            if w[0].0 == w[1].0 || w[0].1 > w[1].0 {
                return None;
            }
        }
        let len = segs.len();
        if len <= OCCUPIED_CHUNK_MAX {
            let first = segs[0].0;
            return Some(Self {
                chunk_first: vec![first],
                chunks: vec![segs],
                len,
            });
        }
        let n_chunks = len.div_ceil(OCCUPIED_CHUNK_SPLIT);
        let mut chunk_first = Vec::with_capacity(n_chunks);
        let mut chunks = Vec::with_capacity(n_chunks);
        for slice in segs.chunks(OCCUPIED_CHUNK_SPLIT) {
            chunk_first.push(slice[0].0);
            chunks.push(slice.to_vec());
        }
        Some(Self {
            chunk_first,
            chunks,
            len,
        })
    }

    #[inline]
    fn range_fits(&self, start: u32, end: u32) -> bool {
        if start == end || self.chunks.is_empty() {
            return true;
        }
        let ci = if self.chunks.len() == 1 {
            usize::from(self.chunk_first[0] < end)
        } else {
            self.chunk_first.partition_point(|&first| first < end)
        };
        if ci == 0 {
            return true;
        }
        let chunk = &self.chunks[ci - 1];
        let idx = chunk.partition_point(|&(s, _)| s < end);
        debug_assert!(idx > 0);
        chunk[idx - 1].1 <= start
    }

    #[inline]
    fn insert(&mut self, start: u32, end: u32) -> Option<()> {
        if start == end {
            return Some(());
        }
        if self.chunks.is_empty() {
            self.chunk_first.push(start);
            self.chunks.push(vec![(start, end)]);
            self.len = 1;
            return Some(());
        }
        let ci = if self.chunks.len() == 1 {
            0
        } else {
            self.chunk_first
                .partition_point(|&first| first <= start)
                .saturating_sub(1)
        };
        let chunk = &mut self.chunks[ci];
        let pos = chunk.partition_point(|&(s, _)| s < start);
        if pos < chunk.len() && chunk[pos].0 == start {
            return None;
        }
        chunk.insert(pos, (start, end));
        if pos == 0 {
            self.chunk_first[ci] = start;
        }
        if chunk.len() > OCCUPIED_CHUNK_MAX {
            let right = chunk.split_off(OCCUPIED_CHUNK_SPLIT);
            let right_first = right[0].0;
            self.chunk_first.insert(ci + 1, right_first);
            self.chunks.insert(ci + 1, right);
        }
        self.len += 1;
        Some(())
    }

    #[inline]
    fn remove(&mut self, start: u32, end: u32) -> Option<()> {
        if start == end {
            return Some(());
        }
        if self.chunks.is_empty() {
            return None;
        }
        let ci = if self.chunks.len() == 1 {
            0
        } else {
            let p = self.chunk_first.partition_point(|&first| first <= start);
            p.checked_sub(1)?
        };
        let chunk = &mut self.chunks[ci];
        let pos = chunk.partition_point(|&(s, _)| s < start);
        if pos >= chunk.len() || chunk[pos] != (start, end) {
            return None;
        }
        chunk.remove(pos);
        self.len -= 1;
        if chunk.is_empty() {
            self.chunks.remove(ci);
            self.chunk_first.remove(ci);
        } else if pos == 0 {
            self.chunk_first[ci] = chunk[0].0;
        }
        Some(())
    }
}

#[inline]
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

#[inline]
fn fits(occupied: &Occupied, iv: &Interval, pool: &[(u32, u32)], work: &mut Work) -> Option<bool> {
    let fallback = [(iv.start, iv.end)];
    let ranges = segments(iv, pool, &fallback);
    work.take(ranges.len())?;
    for &(start, end) in ranges {
        if !occupied.range_fits(start, end) {
            return Some(false);
        }
    }
    Some(true)
}

fn slices_disjoint(sa: &[(u32, u32)], sb: &[(u32, u32)], work: &mut Work) -> Option<bool> {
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

#[inline]
fn intervals_disjoint(
    a: &Interval,
    b: &Interval,
    pool: &[(u32, u32)],
    work: &mut Work,
) -> Option<bool> {
    if a.end <= b.start || b.end <= a.start {
        work.take(2)?;
        return Some(true);
    }
    if a.seg_len == 0 && b.seg_len == 0 {
        work.take(2)?;
        return Some(false);
    }
    let fa = [(a.start, a.end)];
    let fb = [(b.start, b.end)];
    slices_disjoint(segments(a, pool, &fa), segments(b, pool, &fb), work)
}

fn mark(occupied: &mut Occupied, iv: &Interval, pool: &[(u32, u32)], add: bool) -> Option<()> {
    for &(start, end) in segments(iv, pool, &[(iv.start, iv.end)]) {
        if add {
            occupied.insert(start, end)?;
        } else {
            occupied.remove(start, end)?;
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

/// Group undirected `(a, b, w)` edges by `(min(a,b), max(a,b))`, summing weights,
/// and return sorted descending by weight (tie-breaking by `(u, v)` ascending).
fn aggregate_pair_weights(mut raw: Vec<(u64, u32)>) -> Vec<(u64, u64, u32)> {
    if raw.is_empty() {
        return Vec::new();
    }
    if raw.len() > 1 {
        super::super::sort::sort_by_u64_u64_key(&mut raw, |&(key, _)| (key, 0));
    }
    let mut pairs: Vec<(u64, u64, u32)> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let key = raw[i].0;
        let mut total = u64::from(raw[i].1);
        i += 1;
        while i < raw.len() && raw[i].0 == key {
            total += u64::from(raw[i].1);
            i += 1;
        }
        let u = key >> 32;
        let v = key as u32;
        pairs.push((u64::MAX - total, u, v));
    }
    super::super::sort::sort_u64_u64_u32(&mut pairs);
    pairs
}

// Both register classes consult the same weighted neighbors. Recoloring
// never changes register class. Keep copy edges before ties and preserve
// input order within each list, including duplicate edges and equal votes.
#[derive(Default)]
struct Neighbors {
    offsets: Vec<usize>,
    edges: Vec<(u32, u32)>,
}

impl Neighbors {
    fn populate(
        &mut self,
        values: usize,
        copies: &[(u32, u32, u32)],
        ties: &[(u32, u32, u32)],
        locs: &[Loc],
        need_gp: bool,
        need_xmm: bool,
    ) {
        let keep = |a: u32, b: u32| -> bool {
            match (locs[a as usize], locs[b as usize]) {
                (Loc::Gp(_), Loc::Gp(_)) => need_gp,
                (Loc::Xmm(_), Loc::Xmm(_)) => need_xmm,
                _ => false,
            }
        };
        let edges = copies.iter().chain(ties);
        self.offsets.clear();
        if self.offsets.capacity() > 16_384 && values <= 4096 {
            self.offsets.shrink_to(4096);
        }
        self.offsets.resize(values + 1, 0);
        for &(a, b, _) in edges.clone() {
            if keep(a, b) {
                self.offsets[a as usize] += 1;
                self.offsets[b as usize] += 1;
            }
        }
        let mut end = 0;
        for offset in &mut self.offsets {
            end += *offset;
            *offset = end;
        }
        // Fill backwards so the end offsets become the final starts.
        self.edges.clear();
        if self.edges.capacity() > 16_384 && end <= 4096 {
            self.edges.shrink_to(4096);
        }
        self.edges.resize(end, (0, 0));
        for &(a, b, w) in edges.rev() {
            if keep(a, b) {
                self.offsets[b as usize] -= 1;
                self.edges[self.offsets[b as usize]] = (a, w);
                self.offsets[a as usize] -= 1;
                self.edges[self.offsets[a as usize]] = (b, w);
            }
        }
    }
}

/// Reusable worker-local scratch buffers for `coalesce::apply_with_scratch`.
#[derive(Default)]
pub(super) struct CoalesceScratch {
    tentative: Vec<Loc>,
    incoming: Neighbors,
    pinned: Vec<bool>,
    val_to_iv: Vec<u32>,
}

impl std::ops::Index<usize> for Neighbors {
    type Output = [(u32, u32)];

    #[inline]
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
    pinned: &mut Vec<bool>,
    val_to_iv: &mut Vec<u32>,
    work: &mut Work,
) -> Option<()> {
    if gps.is_empty() || gp_pool.is_empty() {
        return Some(());
    }
    let gp_pool_mask = gp_pool.iter().fold(0u16, |m, g| m | (1u16 << g.id()));
    let mut reg_by_id = [Gp::Rax; 16];
    for &g in gp_pool {
        reg_by_id[g.id() as usize] = g;
    }
    pinned.clear();
    if pinned.capacity() > 16_384 && locs.len() <= 4096 {
        pinned.shrink_to(4096);
    }
    pinned.resize(locs.len(), false);
    for loc in &*locs {
        if let Loc::RematAddr { base_val, .. } = loc {
            pinned[base_val.0 as usize] = true;
        }
    }
    val_to_iv.clear();
    if val_to_iv.capacity() > 16_384 && locs.len() <= 4096 {
        val_to_iv.shrink_to(4096);
    }
    val_to_iv.resize(locs.len(), u32::MAX);
    let mut init_segs: [Vec<(u32, u32)>; 16] = Default::default();
    for (idx, iv) in gps.iter().enumerate() {
        val_to_iv[iv.val as usize] = idx as u32;
        if let Loc::Gp(g) = locs[iv.val as usize] {
            let single = [(iv.start, iv.end)];
            init_segs[g.id() as usize].extend_from_slice(segments(iv, pool, &single));
        }
    }
    let mut occupied: [Occupied; 16] = Default::default();
    for (rid, segs) in init_segs.into_iter().enumerate() {
        if !segs.is_empty() {
            occupied[rid] = Occupied::from_segments(segs)?;
        }
    }

    let run_single_pass = |max_iters: usize,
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
                if pinned[index] {
                    continue;
                }
                let nbrs = &incoming[index];
                if nbrs.is_empty() {
                    continue;
                }
                work.take(nbrs.len())?;
                // Accumulate GP register votes in O(deg), preserving first-encounter tie order.
                let mut gp_votes = [0u64; 16];
                let mut order = [0u8; 16];
                let mut n_ord = 0usize;
                for &(other, weight) in nbrs {
                    if let Loc::Gp(g) = locs[other as usize] {
                        let rid = g.id() as usize;
                        if gp_votes[rid] == 0 {
                            order[n_ord] = g.id();
                            n_ord += 1;
                        }
                        gp_votes[rid] += u64::from(weight);
                    }
                }
                if n_ord == 0 {
                    continue;
                }
                if let Some(hint) = abi[index] {
                    let h = hint.id() as usize;
                    if gp_votes[h] != 0 {
                        gp_votes[h] += 2;
                    }
                }
                let cur_id = current.id() as usize;
                let current_votes = gp_votes[cur_id];
                let mut tried_mask = 1u16 << cur_id;
                loop {
                    let mut best_rid = u8::MAX;
                    let mut best_w = current_votes;
                    for &rid in &order[..n_ord] {
                        if (tried_mask & (1u16 << rid)) != 0 {
                            continue;
                        }
                        let w = gp_votes[rid as usize];
                        if w > best_w {
                            best_w = w;
                            best_rid = rid;
                        }
                    }
                    if best_rid == u8::MAX {
                        break;
                    }
                    tried_mask |= 1u16 << best_rid;
                    let reg = reg_by_id[best_rid as usize];
                    if !gp_allowed_for(iv, reg, gp_pool_mask, gp_callee_mask)
                        || !fits(&occupied[best_rid as usize], iv, pool, work)?
                    {
                        continue;
                    }
                    mark(&mut occupied[cur_id], iv, pool, false)?;
                    mark(&mut occupied[best_rid as usize], iv, pool, true)?;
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
    let mut raw_pairs: Vec<(u64, u32)> = Vec::new();
    for &(a, b, w) in copy_edges.iter().chain(tie_edges.iter()) {
        if a == b || pinned[a as usize] || pinned[b as usize] {
            continue;
        }
        if matches!(locs[a as usize], Loc::Gp(_))
            && matches!(locs[b as usize], Loc::Gp(_))
            && locs[a as usize] != locs[b as usize]
        {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            raw_pairs.push(((u64::from(lo) << 32) | u64::from(hi), w));
        }
    }
    if !raw_pairs.is_empty() {
        let pairs = aggregate_pair_weights(raw_pairs);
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
            let nbrs_u = &incoming[u as usize];
            let nbrs_v = &incoming[v as usize];
            work.take(nbrs_u.len() + nbrs_v.len() + 1)?;
            let mut score = [0u64; 16];
            let mut cur_score = 0u64;
            for &(nbr, w) in nbrs_u {
                if nbr != v
                    && let Loc::Gp(g) = locs[nbr as usize]
                {
                    let wu = u64::from(w);
                    score[g.id() as usize] += wu;
                    if g == ru {
                        cur_score += wu;
                    }
                }
            }
            for &(nbr, w) in nbrs_v {
                if nbr != u
                    && let Loc::Gp(g) = locs[nbr as usize]
                {
                    let wu = u64::from(w);
                    score[g.id() as usize] += wu;
                    if g == rv {
                        cur_score += wu;
                    }
                }
            }
            if let Some(hu) = abi[u as usize] {
                score[hu.id() as usize] += 2;
                if hu == ru {
                    cur_score += 2;
                }
            }
            if let Some(hv) = abi[v as usize] {
                score[hv.id() as usize] += 2;
                if hv == rv {
                    cur_score += 2;
                }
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
                let new_score = edge_w + score[cand.id() as usize];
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
    val_to_iv: &mut Vec<u32>,
    work: &mut Work,
) -> Option<()> {
    if fps.is_empty() || xmm_pool.is_empty() {
        return Some(());
    }
    let xmm_pool_mask = xmm_pool.iter().fold(0u32, |m, x| m | (1u32 << x.id()));
    let mut reg_by_id = [Xmm::Xmm0; 32];
    for &x in xmm_pool {
        reg_by_id[x.id() as usize] = x;
    }
    val_to_iv.clear();
    if val_to_iv.capacity() > 16_384 && locs.len() <= 4096 {
        val_to_iv.shrink_to(4096);
    }
    val_to_iv.resize(locs.len(), u32::MAX);
    let mut init_segs: [Vec<(u32, u32)>; 32] = std::array::from_fn(|_| Vec::new());
    for (idx, iv) in fps.iter().enumerate() {
        val_to_iv[iv.val as usize] = idx as u32;
        if let Loc::Xmm(x) = locs[iv.val as usize] {
            let single = [(iv.start, iv.end)];
            init_segs[x.id() as usize].extend_from_slice(segments(iv, pool, &single));
        }
    }
    let mut occupied: [Occupied; 32] = std::array::from_fn(|_| Occupied::default());
    for (rid, segs) in init_segs.into_iter().enumerate() {
        if !segs.is_empty() {
            occupied[rid] = Occupied::from_segments(segs)?;
        }
    }

    let run_single_pass = |max_iters: usize,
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
                let nbrs = &incoming[index];
                if nbrs.is_empty() {
                    continue;
                }
                work.take(nbrs.len())?;
                let mut xmm_votes = [0u64; 32];
                let mut order = [0u8; 32];
                let mut n_ord = 0usize;
                for &(other, weight) in nbrs {
                    if let Loc::Xmm(x) = locs[other as usize] {
                        let rid = x.id() as usize;
                        if xmm_votes[rid] == 0 {
                            order[n_ord] = x.id();
                            n_ord += 1;
                        }
                        xmm_votes[rid] += u64::from(weight);
                    }
                }
                if n_ord == 0 {
                    continue;
                }
                if let Some(hint) = abi_xmm[index] {
                    let h = hint.id() as usize;
                    if xmm_votes[h] != 0 {
                        xmm_votes[h] += 2;
                    }
                }
                let cur_id = current.id() as usize;
                let current_votes = xmm_votes[cur_id];
                let mut tried_mask = 1u32 << cur_id;
                loop {
                    let mut best_rid = u8::MAX;
                    let mut best_w = current_votes;
                    for &rid in &order[..n_ord] {
                        if (tried_mask & (1u32 << rid)) != 0 {
                            continue;
                        }
                        let w = xmm_votes[rid as usize];
                        if w > best_w {
                            best_w = w;
                            best_rid = rid;
                        }
                    }
                    if best_rid == u8::MAX {
                        break;
                    }
                    tried_mask |= 1u32 << best_rid;
                    let reg = reg_by_id[best_rid as usize];
                    if !xmm_allowed_for(iv, reg, xmm_pool_mask)
                        || !fits(&occupied[best_rid as usize], iv, pool, work)?
                    {
                        continue;
                    }
                    mark(&mut occupied[cur_id], iv, pool, false)?;
                    mark(&mut occupied[best_rid as usize], iv, pool, true)?;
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
    let mut raw_pairs: Vec<(u64, u32)> = Vec::new();
    for &(a, b, w) in copy_edges.iter().chain(tie_edges.iter()) {
        if a == b {
            continue;
        }
        if matches!(locs[a as usize], Loc::Xmm(_))
            && matches!(locs[b as usize], Loc::Xmm(_))
            && locs[a as usize] != locs[b as usize]
        {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            raw_pairs.push(((u64::from(lo) << 32) | u64::from(hi), w));
        }
    }
    if !raw_pairs.is_empty() {
        let pairs = aggregate_pair_weights(raw_pairs);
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
            let nbrs_u = &incoming[u as usize];
            let nbrs_v = &incoming[v as usize];
            work.take(nbrs_u.len() + nbrs_v.len() + 1)?;
            let mut score = [0u64; 32];
            let mut cur_score = 0u64;
            for &(nbr, w) in nbrs_u {
                if nbr != v
                    && let Loc::Xmm(x) = locs[nbr as usize]
                {
                    let wu = u64::from(w);
                    score[x.id() as usize] += wu;
                    if x == ru {
                        cur_score += wu;
                    }
                }
            }
            for &(nbr, w) in nbrs_v {
                if nbr != u
                    && let Loc::Xmm(x) = locs[nbr as usize]
                {
                    let wu = u64::from(w);
                    score[x.id() as usize] += wu;
                    if x == rv {
                        cur_score += wu;
                    }
                }
            }
            if let Some(hu) = abi_xmm[u as usize] {
                score[hu.id() as usize] += 2;
                if hu == ru {
                    cur_score += 2;
                }
            }
            if let Some(hv) = abi_xmm[v as usize] {
                score[hv.id() as usize] += 2;
                if hv == rv {
                    cur_score += 2;
                }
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
                let new_score = edge_w + score[cand.id() as usize];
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

fn representative(parent: &mut [u32], mut v: u32) -> u32 {
    while parent[v as usize] != v {
        parent[v as usize] = parent[parent[v as usize] as usize];
        v = parent[v as usize];
    }
    v
}

#[derive(Default)]
struct SpillSlotState {
    end: u32,
    has_holes: bool,
    occupied: Occupied,
}

impl SpillSlotState {
    #[inline]
    fn fits_group(
        &self,
        group_start: u32,
        ivs: &[&Interval],
        pool: &[(u32, u32)],
        work: &mut Work,
    ) -> Option<bool> {
        if self.end <= group_start {
            return Some(true);
        }
        if !self.has_holes {
            return Some(false);
        }
        for &iv in ivs {
            if !fits(&self.occupied, iv, pool, work)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn add_group(&mut self, ivs: &[&Interval], pool: &[(u32, u32)]) -> Option<()> {
        let adds_holes = ivs.len() > 1 || ivs[0].seg_len != 0;
        if adds_holes && !self.has_holes {
            self.has_holes = true;
        }
        if self.has_holes {
            for &iv in ivs {
                mark(&mut self.occupied, iv, pool, true)?;
                self.end = self.end.max(iv.end);
            }
        } else {
            self.end = self.end.max(ivs[0].end);
        }
        Some(())
    }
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
    let mut reserved = vec![false; usize::try_from(frame).ok()?.div_ceil(8)];
    let mut frame_floor = 0i32;
    let mut val_to_spill = vec![u32::MAX; locs.len()];
    let mut spill_ivs: Vec<&Interval> = Vec::new();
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
            val_to_spill[val] = spill_ivs.len() as u32;
            spill_ivs.push(iv);
        }
    }
    let n_spills = spill_ivs.len();
    if n_spills == 0 {
        return Some(frame_floor);
    }

    let mut raw_pairs: Vec<(u64, u32)> = Vec::new();
    for &(p, a, weight) in edges {
        let sp = val_to_spill[p as usize];
        let sa = val_to_spill[a as usize];
        if sp == u32::MAX || sa == u32::MAX || sp == sa {
            continue;
        }
        let (lo, hi) = if sp < sa { (sp, sa) } else { (sa, sp) };
        raw_pairs.push(((u64::from(lo) << 32) | u64::from(hi), weight));
    }
    if raw_pairs.is_empty() {
        // No copy edges between scalar spills: `color_spills` already colored them.
        return Some(frame);
    }

    let pairs = aggregate_pair_weights(raw_pairs);
    let mut parent: Vec<u32> = (0..n_spills as u32).collect();
    // `group_ivs[s]` is allocated lazily only when `s` becomes a multi-interval group.
    let mut group_ivs: Vec<Vec<&Interval>> = Vec::new();
    let mut group_idx: Vec<u32> = vec![u32::MAX; n_spills];
    // `group_live[s]` holds sorted disjoint segments for merged groups (`group_idx[s] != u32::MAX`).
    let mut group_live: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut merged_any = false;
    let mut merge_buf: Vec<(u32, u32)> = Vec::new();

    for (_, a_u64, b_u32) in pairs {
        let mut a = representative(&mut parent, a_u64 as u32) as usize;
        let mut b = representative(&mut parent, b_u32) as usize;
        if a == b {
            continue;
        }
        let ga = group_idx[a];
        let gb = group_idx[b];
        let len_a = if ga == u32::MAX {
            spill_ivs[a].seg_len.max(1) as usize
        } else {
            group_live[ga as usize].len()
        };
        let len_b = if gb == u32::MAX {
            spill_ivs[b].seg_len.max(1) as usize
        } else {
            group_live[gb as usize].len()
        };
        if len_a < len_b {
            std::mem::swap(&mut a, &mut b);
        }
        let ga = group_idx[a];
        let gb = group_idx[b];
        let fa = [(spill_ivs[a].start, spill_ivs[a].end)];
        let fb = [(spill_ivs[b].start, spill_ivs[b].end)];
        let sa: &[(u32, u32)] = if ga == u32::MAX {
            segments(spill_ivs[a], pool, &fa)
        } else {
            &group_live[ga as usize]
        };
        let sb: &[(u32, u32)] = if gb == u32::MAX {
            segments(spill_ivs[b], pool, &fb)
        } else {
            &group_live[gb as usize]
        };
        if !slices_disjoint(sa, sb, work)? {
            continue;
        }
        // Merge sorted disjoint slices `sa` and `sb` into `merge_buf`.
        merge_buf.clear();
        merge_buf.reserve(sa.len() + sb.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < sa.len() && j < sb.len() {
            if sa[i].0 < sb[j].0 {
                if sa[i].0 != sa[i].1 {
                    merge_buf.push(sa[i]);
                }
                i += 1;
            } else {
                if sb[j].0 != sb[j].1 {
                    merge_buf.push(sb[j]);
                }
                j += 1;
            }
        }
        for &seg in &sa[i..] {
            if seg.0 != seg.1 {
                merge_buf.push(seg);
            }
        }
        for &seg in &sb[j..] {
            if seg.0 != seg.1 {
                merge_buf.push(seg);
            }
        }
        let target_g = if ga == u32::MAX {
            let gi = group_ivs.len() as u32;
            group_ivs.push(vec![spill_ivs[a]]);
            group_live.push(Vec::new());
            group_idx[a] = gi;
            gi as usize
        } else {
            ga as usize
        };
        group_live[target_g].clear();
        group_live[target_g].extend_from_slice(&merge_buf);
        if gb == u32::MAX {
            group_ivs[target_g].push(spill_ivs[b]);
        } else {
            let moved = std::mem::take(&mut group_ivs[gb as usize]);
            group_ivs[target_g].extend(moved);
            group_live[gb as usize].clear();
        }
        parent[b] = a as u32;
        merged_any = true;
    }

    if !merged_any {
        return Some(frame);
    }

    let mut order: Vec<(u64, u64, u32)> = Vec::with_capacity(n_spills);
    for s in 0..n_spills {
        if parent[s] != s as u32 {
            continue;
        }
        let gi = group_idx[s];
        let (start, weight) = if gi == u32::MAX {
            let iv = spill_ivs[s];
            (iv.start, u64::from(uses[iv.val as usize]) + 1)
        } else {
            let grp = &group_ivs[gi as usize];
            let weight = grp
                .iter()
                .map(|iv| u64::from(uses[iv.val as usize]) + 1)
                .sum::<u64>();
            let start = grp.iter().map(|iv| iv.start).min().unwrap();
            (start, weight)
        };
        order.push((u64::from(start), u64::MAX - weight, s as u32));
    }
    super::super::sort::sort_u64_u64_u32(&mut order);

    // Note: if a single-interval contiguous spill lands in a slot that later accepts a
    // hole-bearing group, `SpillSlotState` needs the prior interval's segments recorded.
    // Track the last contiguous end-range so we can materialize `occupied` lazily ONLY if a
    // hole-bearing group ever enters a previously-contiguous slot!
    let mut colors: Vec<SpillSlotState> = Vec::new();
    let mut color_contig_tail: Vec<Vec<(u32, u32)>> = Vec::new();
    for (start_u64, _, s_u32) in order {
        let group_start = start_u64 as u32;
        let s = s_u32 as usize;
        let gi = group_idx[s];
        let single_iv = [spill_ivs[s]];
        let ivs: &[&Interval] = if gi == u32::MAX {
            &single_iv
        } else {
            &group_ivs[gi as usize]
        };
        let mut slot = 0usize;
        loop {
            work.take(1)?;
            if reserved.get(slot) != Some(&true) {
                let free = match colors.get(slot) {
                    None => true,
                    Some(color) => color.fits_group(group_start, ivs, pool, work)?,
                };
                if free {
                    break;
                }
            }
            slot += 1;
        }
        if colors.len() <= slot {
            colors.resize_with(slot + 1, SpillSlotState::default);
            color_contig_tail.resize_with(slot + 1, Vec::new);
        }
        let offset = i32::try_from(slot.checked_mul(8)?).ok()?;
        let st = &mut colors[slot];
        let is_holed = ivs.len() > 1 || ivs[0].seg_len != 0;
        if is_holed && !st.has_holes {
            // Materialize any prior contiguous intervals stored in `color_contig_tail[slot]`.
            let prior = std::mem::take(&mut color_contig_tail[slot]);
            if !prior.is_empty() {
                st.occupied = Occupied::from_segments(prior)?;
            }
            st.has_holes = true;
        }
        if st.has_holes {
            st.add_group(ivs, pool)?;
        } else {
            let iv = ivs[0];
            if iv.start != iv.end {
                color_contig_tail[slot].push((iv.start, iv.end));
            }
            st.end = st.end.max(iv.end);
        }
        for &iv in ivs {
            locs[iv.val as usize] = Loc::Spill(offset);
        }
    }
    let bytes = i32::try_from(colors.len().checked_mul(8)?).ok()?;
    Some(frame_floor.max(bytes))
}

#[cfg(test)]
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
    let mut scratch = CoalesceScratch::default();
    apply_with_scratch(
        &edges,
        gps,
        fps,
        pool,
        locs,
        uses,
        gp_pool,
        gp_callee_mask,
        abi_gp,
        xmm_pool,
        abi_xmm,
        spill_limit,
        frame,
        &mut scratch,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_with_scratch(
    edges: &JoinEdges,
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
    scratch: &mut CoalesceScratch,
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
    // Bit-exact mismatch pre-check: if every GP-GP edge already agrees, neither single-pass
    // recoloring nor pairwise coalescing can move any GP interval (same for XMM-XMM edges).
    let check_gp = !gps.is_empty() && !gp_pool.is_empty();
    let check_xmm = !fps.is_empty() && !xmm_pool.is_empty();
    let check_spill = *frame != 0 && !copy_slice.is_empty();
    let mut need_gp = false;
    let mut need_xmm = false;
    let mut need_spill = false;
    for &(a, b, _) in copy_slice {
        match (locs[a as usize], locs[b as usize]) {
            (Loc::Gp(ga), Loc::Gp(gb)) if check_gp && ga != gb => need_gp = true,
            (Loc::Xmm(xa), Loc::Xmm(xb)) if check_xmm && xa != xb => need_xmm = true,
            (Loc::Spill(_), Loc::Spill(_)) if check_spill => need_spill = true,
            _ => {}
        }
        if (!check_gp || need_gp) && (!check_xmm || need_xmm) && (!check_spill || need_spill) {
            break;
        }
    }
    if (check_gp && !need_gp) || (check_xmm && !need_xmm) {
        for &(a, b, _) in tie_slice {
            match (locs[a as usize], locs[b as usize]) {
                (Loc::Gp(ga), Loc::Gp(gb)) if check_gp && ga != gb => need_gp = true,
                (Loc::Xmm(xa), Loc::Xmm(xb)) if check_xmm && xa != xb => need_xmm = true,
                _ => {}
            }
            if (!check_gp || need_gp) && (!check_xmm || need_xmm) {
                break;
            }
        }
    }
    if !need_gp && !need_xmm && !need_spill {
        return;
    }
    // Publish only a complete coloring. Frame size and location table always use the same
    // assignment, including when the bounded optional search runs out of work.
    scratch.tentative.clear();
    if scratch.tentative.capacity() > 16_384 && locs.len() <= 4096 {
        scratch.tentative.shrink_to(4096);
    }
    scratch.tentative.extend_from_slice(locs);
    let mut work = Work(MAX_WORK);
    let mut regs_ok = true;
    if need_gp || need_xmm {
        scratch
            .incoming
            .populate(locs.len(), copy_slice, tie_slice, locs, need_gp, need_xmm);
        if need_gp {
            regs_ok = recolor_gp_registers(
                &scratch.incoming,
                gps,
                pool,
                copy_slice,
                tie_slice,
                gp_pool,
                gp_callee_mask,
                abi_gp,
                &mut scratch.tentative,
                &mut scratch.pinned,
                &mut scratch.val_to_iv,
                &mut work,
            )
            .is_some();
        }
        if regs_ok && need_xmm {
            regs_ok = recolor_xmm_registers(
                &scratch.incoming,
                fps,
                pool,
                copy_slice,
                tie_slice,
                xmm_pool,
                abi_xmm,
                &mut scratch.tentative,
                &mut scratch.val_to_iv,
                &mut work,
            )
            .is_some();
        }
    }
    if regs_ok {
        if !need_spill {
            std::mem::swap(locs, &mut scratch.tentative);
        } else if let Some(bytes) = pack_spills(
            gps,
            fps,
            pool,
            &mut scratch.tentative,
            copy_slice,
            uses,
            *frame,
            &mut work,
        ) && bytes <= *frame
            && i64::from(bytes) <= spill_limit
        {
            std::mem::swap(locs, &mut scratch.tentative);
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

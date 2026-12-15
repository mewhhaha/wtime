//! Control-flow graphs, dominators, and branch simplification.

use super::{HashMap, HashSet, PassResult, Res, fx_map, fx_set};
use crate::x64::ir::{
    Block, BlockId, BrTableData, ByteMaskCombine, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op,
    OptIrScratch, StoreKind, Term, Val, ValRange, optimize_ir_with_budget_and_scratch,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN,
};

// ============================================================================
// 1. CFG Rebuild, Single-Pred Block Merging, Dominators (CHK), & Natural Loops
// ============================================================================

/// Reusable worker-local scratch buffers for `CfgDom::compute_into` and `rebuild_cfg_and_prune_into`,
/// eliminating per-function `Vec<Vec<u32>>` and temporary allocation churn.
#[derive(Default)]
pub struct CfgScratch {
    succ_seen: Vec<u32>,
    visited: Vec<bool>,
    dfs: Vec<(u32, usize)>,
    pred_counts: Vec<u32>,
    dom_child_counts: Vec<u32>,
    edge_in: Vec<u32>,
    reachable: Vec<bool>,
    stack: Vec<u32>,
    merged_away: Vec<bool>,
    subst: Vec<Val>,
    remap: Vec<u32>,
    bt_remap: Vec<u32>,
    loop_hdrs: Vec<bool>,
    rpo_tmp: Vec<u32>,
    succ_offs_tmp: Vec<u32>,
    succ_data_tmp: Vec<u32>,
}

/// Stage 2's worker-local analysis. Invalidating it preserves the backing buffers.
#[derive(Default)]
pub(super) struct CfgCache {
    dom: CfgDom,
    scratch: CfgScratch,
    prune_scratch: PruneScratch,
    valid: bool,
    needs_prune: bool,
    branches: Vec<(usize, BlockId, BlockId)>,
    #[cfg(debug_assertions)]
    fingerprint: Vec<u32>,
    #[cfg(debug_assertions)]
    check: (CfgDom, CfgScratch, Vec<u32>),
}

impl CfgCache {
    pub fn reset(&mut self, needs_prune: bool) {
        self.valid = false;
        self.needs_prune = needs_prune;
    }

    pub fn invalidate_cfg(&mut self) {
        self.reset(true);
    }

    pub fn analysis(&mut self, ir: &IrFunc, budget: Option<&CompileBudget>) -> Res<&CfgDom> {
        if !self.valid {
            self.dom.compute_into(ir, budget, &mut self.scratch)?;
            self.record_analysis(ir);
        }
        #[cfg(debug_assertions)]
        self.check_analysis(ir);
        Ok(&self.dom)
    }

    /// Compact only at the pass boundaries that call for it. A pass can request
    /// current analysis between a CFG edit and the scheduled compaction.
    pub fn prune(&mut self, ir: &mut IrFunc, budget: Option<&CompileBudget>) -> Res<bool> {
        if !self.needs_prune {
            return Ok(false);
        }
        self.valid = false;
        rebuild_cfg_and_prune_into(ir, &mut self.dom, budget, &mut self.scratch)?;
        self.needs_prune = false;
        self.record_analysis(ir);
        Ok(true)
    }

    pub fn prune_params(&mut self, ir: &mut IrFunc, budget: Option<&CompileBudget>) -> Res<()> {
        self.analysis(ir, budget)?;
        let result = prune_block_params_impl(ir, &self.dom, budget, &mut self.prune_scratch)?;
        if result.changed_cfg {
            self.invalidate_cfg();
        }
        Ok(())
    }

    pub fn prune_nonempty_params(
        &mut self,
        ir: &mut IrFunc,
        budget: Option<&CompileBudget>,
    ) -> Res<()> {
        if ir.blocks.iter().skip(1).any(|b| !b.params.is_empty()) {
            self.prune_params(ir, budget)?;
        }
        Ok(())
    }

    pub fn if_convert_diamonds(&mut self, ir: &mut IrFunc) -> bool {
        if ir.blocks.len() < 3 {
            return false;
        }
        let changed = if_convert_trivial_diamonds(ir, self.exact_incoming_edges(ir));
        if changed {
            self.invalidate_cfg();
        }
        changed
    }

    pub fn thread_empty_trampolines(&mut self, ir: &mut IrFunc) -> bool {
        if ir.blocks.len() <= 2 {
            return false;
        }
        let changed = thread_empty_branch_trampolines(ir, self.exact_incoming_edges(ir));
        if changed {
            self.invalidate_cfg();
        }
        changed
    }

    fn exact_incoming_edges(&mut self, ir: &IrFunc) -> &mut [u32] {
        let counts = &mut self.scratch.edge_in;
        counts.clear();
        // Early parameter pruning can coalesce parallel br_table edges after
        // recording bb.preds. Count those functions from the live terminators.
        if self.needs_prune || !ir.br_tables.is_empty() {
            counts.resize(ir.blocks.len(), 0);
            for bb in &ir.blocks {
                bb.term.for_each_succ(&ir.br_tables, |target| {
                    if let Some(count) = counts.get_mut(target.0 as usize) {
                        *count = count.saturating_add(1);
                    }
                });
            }
        } else {
            // Early pruning and CFG compaction record edge multiplicity on each block.
            counts.extend(ir.blocks.iter().map(|bb| bb.preds));
            #[cfg(debug_assertions)]
            {
                let mut fresh = vec![0u32; counts.len()];
                for bb in &ir.blocks {
                    bb.term.for_each_succ(&ir.br_tables, |target| {
                        fresh[target.0 as usize] += 1;
                    });
                }
                debug_assert_eq!(*counts, fresh, "stale Stage 2 predecessor counts");
            }
        }
        counts
    }

    /// The shared peephole pass can fold or invert conditional branches. Compare their
    /// ordered targets, including duplicate edges, since RPO depends on successor order.
    pub fn optimize_ir(
        &mut self,
        ir: &mut IrFunc,
        budget: Option<&CompileBudget>,
        scratch: &mut OptIrScratch,
    ) -> Res<()> {
        if self.needs_prune && !self.valid {
            return optimize_ir_with_budget_and_scratch(ir, budget, scratch);
        }
        self.branches.clear();
        self.branches
            .extend(ir.blocks.iter().enumerate().filter_map(|(i, bb)| {
                branch_targets(bb.term).map(|(then_bb, else_bb)| (i, then_bb, else_bb))
            }));
        optimize_ir_with_budget_and_scratch(ir, budget, scratch)?;
        for &(i, then_bb, else_bb) in &self.branches {
            let Some(targets) = branch_targets(ir.blocks[i].term) else {
                self.invalidate_cfg();
                break;
            };
            if targets == (then_bb, else_bb) {
                continue;
            }
            if targets == (else_bb, then_bb) {
                // Inverting a branch changes DFS ordering without exposing CFG cleanup.
                self.valid = false;
            } else {
                self.invalidate_cfg();
                break;
            }
        }
        Ok(())
    }

    fn record_analysis(&mut self, _ir: &IrFunc) {
        self.valid = true;
        #[cfg(debug_assertions)]
        write_cfg_fingerprint(_ir, &mut self.fingerprint);
    }

    #[cfg(debug_assertions)]
    pub fn check_analysis(&mut self, ir: &IrFunc) {
        if !self.valid {
            return;
        }
        let (fresh, scratch, fingerprint) = &mut self.check;
        write_cfg_fingerprint(ir, fingerprint);
        debug_assert_eq!(
            &self.fingerprint, fingerprint,
            "Stage 2 CFG changed without cache invalidation"
        );
        fresh.compute_into(ir, None, scratch).unwrap();
        let cached = &self.dom;
        debug_assert_eq!(cached.succ_offs, fresh.succ_offs);
        debug_assert_eq!(cached.succ_data, fresh.succ_data);
        debug_assert_eq!(cached.pred_offs, fresh.pred_offs);
        debug_assert_eq!(cached.pred_data, fresh.pred_data);
        debug_assert_eq!(cached.rpo, fresh.rpo);
        debug_assert_eq!(cached.rpo_pos, fresh.rpo_pos);
        debug_assert_eq!(cached.idom, fresh.idom);
        debug_assert_eq!(cached.dom_child_offs, fresh.dom_child_offs);
        debug_assert_eq!(cached.dom_child_data, fresh.dom_child_data);
    }
}

fn branch_targets(term: Term) -> Option<(BlockId, BlockId)> {
    match term {
        Term::BranchIf {
            then_bb, else_bb, ..
        }
        | Term::CmpBranch {
            then_bb, else_bb, ..
        } => Some((then_bb, else_bb)),
        _ => None,
    }
}

/// Exact fingerprint with a delimiter per block. Preserve edge order and multiplicity.
#[cfg(debug_assertions)]
fn write_cfg_fingerprint(ir: &IrFunc, edges: &mut Vec<u32>) {
    edges.clear();
    for bb in &ir.blocks {
        bb.term
            .for_each_succ(&ir.br_tables, |target| edges.push(target.0));
        edges.push(u32::MAX);
    }
}

/// Compact flat-CSR CFG + exact Cooper–Harvey–Kennedy dominator tree (zero per-block `Vec`s).
#[derive(Default)]
pub struct CfgDom {
    pub rpo: Vec<u32>,
    pub rpo_pos: Vec<u32>,
    pred_offs: Vec<u32>,
    pred_data: Vec<u32>,
    succ_offs: Vec<u32>,
    succ_data: Vec<u32>,
    pub idom: Vec<u32>,
    dom_child_offs: Vec<u32>,
    dom_child_data: Vec<u32>,
    natural_loops: std::sync::OnceLock<Vec<NaturalLoop>>,
}

pub(super) enum LoopMembers {
    /// Small natural loops (`<= 16` blocks): inline linear scan with zero heap allocation.
    Small { len: u8, elems: [u32; 16] },
    /// Larger natural loops: sorted block IDs queried via binary search.
    Sorted(Vec<u32>),
}

impl LoopMembers {
    #[inline]
    pub(super) fn contains(&self, b: &u32) -> bool {
        match self {
            LoopMembers::Small { len, elems } => elems[..*len as usize].contains(b),
            LoopMembers::Sorted(v) => v.binary_search(b).is_ok(),
        }
    }
}

pub(super) struct NaturalLoop {
    pub header: u32,
    pub body: Vec<u32>,
    pub members: LoopMembers,
}

impl CfgDom {
    /// Marks every block belonging to any natural loop without allocating `NaturalLoop` bodies.
    pub(super) fn mark_loop_blocks(&self, out: &mut [bool]) {
        if self.rpo.is_empty() {
            return;
        }
        let mut work = Vec::new();
        for &latch in &self.rpo {
            let l_rpo = self.rpo_pos[latch as usize];
            for &header in self.succs(latch) {
                if self.rpo_pos[header as usize] <= l_rpo && self.dominates(header, latch) {
                    out[header as usize] = true;
                    if !out[latch as usize] {
                        out[latch as usize] = true;
                        work.push(latch);
                    }
                    while let Some(block) = work.pop() {
                        if block == header {
                            continue;
                        }
                        for &pred in self.preds(block) {
                            if !out[pred as usize] && self.dominates(header, pred) {
                                out[pred as usize] = true;
                                work.push(pred);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Loop bodies in RPO, ordered innermost first with a header-ID tie-breaker.
    pub(super) fn natural_loops(&self) -> &[NaturalLoop] {
        self.natural_loops.get_or_init(|| {
            let mut backedges: Vec<(u32, u32)> = Vec::new();
            for &latch in &self.rpo {
                let l_rpo = self.rpo_pos[latch as usize];
                for &header in self.succs(latch) {
                    if self.rpo_pos[header as usize] <= l_rpo && self.dominates(header, latch) {
                        backedges.push((header, latch));
                    }
                }
            }
            if backedges.is_empty() {
                return Vec::new();
            }
            crate::x64::sort::sort_u32_pairs(&mut backedges);
            let n_blocks = self.rpo_pos.len();
            let mut stamp = vec![0u32; n_blocks];
            let mut cur_stamp = 0u32;
            let mut work = Vec::new();
            let mut raw_body = Vec::new();
            let mut keyed: Vec<(u32, u32)> = Vec::new();
            let mut loops: Vec<NaturalLoop> = Vec::new();
            let mut i = 0usize;
            while i < backedges.len() {
                let header = backedges[i].0;
                cur_stamp += 1;
                raw_body.clear();
                work.clear();
                stamp[header as usize] = cur_stamp;
                raw_body.push(header);
                while i < backedges.len() && backedges[i].0 == header {
                    let latch = backedges[i].1;
                    i += 1;
                    if stamp[latch as usize] != cur_stamp {
                        stamp[latch as usize] = cur_stamp;
                        raw_body.push(latch);
                        work.push(latch);
                    }
                }
                while let Some(block) = work.pop() {
                    for &pred in self.preds(block) {
                        if stamp[pred as usize] != cur_stamp {
                            stamp[pred as usize] = cur_stamp;
                            raw_body.push(pred);
                            work.push(pred);
                        }
                    }
                }
                let body = if raw_body.len() == 1 {
                    vec![header]
                } else {
                    keyed.clear();
                    keyed.extend(raw_body.iter().map(|&b| (self.rpo_pos[b as usize], b)));
                    crate::x64::sort::sort_u32_pairs(&mut keyed);
                    keyed.iter().map(|&(_, b)| b).collect()
                };
                let members = if raw_body.len() <= 16 {
                    let mut elems = [0u32; 16];
                    elems[..raw_body.len()].copy_from_slice(&raw_body);
                    LoopMembers::Small {
                        len: raw_body.len() as u8,
                        elems,
                    }
                } else {
                    let mut sorted = raw_body.clone();
                    crate::x64::sort::sort_u32(&mut sorted);
                    LoopMembers::Sorted(sorted)
                };
                loops.push(NaturalLoop {
                    header,
                    body,
                    members,
                });
            }
            crate::x64::sort::sort_by_u64_u64_key(&mut loops, |lp| {
                (lp.body.len() as u64, u64::from(lp.header))
            });
            loops
        })
    }

    #[inline]
    pub fn preds(&self, b: u32) -> &[u32] {
        let bi = b as usize;
        let s = self.pred_offs[bi] as usize;
        let e = self.pred_offs[bi + 1] as usize;
        &self.pred_data[s..e]
    }

    #[inline]
    pub fn succs(&self, b: u32) -> &[u32] {
        let bi = b as usize;
        let s = self.succ_offs[bi] as usize;
        let e = self.succ_offs[bi + 1] as usize;
        &self.succ_data[s..e]
    }

    #[inline]
    pub fn dom_children(&self, b: u32) -> &[u32] {
        let bi = b as usize;
        let s = self.dom_child_offs[bi] as usize;
        let e = self.dom_child_offs[bi + 1] as usize;
        &self.dom_child_data[s..e]
    }

    #[allow(dead_code)]
    pub fn compute_with_budget(ir: &IrFunc, budget: Option<&CompileBudget>) -> Res<Self> {
        let mut dom = CfgDom::default();
        let mut scratch = CfgScratch::default();
        dom.compute_into(ir, budget, &mut scratch)?;
        Ok(dom)
    }

    pub fn compute_into(
        &mut self,
        ir: &IrFunc,
        budget: Option<&CompileBudget>,
        sc: &mut CfgScratch,
    ) -> Res<()> {
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        let n = ir.blocks.len();
        self.natural_loops.take();
        self.rpo.clear();
        self.rpo_pos.clear();
        self.pred_offs.clear();
        self.pred_data.clear();
        self.succ_offs.clear();
        self.succ_data.clear();
        self.idom.clear();
        self.dom_child_offs.clear();
        self.dom_child_data.clear();

        if n == 0 {
            self.pred_offs.push(0);
            self.succ_offs.push(0);
            self.dom_child_offs.push(0);
            return Ok(());
        }
        if n == 1 {
            let mut has_self = false;
            ir.blocks[0].term.for_each_succ(&ir.br_tables, |s| {
                if s.0 == 0 {
                    has_self = true;
                }
            });
            self.rpo.push(0);
            self.rpo_pos.push(0);
            self.idom.push(0);
            self.succ_offs.extend_from_slice(&[0, u32::from(has_self)]);
            self.pred_offs.extend_from_slice(&[0, u32::from(has_self)]);
            if has_self {
                self.succ_data.push(0);
                self.pred_data.push(0);
            }
            self.dom_child_offs.extend_from_slice(&[0, 0]);
            return Ok(());
        }

        // 1. Build flat CSR deduplicated successor list in a single pass.
        sc.succ_seen.clear();
        sc.succ_seen.resize(n, u32::MAX);
        self.succ_offs.reserve(n + 1);
        self.succ_offs.push(0);
        for (bi, bb) in ir.blocks.iter().enumerate() {
            if let Some(bg) = budget
                && (bi & 4095) == 4095
            {
                bg.check_deadline()?;
            }
            let stamp = bi as u32;
            bb.term.for_each_succ(&ir.br_tables, |s| {
                let sid = s.0 as usize;
                if sid < n && sc.succ_seen[sid] != stamp {
                    sc.succ_seen[sid] = stamp;
                    self.succ_data.push(s.0);
                }
            });
            self.succ_offs.push(self.succ_data.len() as u32);
        }

        // 2. Iterative DFS postorder -> reverse = RPO.
        sc.visited.clear();
        sc.visited.resize(n, false);
        sc.visited[0] = true;
        sc.dfs.clear();
        sc.dfs.push((0, 0));
        let mut dfs_steps = 0usize;
        while let Some((b, si)) = sc.dfs.last_mut() {
            dfs_steps += 1;
            if let Some(bg) = budget
                && (dfs_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let cur = *b as usize;
            let s_start = self.succ_offs[cur] as usize;
            let s_end = self.succ_offs[cur + 1] as usize;
            if *si < s_end - s_start {
                let nxt = self.succ_data[s_start + *si];
                *si += 1;
                if !sc.visited[nxt as usize] {
                    sc.visited[nxt as usize] = true;
                    sc.dfs.push((nxt, 0));
                }
            } else {
                self.rpo.push(*b);
                sc.dfs.pop();
            }
        }
        self.rpo.reverse();
        self.rpo_pos.resize(n, u32::MAX);
        for (oi, &b) in self.rpo.iter().enumerate() {
            self.rpo_pos[b as usize] = oi as u32;
        }
        self.compute_dom_from_succs_and_rpo(n, budget, sc)
    }

    fn compute_dom_from_succs_and_rpo(
        &mut self,
        n: usize,
        budget: Option<&CompileBudget>,
        sc: &mut CfgScratch,
    ) -> Res<()> {
        // 3. Build flat CSR predecessor list over reachable blocks + detect backedges.
        sc.pred_counts.clear();
        sc.pred_counts.resize(n, 0);
        let mut total_preds = 0usize;
        let mut has_backedge = false;
        for &b in &self.rpo {
            let bp = self.rpo_pos[b as usize];
            let s_start = self.succ_offs[b as usize] as usize;
            let s_end = self.succ_offs[b as usize + 1] as usize;
            for &s in &self.succ_data[s_start..s_end] {
                let sp = self.rpo_pos[s as usize];
                if sp != u32::MAX {
                    sc.pred_counts[s as usize] += 1;
                    total_preds += 1;
                    if sp <= bp {
                        has_backedge = true;
                    }
                }
            }
        }
        self.pred_offs.reserve(n + 1);
        let mut cur_off = 0u32;
        for bi in 0..n {
            self.pred_offs.push(cur_off);
            cur_off += sc.pred_counts[bi];
            sc.pred_counts[bi] = self.pred_offs[bi];
        }
        self.pred_offs.push(cur_off);
        self.pred_data.resize(total_preds, 0);
        for &b in &self.rpo {
            let s_start = self.succ_offs[b as usize] as usize;
            let s_end = self.succ_offs[b as usize + 1] as usize;
            for &s in &self.succ_data[s_start..s_end] {
                if self.rpo_pos[s as usize] != u32::MAX {
                    let pos = sc.pred_counts[s as usize] as usize;
                    sc.pred_counts[s as usize] = (pos + 1) as u32;
                    self.pred_data[pos] = b;
                }
            }
        }

        // 4. Cooper–Harvey–Kennedy exact iterative dominator algorithm (1 pass on DAGs!).
        self.idom.resize(n, u32::MAX);
        self.idom[0] = 0;
        let intersect = |idom: &[u32], rpo_pos: &[u32], mut b1: u32, mut b2: u32| -> u32 {
            while b1 != b2 {
                while rpo_pos[b1 as usize] > rpo_pos[b2 as usize] {
                    b1 = idom[b1 as usize];
                }
                while rpo_pos[b2 as usize] > rpo_pos[b1 as usize] {
                    b2 = idom[b2 as usize];
                }
            }
            b1
        };
        let mut changed = true;
        let mut dom_steps = 0usize;
        while changed {
            changed = false;
            for &b in self.rpo.iter().skip(1) {
                dom_steps += 1;
                if let Some(bg) = budget
                    && (dom_steps & 4095) == 0
                {
                    bg.check_deadline()?;
                }
                let p_start = self.pred_offs[b as usize] as usize;
                let p_end = self.pred_offs[b as usize + 1] as usize;
                let mut new_idom = u32::MAX;
                for &p in &self.pred_data[p_start..p_end] {
                    if self.idom[p as usize] != u32::MAX {
                        new_idom = if new_idom == u32::MAX {
                            p
                        } else {
                            intersect(&self.idom, &self.rpo_pos, p, new_idom)
                        };
                    }
                }
                if new_idom != u32::MAX && self.idom[b as usize] != new_idom {
                    self.idom[b as usize] = new_idom;
                    changed = true;
                }
            }
            if !has_backedge {
                break;
            }
        }

        // 5. Build flat CSR dominator children in RPO order.
        sc.dom_child_counts.clear();
        sc.dom_child_counts.resize(n, 0);
        let mut total_children = 0usize;
        for &b in self.rpo.iter().skip(1) {
            let p = self.idom[b as usize];
            if p != u32::MAX && p != b {
                sc.dom_child_counts[p as usize] += 1;
                total_children += 1;
            }
        }
        self.dom_child_offs.reserve(n + 1);
        let mut cur_ch = 0u32;
        for bi in 0..n {
            self.dom_child_offs.push(cur_ch);
            cur_ch += sc.dom_child_counts[bi];
            sc.dom_child_counts[bi] = self.dom_child_offs[bi];
        }
        self.dom_child_offs.push(cur_ch);
        self.dom_child_data.resize(total_children, 0);
        for &b in self.rpo.iter().skip(1) {
            let p = self.idom[b as usize];
            if p != u32::MAX && p != b {
                let pos = sc.dom_child_counts[p as usize] as usize;
                sc.dom_child_counts[p as usize] = (pos + 1) as u32;
                self.dom_child_data[pos] = b;
            }
        }
        Ok(())
    }

    #[inline]
    pub fn dominates(&self, a: u32, mut b: u32) -> bool {
        if (a as usize) >= self.rpo_pos.len() || (b as usize) >= self.rpo_pos.len() {
            return false;
        }
        if self.rpo_pos[a as usize] == u32::MAX || self.rpo_pos[b as usize] == u32::MAX {
            return false;
        }
        if a == b {
            return true;
        }
        while b != 0 && self.rpo_pos[b as usize] > self.rpo_pos[a as usize] {
            b = self.idom[b as usize];
        }
        b == a
    }
}

fn resolve_subst(subst: &[Val], mut v: Val) -> Val {
    let limit = subst.len();
    let mut hops = 0usize;
    while (v.0 as usize) < limit && subst[v.0 as usize] != v && hops < limit {
        v = subst[v.0 as usize];
        hops += 1;
    }
    v
}

/// Compresses every substitution chain to its root in O(N) amortized so arbitrary-length
/// reverse-order merge chains resolve in 1 hop without any fixed depth cap.
pub(super) fn flatten_subst(subst: &mut [Val]) {
    let n = subst.len();
    for i in 0..n {
        let mut cur = Val(i as u32);
        let mut steps = 0usize;
        while (cur.0 as usize) < n && subst[cur.0 as usize] != cur && steps < n {
            cur = subst[cur.0 as usize];
            steps += 1;
        }
        let root = cur;
        let mut walk = Val(i as u32);
        let mut csteps = 0usize;
        while (walk.0 as usize) < n && subst[walk.0 as usize] != root && csteps < n {
            let nxt = subst[walk.0 as usize];
            subst[walk.0 as usize] = root;
            walk = nxt;
            csteps += 1;
        }
    }
}

pub(super) fn rewrite_op_uses(op: &mut Op, pool: &mut [Val], subst: &[Val]) {
    rewrite_op_uses_with(op, pool, |v| {
        *v = resolve_subst(subst, *v);
    });
}

pub(super) fn rewrite_op_uses_with<F: Fn(&mut Val)>(op: &mut Op, pool: &mut [Val], r: F) {
    match op {
        Op::ConstI32(_)
        | Op::ConstI64(_)
        | Op::ConstF32(_)
        | Op::ConstF64(_)
        | Op::ConstV128(_)
        | Op::GlobalGet(_)
        | Op::MemSize
        | Op::MemSizeIdx(_)
        | Op::MemByteLen(_)
        | Op::DataDrop(_)
        | Op::ElemDrop(_)
        | Op::TableSize(_)
        | Op::ExnGetActive
        | Op::ExnClearActive
        | Op::TagId(_)
        | Op::FuncRef(_)
        | Op::PgoFuncEnter(_)
        | Op::GcNull
        | Op::ExternNull
        | Op::GcConstI31(_)
        | Op::ExternConstI31(_)
        | Op::StructNewDefault(_)
        | Op::Trap(_) => {}
        Op::Copy(a)
        | Op::PgoRecordCi { idx: a, .. }
        | Op::CiCheckTarget { idx: a, .. }
        | Op::I32Eqz(a)
        | Op::I64Eqz(a)
        | Op::I32Clz(a)
        | Op::I32Ctz(a)
        | Op::I32Popcnt(a)
        | Op::I64Clz(a)
        | Op::I64Ctz(a)
        | Op::I64Popcnt(a)
        | Op::I32WrapI64(a)
        | Op::I64ExtendI32S(a)
        | Op::I64ExtendI32U(a)
        | Op::I32Extend8S(a)
        | Op::I32Extend16S(a)
        | Op::I64Extend8S(a)
        | Op::I64Extend16S(a)
        | Op::I64Extend32S(a)
        | Op::I32BinImm(_, a, _)
        | Op::I64BinImm(_, a, _)
        | Op::I32CmpImm(_, a, _)
        | Op::I64CmpImm(_, a, _)
        | Op::F32Un(_, a)
        | Op::F64Un(_, a)
        | Op::F32DemoteF64(a)
        | Op::F64PromoteF32(a)
        | Op::F32ConvertI32S(a)
        | Op::F32ConvertI32U(a)
        | Op::F32ConvertI64S(a)
        | Op::F32ConvertI64U(a)
        | Op::F64ConvertI32S(a)
        | Op::F64ConvertI32U(a)
        | Op::F64ConvertI64S(a)
        | Op::F64ConvertI64U(a)
        | Op::I32ReinterpretF32(a)
        | Op::I64ReinterpretF64(a)
        | Op::F32ReinterpretI32(a)
        | Op::F64ReinterpretI64(a)
        | Op::Trunc(_, a)
        | Op::GlobalSet(_, a)
        | Op::TableGet { idx: a, .. }
        | Op::BoundsCheck { addr: a, .. }
        | Op::Load { addr: a, .. }
        | Op::LoadScaled { addr: a, .. }
        | Op::LoadMem { addr: a, .. }
        | Op::MemGrow(a)
        | Op::MemGrowIdx { delta: a, .. }
        | Op::V128Splat { val: a, .. }
        | Op::V128ExtractLane { v: a, .. }
        | Op::V128Un { a, .. }
        | Op::V128ToI32 { a, .. }
        | Op::ExnSetActive(a)
        | Op::ExnGetTag(a)
        | Op::ExnGetPayload { handle: a, .. }
        | Op::RefI31(a)
        | Op::I31GetS(a)
        | Op::I31GetU(a)
        | Op::AnyConvertExtern(a)
        | Op::ExternConvertAny(a)
        | Op::StructNewDefaultDesc { desc: a, .. }
        | Op::RefGetDesc { obj: a, .. }
        | Op::StructGet { obj: a, .. }
        | Op::ArrayNewDefault { len: a, .. }
        | Op::ArrayLen(a)
        | Op::RefTest { val: a, .. }
        | Op::RefCast { val: a, .. } => r(a),
        Op::I32Bin(_, a, b)
        | Op::I64Bin(_, a, b)
        | Op::AddScaled {
            base: a, idx: b, ..
        }
        | Op::I32Cmp(_, a, b)
        | Op::I64Cmp(_, a, b)
        | Op::F32Cmp(_, a, b)
        | Op::F64Cmp(_, a, b)
        | Op::F32Bin(_, a, b)
        | Op::F64Bin(_, a, b)
        | Op::TableSet { idx: a, val: b, .. }
        | Op::TableGrow {
            init: a, delta: b, ..
        }
        | Op::Store {
            addr: a, val: b, ..
        }
        | Op::StoreScaled {
            addr: a, val: b, ..
        }
        | Op::StoreMem {
            addr: a, val: b, ..
        }
        | Op::V128LoadLane {
            addr: a, vec: b, ..
        }
        | Op::V128LoadLaneMem {
            addr: a, vec: b, ..
        }
        | Op::V128StoreLane {
            addr: a, vec: b, ..
        }
        | Op::V128StoreLaneMem {
            addr: a, vec: b, ..
        }
        | Op::V128ReplaceLane { v: a, x: b, .. }
        | Op::V128Shuffle { a, b, .. }
        | Op::V128Bin { a, b, .. }
        | Op::V128Shift { v: a, shift: b, .. }
        | Op::MemCopyConst { dst: a, src: b, .. }
        | Op::MemFillConst { dst: a, val: b, .. }
        | Op::MemByteSum {
            base: a, count: b, ..
        }
        | Op::MemByteBlur3Div {
            base: a, count: b, ..
        }
        | Op::RefEq(a, b)
        | Op::RefTestDescEq {
            val: a, desc: b, ..
        }
        | Op::RefCastDescEq {
            val: a, desc: b, ..
        }
        | Op::StructSet { obj: a, val: b, .. }
        | Op::ArrayNew {
            init: a, len: b, ..
        }
        | Op::ArrayNewData { src: a, len: b, .. }
        | Op::ArrayNewElem { src: a, len: b, .. }
        | Op::ArrayGet { arr: a, idx: b, .. } => {
            r(a);
            r(b);
        }
        Op::ArraySet { arr, idx, val, .. } => {
            r(arr);
            r(idx);
            r(val);
        }
        Op::ArrayFill {
            arr, dst, val, len, ..
        } => {
            r(arr);
            r(dst);
            r(val);
            r(len);
        }
        Op::ArrayInitData {
            arr, dst, src, len, ..
        }
        | Op::ArrayInitElem {
            arr, dst, src, len, ..
        } => {
            r(arr);
            r(dst);
            r(src);
            r(len);
        }
        Op::ArrayCopy {
            dst,
            dst_off,
            src,
            src_off,
            len,
            ..
        } => {
            r(dst);
            r(dst_off);
            r(src);
            r(src_off);
            r(len);
        }
        Op::AtomicFence => {}
        Op::AtomicLoad { addr, .. } => r(addr),
        Op::AtomicStore { addr, val, .. } | Op::AtomicRmw { addr, val, .. } => {
            r(addr);
            r(val);
        }
        Op::AtomicCmpxchg {
            addr,
            expected,
            replacement,
            ..
        } => {
            r(addr);
            r(expected);
            r(replacement);
        }
        Op::AtomicWait {
            addr,
            expected,
            timeout,
            ..
        } => {
            r(addr);
            r(expected);
            r(timeout);
        }
        Op::AtomicNotify { addr, count, .. } => {
            r(addr);
            r(count);
        }
        Op::F64x4BinMem { dst, lhs, rhs, .. } => {
            r(dst);
            r(lhs);
            r(rhs);
        }
        Op::Avx2ByteMask32 {
            combine,
            addr_a,
            vec_a,
            addr_b,
            vec_b,
            ..
        } => {
            r(addr_a);
            r(vec_a);
            if *combine != ByteMaskCombine::None {
                r(addr_b);
                r(vec_b);
            }
        }
        Op::F64AxpyLoop {
            dst,
            src,
            count,
            scale,
            ..
        } => {
            r(dst);
            r(src);
            r(count);
            r(scale);
        }
        Op::VecElemLoop {
            dst,
            src_a,
            src_b,
            count,
            ..
        } => {
            r(dst);
            r(src_a);
            r(src_b);
            r(count);
        }
        Op::VecReduceLoop {
            src_a,
            src_b,
            count,
            ..
        } => {
            r(src_a);
            r(src_b);
            r(count);
        }
        Op::V128Ternary { a, b, c, .. } => {
            r(a);
            r(b);
            r(c);
        }
        Op::Select { cond, a, b } => {
            r(cond);
            r(a);
            r(b);
        }
        Op::CmpSelect { kind, a, b, tv, fv } => {
            r(a);
            if !matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                r(b);
            } else {
                *b = *a;
            }
            r(tv);
            r(fv);
        }
        Op::MemCopy { dst, src, len }
        | Op::MemCopyIdx { dst, src, len, .. }
        | Op::MemInit { dst, src, len, .. }
        | Op::TableInit { dst, src, len, .. }
        | Op::TableCopy { dst, src, len, .. } => {
            r(dst);
            r(src);
            r(len);
        }
        Op::MemFill { dst, val, len }
        | Op::MemFillIdx { dst, val, len, .. }
        | Op::TableFill { dst, val, len, .. } => {
            r(dst);
            r(val);
            r(len);
        }
        Op::StructNewDesc {
            desc, fields: args, ..
        } => {
            for v in &mut pool[args.start as usize..args.start as usize + args.len as usize] {
                r(v);
            }
            r(desc);
        }
        Op::Call { args, .. }
        | Op::ExnAlloc { args, .. }
        | Op::SlpWideChain { args, .. }
        | Op::SimdOuterLoop { args, .. }
        | Op::StructNew { fields: args, .. }
        | Op::ArrayNewFixed { elems: args, .. } => {
            for v in &mut pool[args.start as usize..args.start as usize + args.len as usize] {
                r(v);
            }
        }
        Op::CallIndirect { idx, args, .. } => {
            for v in &mut pool[args.start as usize..args.start as usize + args.len as usize] {
                r(v);
            }
            r(idx);
        }
        Op::ContNew { func_ref, .. } => r(func_ref),
        Op::ContReadResult { .. } => {}
        Op::ContBind { cont, args, .. }
        | Op::ContSwitch { cont, args, .. }
        | Op::ContResume { cont, args, .. } => {
            r(cont);
            for v in &mut pool[args.start as usize..args.start as usize + args.len as usize] {
                r(v);
            }
        }
        Op::ContSuspend { args, .. } => {
            for v in &mut pool[args.start as usize..args.start as usize + args.len as usize] {
                r(v);
            }
        }
    }
}

pub(super) fn remap_op_uses_map(op: &mut Op, val_map: &HashMap<Val, Val>) {
    let r = |v: &mut Val| {
        if let Some(&nv) = val_map.get(v) {
            *v = nv;
        }
    };
    match op {
        Op::ConstI32(_)
        | Op::ConstI64(_)
        | Op::ConstF32(_)
        | Op::ConstF64(_)
        | Op::ConstV128(_)
        | Op::GlobalGet(_)
        | Op::MemSize
        | Op::MemSizeIdx(_)
        | Op::MemByteLen(_)
        | Op::DataDrop(_)
        | Op::ElemDrop(_)
        | Op::TableSize(_)
        | Op::ExnGetActive
        | Op::ExnClearActive
        | Op::TagId(_)
        | Op::FuncRef(_)
        | Op::PgoFuncEnter(_)
        | Op::GcNull
        | Op::ExternNull
        | Op::GcConstI31(_)
        | Op::ExternConstI31(_)
        | Op::StructNewDefault(_)
        | Op::Trap(_) => {}
        Op::Copy(a)
        | Op::PgoRecordCi { idx: a, .. }
        | Op::CiCheckTarget { idx: a, .. }
        | Op::I32Eqz(a)
        | Op::I64Eqz(a)
        | Op::I32Clz(a)
        | Op::I32Ctz(a)
        | Op::I32Popcnt(a)
        | Op::I64Clz(a)
        | Op::I64Ctz(a)
        | Op::I64Popcnt(a)
        | Op::I32WrapI64(a)
        | Op::I64ExtendI32S(a)
        | Op::I64ExtendI32U(a)
        | Op::I32Extend8S(a)
        | Op::I32Extend16S(a)
        | Op::I64Extend8S(a)
        | Op::I64Extend16S(a)
        | Op::I64Extend32S(a)
        | Op::I32BinImm(_, a, _)
        | Op::I64BinImm(_, a, _)
        | Op::I32CmpImm(_, a, _)
        | Op::I64CmpImm(_, a, _)
        | Op::F32Un(_, a)
        | Op::F64Un(_, a)
        | Op::F32DemoteF64(a)
        | Op::F64PromoteF32(a)
        | Op::F32ConvertI32S(a)
        | Op::F32ConvertI32U(a)
        | Op::F32ConvertI64S(a)
        | Op::F32ConvertI64U(a)
        | Op::F64ConvertI32S(a)
        | Op::F64ConvertI32U(a)
        | Op::F64ConvertI64S(a)
        | Op::F64ConvertI64U(a)
        | Op::I32ReinterpretF32(a)
        | Op::I64ReinterpretF64(a)
        | Op::F32ReinterpretI32(a)
        | Op::F64ReinterpretI64(a)
        | Op::Trunc(_, a)
        | Op::GlobalSet(_, a)
        | Op::TableGet { idx: a, .. }
        | Op::BoundsCheck { addr: a, .. }
        | Op::Load { addr: a, .. }
        | Op::LoadScaled { addr: a, .. }
        | Op::LoadMem { addr: a, .. }
        | Op::MemGrow(a)
        | Op::MemGrowIdx { delta: a, .. }
        | Op::V128Splat { val: a, .. }
        | Op::V128ExtractLane { v: a, .. }
        | Op::V128Un { a, .. }
        | Op::V128ToI32 { a, .. }
        | Op::ExnSetActive(a)
        | Op::ExnGetTag(a)
        | Op::ExnGetPayload { handle: a, .. }
        | Op::RefI31(a)
        | Op::I31GetS(a)
        | Op::I31GetU(a)
        | Op::AnyConvertExtern(a)
        | Op::ExternConvertAny(a)
        | Op::StructNewDefaultDesc { desc: a, .. }
        | Op::RefGetDesc { obj: a, .. }
        | Op::StructGet { obj: a, .. }
        | Op::ArrayNewDefault { len: a, .. }
        | Op::ArrayLen(a)
        | Op::RefTest { val: a, .. }
        | Op::RefCast { val: a, .. } => r(a),
        Op::I32Bin(_, a, b)
        | Op::I64Bin(_, a, b)
        | Op::AddScaled {
            base: a, idx: b, ..
        }
        | Op::I32Cmp(_, a, b)
        | Op::I64Cmp(_, a, b)
        | Op::F32Cmp(_, a, b)
        | Op::F64Cmp(_, a, b)
        | Op::F32Bin(_, a, b)
        | Op::F64Bin(_, a, b)
        | Op::TableSet { idx: a, val: b, .. }
        | Op::TableGrow {
            init: a, delta: b, ..
        }
        | Op::Store {
            addr: a, val: b, ..
        }
        | Op::StoreScaled {
            addr: a, val: b, ..
        }
        | Op::StoreMem {
            addr: a, val: b, ..
        }
        | Op::V128LoadLane {
            addr: a, vec: b, ..
        }
        | Op::V128LoadLaneMem {
            addr: a, vec: b, ..
        }
        | Op::V128StoreLane {
            addr: a, vec: b, ..
        }
        | Op::V128StoreLaneMem {
            addr: a, vec: b, ..
        }
        | Op::V128ReplaceLane { v: a, x: b, .. }
        | Op::V128Shuffle { a, b, .. }
        | Op::V128Bin { a, b, .. }
        | Op::V128Shift { v: a, shift: b, .. }
        | Op::MemCopyConst { dst: a, src: b, .. }
        | Op::MemFillConst { dst: a, val: b, .. }
        | Op::MemByteSum {
            base: a, count: b, ..
        }
        | Op::MemByteBlur3Div {
            base: a, count: b, ..
        }
        | Op::RefEq(a, b)
        | Op::RefTestDescEq {
            val: a, desc: b, ..
        }
        | Op::RefCastDescEq {
            val: a, desc: b, ..
        }
        | Op::StructSet { obj: a, val: b, .. }
        | Op::ArrayNew {
            init: a, len: b, ..
        }
        | Op::ArrayNewData { src: a, len: b, .. }
        | Op::ArrayNewElem { src: a, len: b, .. }
        | Op::ArrayGet { arr: a, idx: b, .. } => {
            r(a);
            r(b);
        }
        Op::ArraySet { arr, idx, val, .. } => {
            r(arr);
            r(idx);
            r(val);
        }
        Op::ArrayFill {
            arr, dst, val, len, ..
        } => {
            r(arr);
            r(dst);
            r(val);
            r(len);
        }
        Op::ArrayInitData {
            arr, dst, src, len, ..
        }
        | Op::ArrayInitElem {
            arr, dst, src, len, ..
        } => {
            r(arr);
            r(dst);
            r(src);
            r(len);
        }
        Op::ArrayCopy {
            dst,
            dst_off,
            src,
            src_off,
            len,
            ..
        } => {
            r(dst);
            r(dst_off);
            r(src);
            r(src_off);
            r(len);
        }
        Op::AtomicFence => {}
        Op::AtomicLoad { addr, .. } => r(addr),
        Op::AtomicStore { addr, val, .. } | Op::AtomicRmw { addr, val, .. } => {
            r(addr);
            r(val);
        }
        Op::AtomicCmpxchg {
            addr,
            expected,
            replacement,
            ..
        } => {
            r(addr);
            r(expected);
            r(replacement);
        }
        Op::AtomicWait {
            addr,
            expected,
            timeout,
            ..
        } => {
            r(addr);
            r(expected);
            r(timeout);
        }
        Op::AtomicNotify { addr, count, .. } => {
            r(addr);
            r(count);
        }
        Op::F64x4BinMem { dst, lhs, rhs, .. } => {
            r(dst);
            r(lhs);
            r(rhs);
        }
        Op::Avx2ByteMask32 {
            combine,
            addr_a,
            vec_a,
            addr_b,
            vec_b,
            ..
        } => {
            r(addr_a);
            r(vec_a);
            if *combine != ByteMaskCombine::None {
                r(addr_b);
                r(vec_b);
            }
        }
        Op::F64AxpyLoop {
            dst,
            src,
            count,
            scale,
            ..
        } => {
            r(dst);
            r(src);
            r(count);
            r(scale);
        }
        Op::VecElemLoop {
            dst,
            src_a,
            src_b,
            count,
            ..
        } => {
            r(dst);
            r(src_a);
            r(src_b);
            r(count);
        }
        Op::VecReduceLoop {
            src_a,
            src_b,
            count,
            ..
        } => {
            r(src_a);
            r(src_b);
            r(count);
        }
        Op::V128Ternary { a, b, c, .. } => {
            r(a);
            r(b);
            r(c);
        }
        Op::Select { cond, a, b } => {
            r(cond);
            r(a);
            r(b);
        }
        Op::CmpSelect { kind, a, b, tv, fv } => {
            r(a);
            if !matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                r(b);
            } else {
                *b = *a;
            }
            r(tv);
            r(fv);
        }
        Op::MemCopy { dst, src, len }
        | Op::MemCopyIdx { dst, src, len, .. }
        | Op::MemInit { dst, src, len, .. }
        | Op::TableInit { dst, src, len, .. }
        | Op::TableCopy { dst, src, len, .. } => {
            r(dst);
            r(src);
            r(len);
        }
        Op::MemFill { dst, val, len }
        | Op::MemFillIdx { dst, val, len, .. }
        | Op::TableFill { dst, val, len, .. } => {
            r(dst);
            r(val);
            r(len);
        }
        Op::StructNewDesc { desc, .. } => {
            r(desc);
            // `fields: ValRange` remapped by callers (e.g. `split_live_ranges_for_regalloc`).
        }
        Op::SlpWideChain { .. }
        | Op::SimdOuterLoop { .. }
        | Op::StructNew { .. }
        | Op::ArrayNewFixed { .. } => {
            // `args: ValRange` remapped by callers (e.g. `split_live_ranges_for_regalloc`).
        }
        Op::Call { .. } | Op::CallIndirect { .. } | Op::ExnAlloc { .. } => {
            debug_assert!(
                false,
                "version_checked_counted_loops excludes Call/CallIndirect/Exn"
            );
        }
        Op::ContNew { func_ref, .. } => r(func_ref),
        Op::ContReadResult { .. } | Op::ContSuspend { .. } => {}
        Op::ContBind { cont, .. } | Op::ContSwitch { cont, .. } | Op::ContResume { cont, .. } => {
            r(cont);
        }
    }
}

pub(super) fn rewrite_term_uses(
    term: &mut Term,
    pool: &mut [Val],
    tables: &[BrTableData],
    subst: &[Val],
) {
    rewrite_term_uses_with(term, pool, tables, |v| {
        *v = resolve_subst(subst, *v);
    });
}

pub(super) fn rewrite_term_uses_with<F: Fn(&mut Val)>(
    term: &mut Term,
    pool: &mut [Val],
    tables: &[BrTableData],
    r: F,
) {
    let rw_range = |pool: &mut [Val], range: ValRange| {
        for v in &mut pool[range.start as usize..range.start as usize + range.len as usize] {
            r(v);
        }
    };
    match *term {
        Term::Jump { args, .. } => rw_range(pool, args),
        Term::BranchIf {
            ref mut cond,
            then_args,
            else_args,
            ..
        } => {
            r(cond);
            rw_range(pool, then_args);
            rw_range(pool, else_args);
        }
        Term::CmpBranch {
            kind,
            ref mut a,
            ref mut b,
            then_args,
            else_args,
            ..
        } => {
            r(a);
            if !matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                r(b);
            } else {
                *b = *a;
            }
            rw_range(pool, then_args);
            rw_range(pool, else_args);
        }
        Term::BrTable {
            ref mut idx,
            table_idx,
        } => {
            r(idx);
            for &(_, a) in &tables[table_idx as usize].unique_edges {
                rw_range(pool, a);
            }
        }
        Term::Return { vals } => rw_range(pool, vals),
        Term::ReturnCall { args, .. } => rw_range(pool, args),
        Term::ReturnCallIndirect {
            ref mut idx, args, ..
        } => {
            r(idx);
            rw_range(pool, args);
        }
        Term::CallCatch {
            args, catch_args, ..
        } => {
            rw_range(pool, args);
            rw_range(pool, catch_args);
        }
        Term::CallIndirectCatch {
            ref mut idx,
            args,
            catch_args,
            ..
        } => {
            r(idx);
            rw_range(pool, args);
            rw_range(pool, catch_args);
        }
        Term::ThrowActive | Term::Unreachable => {}
    }
}

fn apply_subst_to_func(ir: &mut IrFunc, subst: &[Val]) {
    let mut pool = std::mem::take(&mut ir.val_pool);
    for bb in &mut ir.blocks {
        for inst in &mut bb.insts {
            rewrite_op_uses(&mut inst.op, &mut pool, subst);
        }
        rewrite_term_uses(&mut bb.term, &mut pool, &ir.br_tables, subst);
    }
    ir.val_pool = pool;
}

/// Removes unreachable blocks, merges trivial single-predecessor `Jump` chains (`A -> B` with
/// `preds[B] == 1` and `B != 0`), compacts block IDs and `br_tables`, recomputes exact `bb.preds`
/// and `is_loop_header`, and returns the exact `CfgDom` for the compacted CFG.
pub fn rebuild_cfg_and_prune(ir: &mut IrFunc, budget: Option<&CompileBudget>) -> Res<CfgDom> {
    let mut dom = CfgDom::default();
    let mut sc = CfgScratch::default();
    rebuild_cfg_and_prune_into(ir, &mut dom, budget, &mut sc)?;
    Ok(dom)
}

/// Same as `rebuild_cfg_and_prune`, reusing `dom` and `sc` and computing lightweight RPO before
/// dead-block compaction so full dominators are computed only ONCE.
pub fn rebuild_cfg_and_prune_into(
    ir: &mut IrFunc,
    dom: &mut CfgDom,
    budget: Option<&CompileBudget>,
    sc: &mut CfgScratch,
) -> Res<()> {
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    let n = ir.blocks.len();
    if n == 1 {
        let mut self_edges = 0u32;
        ir.blocks[0].term.for_each_succ(&ir.br_tables, |s| {
            if s.0 == 0 {
                self_edges = self_edges.saturating_add(1);
            }
        });
        ir.blocks[0].preds = self_edges;
        ir.blocks[0].is_loop_header = self_edges > 0;
        dom.compute_into(ir, budget, sc)?;
        return Ok(());
    }
    let mut compacted = false;
    if n > 1 {
        // Step 1: Count exact incoming edge occurrences and merge linear `A -> Jump(B)` chains.
        // A merge removes only the incoming edge to B. B's outgoing edges are moved to A,
        // so all surviving destinations retain their counts.
        sc.edge_in.clear();
        sc.edge_in.resize(n, 0);
        sc.reachable.clear();
        sc.reachable.resize(n, false);
        sc.stack.clear();
        sc.stack.push(0);
        sc.reachable[0] = true;
        let mut walk_steps = 0usize;
        while let Some(b) = sc.stack.pop() {
            walk_steps += 1;
            if let Some(bg) = budget
                && (walk_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let bb = &ir.blocks[b as usize];
            match bb.term {
                Term::Jump { target, .. } => {
                    sc.edge_in[target.0 as usize] = sc.edge_in[target.0 as usize].saturating_add(1);
                    if !sc.reachable[target.0 as usize] {
                        sc.reachable[target.0 as usize] = true;
                        sc.stack.push(target.0);
                    }
                }
                Term::BranchIf {
                    then_bb, else_bb, ..
                }
                | Term::CmpBranch {
                    then_bb, else_bb, ..
                } => {
                    for t in [then_bb, else_bb] {
                        sc.edge_in[t.0 as usize] = sc.edge_in[t.0 as usize].saturating_add(1);
                        if !sc.reachable[t.0 as usize] {
                            sc.reachable[t.0 as usize] = true;
                            sc.stack.push(t.0);
                        }
                    }
                }
                Term::BrTable { table_idx, .. } => {
                    let td = &ir.br_tables[table_idx as usize];
                    for &(t, _) in &td.unique_edges {
                        sc.edge_in[t.0 as usize] = sc.edge_in[t.0 as usize].saturating_add(1);
                        if !sc.reachable[t.0 as usize] {
                            sc.reachable[t.0 as usize] = true;
                            sc.stack.push(t.0);
                        }
                    }
                }
                Term::CallCatch {
                    ok_bb, catch_bb, ..
                }
                | Term::CallIndirectCatch {
                    ok_bb, catch_bb, ..
                } => {
                    for t in [ok_bb, catch_bb] {
                        sc.edge_in[t.0 as usize] = sc.edge_in[t.0 as usize].saturating_add(1);
                        if !sc.reachable[t.0 as usize] {
                            sc.reachable[t.0 as usize] = true;
                            sc.stack.push(t.0);
                        }
                    }
                }
                Term::Return { .. }
                | Term::ReturnCall { .. }
                | Term::ReturnCallIndirect { .. }
                | Term::ThrowActive
                | Term::Unreachable => {}
            }
        }

        sc.subst.clear();
        let mut any_subst = false;
        let mut any_merged = false;
        sc.merged_away.clear();
        sc.merged_away.resize(n, false);
        for bi in 0..n {
            if let Some(bg) = budget
                && (bi & 4095) == 4095
            {
                bg.check_deadline()?;
            }
            if !sc.reachable[bi] || sc.merged_away[bi] {
                continue;
            }
            while let Term::Jump { target, args } = ir.blocks[bi].term {
                let ti = target.0 as usize;
                if ti == 0 || ti == bi || sc.merged_away[ti] || sc.edge_in[ti] != 1 {
                    break;
                }
                let t_params = std::mem::take(&mut ir.blocks[ti].params);
                let t_insts = std::mem::take(&mut ir.blocks[ti].insts);
                let t_term = std::mem::replace(&mut ir.blocks[ti].term, Term::Unreachable);
                if !t_params.is_empty() {
                    if sc.subst.is_empty() {
                        sc.subst.extend((0..ir.val_tys.len() as u32).map(Val));
                    }
                    for (&p, &a) in t_params.iter().zip(ir.pool_slice(args)) {
                        let resolved = resolve_subst(&sc.subst, a);
                        sc.subst[p.0 as usize] = resolved;
                        any_subst = true;
                    }
                }
                ir.blocks[bi].insts.extend(t_insts);
                ir.blocks[bi].term = t_term;
                sc.merged_away[ti] = true;
                sc.edge_in[ti] = 0;
                any_merged = true;
            }
        }
        if any_subst {
            flatten_subst(&mut sc.subst);
            apply_subst_to_func(ir, &sc.subst);
        }

        // Step 2: Check if any block is unreachable or merged away; if so, compute lightweight RPO
        // ONCE and compact dead blocks BEFORE computing full dominators (avoiding double CHK!).
        let need_compact = any_merged || sc.reachable.iter().any(|&r| !r);
        if need_compact {
            // Lightweight deduplicated successor + DFS RPO matching `CfgDom` order identically.
            dom.succ_offs.clear();
            dom.succ_data.clear();
            sc.succ_seen.clear();
            sc.succ_seen.resize(n, u32::MAX);
            dom.succ_offs.push(0);
            for (bi, bb) in ir.blocks.iter().enumerate() {
                let stamp = bi as u32;
                bb.term.for_each_succ(&ir.br_tables, |s| {
                    let sid = s.0 as usize;
                    if sid < n && sc.succ_seen[sid] != stamp {
                        sc.succ_seen[sid] = stamp;
                        dom.succ_data.push(s.0);
                    }
                });
                dom.succ_offs.push(dom.succ_data.len() as u32);
            }
            sc.visited.clear();
            sc.visited.resize(n, false);
            sc.visited[0] = true;
            sc.dfs.clear();
            sc.dfs.push((0, 0));
            sc.rpo_tmp.clear();
            while let Some((b, si)) = sc.dfs.last_mut() {
                let cur = *b as usize;
                let s_start = dom.succ_offs[cur] as usize;
                let s_end = dom.succ_offs[cur + 1] as usize;
                if *si < s_end - s_start {
                    let nxt = dom.succ_data[s_start + *si];
                    *si += 1;
                    if !sc.visited[nxt as usize] {
                        sc.visited[nxt as usize] = true;
                        sc.dfs.push((nxt, 0));
                    }
                } else {
                    sc.rpo_tmp.push(*b);
                    sc.dfs.pop();
                }
            }
            sc.rpo_tmp.reverse();
            if sc.rpo_tmp.len() < n {
                sc.remap.clear();
                sc.remap.resize(n, u32::MAX);
                let mut new_blocks = Vec::with_capacity(sc.rpo_tmp.len());
                let old_blocks = std::mem::take(&mut ir.blocks);
                let mut old_opt: Vec<Option<Block>> = old_blocks.into_iter().map(Some).collect();
                for (new_id, &old_id) in sc.rpo_tmp.iter().enumerate() {
                    sc.remap[old_id as usize] = new_id as u32;
                    let mut block = old_opt[old_id as usize].take().unwrap();
                    block.preds = sc.edge_in[old_id as usize];
                    new_blocks.push(block);
                }
                let remap_ref = &sc.remap;
                let map_b = |b: BlockId| BlockId(remap_ref[b.0 as usize]);
                if !ir.br_tables.is_empty() {
                    let old_br_tables = std::mem::take(&mut ir.br_tables);
                    let mut old_bt_opt: Vec<Option<BrTableData>> =
                        old_br_tables.into_iter().map(Some).collect();
                    let mut new_br_tables: Vec<BrTableData> = Vec::new();
                    sc.bt_remap.clear();
                    sc.bt_remap.resize(old_bt_opt.len(), u32::MAX);
                    for bb in &mut new_blocks {
                        match &mut bb.term {
                            Term::Jump { target, .. } => *target = map_b(*target),
                            Term::BranchIf {
                                then_bb, else_bb, ..
                            }
                            | Term::CmpBranch {
                                then_bb, else_bb, ..
                            } => {
                                *then_bb = map_b(*then_bb);
                                *else_bb = map_b(*else_bb);
                            }
                            Term::BrTable { table_idx, .. } => {
                                let old_ti = *table_idx as usize;
                                let new_ti = if sc.bt_remap[old_ti] != u32::MAX {
                                    sc.bt_remap[old_ti]
                                } else {
                                    let mut td = old_bt_opt[old_ti]
                                        .take()
                                        .expect("br_table entry referenced once");
                                    td.default.0 = map_b(td.default.0);
                                    for (t, _) in &mut td.targets {
                                        *t = map_b(*t);
                                    }
                                    for (t, _) in &mut td.unique_edges {
                                        *t = map_b(*t);
                                    }
                                    let idx = new_br_tables.len() as u32;
                                    new_br_tables.push(td);
                                    sc.bt_remap[old_ti] = idx;
                                    idx
                                };
                                *table_idx = new_ti;
                            }
                            Term::CallCatch {
                                ok_bb, catch_bb, ..
                            }
                            | Term::CallIndirectCatch {
                                ok_bb, catch_bb, ..
                            } => {
                                *ok_bb = map_b(*ok_bb);
                                *catch_bb = map_b(*catch_bb);
                            }
                            Term::Return { .. }
                            | Term::ReturnCall { .. }
                            | Term::ReturnCallIndirect { .. }
                            | Term::ThrowActive
                            | Term::Unreachable => {}
                        }
                    }
                    ir.br_tables = new_br_tables;
                } else {
                    for bb in &mut new_blocks {
                        match &mut bb.term {
                            Term::Jump { target, .. } => *target = map_b(*target),
                            Term::BranchIf {
                                then_bb, else_bb, ..
                            }
                            | Term::CmpBranch {
                                then_bb, else_bb, ..
                            } => {
                                *then_bb = map_b(*then_bb);
                                *else_bb = map_b(*else_bb);
                            }
                            Term::CallCatch {
                                ok_bb, catch_bb, ..
                            }
                            | Term::CallIndirectCatch {
                                ok_bb, catch_bb, ..
                            } => {
                                *ok_bb = map_b(*ok_bb);
                                *catch_bb = map_b(*catch_bb);
                            }
                            Term::BrTable { .. }
                            | Term::Return { .. }
                            | Term::ReturnCall { .. }
                            | Term::ReturnCallIndirect { .. }
                            | Term::ThrowActive
                            | Term::Unreachable => {}
                        }
                    }
                }
                ir.blocks = new_blocks;
                compacted = true;
            }
        }
        if !compacted {
            for (bb, &count) in ir.blocks.iter_mut().zip(&sc.edge_in) {
                bb.preds = count;
            }
        }
    }

    // Step 3: Compute exact dominators on the compacted CFG and identify loop headers.
    // When Step 2 compacted reachable blocks into RPO order, reuse its remapped `succ_offs`/
    // `succ_data` and identity RPO `[0..nb)` directly instead of repeating edge extraction + DFS!
    let nb = ir.blocks.len();
    if compacted && nb > 1 {
        dom.natural_loops.take();
        sc.succ_offs_tmp.clear();
        sc.succ_offs_tmp.reserve(nb + 1);
        sc.succ_data_tmp.clear();
        sc.succ_data_tmp.reserve(dom.succ_data.len());
        sc.succ_offs_tmp.push(0);
        for &old_id in &sc.rpo_tmp {
            let s_start = dom.succ_offs[old_id as usize] as usize;
            let s_end = dom.succ_offs[old_id as usize + 1] as usize;
            for &old_s in &dom.succ_data[s_start..s_end] {
                sc.succ_data_tmp.push(sc.remap[old_s as usize]);
            }
            sc.succ_offs_tmp.push(sc.succ_data_tmp.len() as u32);
        }
        std::mem::swap(&mut dom.succ_offs, &mut sc.succ_offs_tmp);
        std::mem::swap(&mut dom.succ_data, &mut sc.succ_data_tmp);
        dom.rpo.clear();
        dom.rpo.extend(0..nb as u32);
        dom.rpo_pos.clear();
        dom.rpo_pos.extend(0..nb as u32);
        dom.pred_offs.clear();
        dom.pred_data.clear();
        dom.idom.clear();
        dom.dom_child_offs.clear();
        dom.dom_child_data.clear();
        dom.compute_dom_from_succs_and_rpo(nb, budget, sc)?;
    } else {
        dom.compute_into(ir, budget, sc)?;
    }
    sc.loop_hdrs.clear();
    sc.loop_hdrs.resize(nb, false);
    for &b in &dom.rpo {
        for &s in dom.succs(b) {
            if !sc.loop_hdrs[s as usize] && dom.dominates(s, b) {
                sc.loop_hdrs[s as usize] = true;
            }
        }
    }
    for (bb, &is_loop_header) in ir.blocks.iter_mut().zip(&sc.loop_hdrs) {
        bb.is_loop_header = is_loop_header;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum PruneDefSite {
    None,
    Inst(u32, u32),
    BlockParam(u32, u32),
}

/// Reusable worker-local scratch buffers for `prune_block_params_with_scratch` (flat CSR edges, zero per-block `Vec`s).
#[derive(Default)]
pub struct PruneScratch {
    def_block: Vec<u32>,
    in_edge_counts: Vec<u32>,
    in_edge_offs: Vec<u32>,
    in_edge_data: Vec<ValRange>,
    subst: Vec<Val>,
    def_site: Vec<PruneDefSite>,
    live_val: Vec<bool>,
    inst_base: Vec<usize>,
    live_inst: Vec<bool>,
    worklist: Vec<Val>,
    keep_param_offs: Vec<u32>,
    keep_param_data: Vec<bool>,
}

/// Eliminates redundant block parameters (`phi(x, x) -> x`, `phi(init, self) -> init`) and runs
/// exact global mark-sweep dead-code + dead-block-parameter elimination (breaking dead loop-carried
/// phi cycles in O(V + E) so unmodified or loop-local Wasm locals never generate edge-copy storms
/// or starve registers).
#[allow(dead_code)]
pub fn prune_block_params(
    ir: &mut IrFunc,
    dom: &CfgDom,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    let mut sc = PruneScratch::default();
    prune_block_params_with_scratch(ir, dom, budget, &mut sc)
}

/// Same as `prune_block_params`, reusing worker-local flat CSR `PruneScratch` buffers.
pub fn prune_block_params_with_scratch(
    ir: &mut IrFunc,
    dom: &CfgDom,
    budget: Option<&CompileBudget>,
    sc: &mut PruneScratch,
) -> Res<bool> {
    Ok(prune_block_params_impl(ir, dom, budget, sc)?.changed_ir)
}

fn prune_block_params_impl(
    ir: &mut IrFunc,
    dom: &CfgDom,
    budget: Option<&CompileBudget>,
    sc: &mut PruneScratch,
) -> Res<PassResult> {
    if ir.blocks.len() <= 1 {
        return Ok(PassResult::default());
    }
    let mut changed_any = false;
    let mut changed_cfg = false;

    for _round in 0..3 {
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        let n_blocks = ir.blocks.len();
        let n_vals = ir.val_tys.len();
        let has_non_entry_params = ir.blocks.iter().skip(1).any(|b| !b.params.is_empty());

        // Build flat CSR incoming edge arg ranges (only needed when non-entry block params exist!).
        if has_non_entry_params {
            sc.in_edge_counts.clear();
            sc.in_edge_counts.resize(n_blocks, 0);
            let mut total_edges = 0usize;
            for bb in &ir.blocks {
                match bb.term {
                    Term::Jump { target, .. } => {
                        sc.in_edge_counts[target.0 as usize] += 1;
                        total_edges += 1;
                    }
                    Term::BranchIf {
                        then_bb, else_bb, ..
                    }
                    | Term::CmpBranch {
                        then_bb, else_bb, ..
                    } => {
                        sc.in_edge_counts[then_bb.0 as usize] += 1;
                        sc.in_edge_counts[else_bb.0 as usize] += 1;
                        total_edges += 2;
                    }
                    Term::BrTable { table_idx, .. } => {
                        let td = &ir.br_tables[table_idx as usize];
                        for &(t, _) in &td.unique_edges {
                            sc.in_edge_counts[t.0 as usize] += 1;
                            total_edges += 1;
                        }
                    }
                    Term::CallCatch { catch_bb, .. } | Term::CallIndirectCatch { catch_bb, .. } => {
                        sc.in_edge_counts[catch_bb.0 as usize] += 1;
                        total_edges += 1;
                    }
                    Term::Return { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::ThrowActive
                    | Term::Unreachable => {}
                }
            }
            sc.in_edge_offs.clear();
            sc.in_edge_offs.reserve(n_blocks + 1);
            let mut cur = 0u32;
            for bi in 0..n_blocks {
                sc.in_edge_offs.push(cur);
                cur += sc.in_edge_counts[bi];
                sc.in_edge_counts[bi] = sc.in_edge_offs[bi];
            }
            sc.in_edge_offs.push(cur);
            sc.in_edge_data.clear();
            sc.in_edge_data.resize(total_edges, ValRange::EMPTY);
            for bb in &ir.blocks {
                match bb.term {
                    Term::Jump { target, args } => {
                        let pos = sc.in_edge_counts[target.0 as usize] as usize;
                        sc.in_edge_counts[target.0 as usize] = (pos + 1) as u32;
                        sc.in_edge_data[pos] = args;
                    }
                    Term::BranchIf {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    }
                    | Term::CmpBranch {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    } => {
                        let pt = sc.in_edge_counts[then_bb.0 as usize] as usize;
                        sc.in_edge_counts[then_bb.0 as usize] = (pt + 1) as u32;
                        sc.in_edge_data[pt] = then_args;
                        let pe = sc.in_edge_counts[else_bb.0 as usize] as usize;
                        sc.in_edge_counts[else_bb.0 as usize] = (pe + 1) as u32;
                        sc.in_edge_data[pe] = else_args;
                    }
                    Term::BrTable { table_idx, .. } => {
                        let td = &ir.br_tables[table_idx as usize];
                        for &(t, a) in &td.unique_edges {
                            let pos = sc.in_edge_counts[t.0 as usize] as usize;
                            sc.in_edge_counts[t.0 as usize] = (pos + 1) as u32;
                            sc.in_edge_data[pos] = a;
                        }
                    }
                    Term::CallCatch {
                        catch_bb,
                        catch_args,
                        ..
                    }
                    | Term::CallIndirectCatch {
                        catch_bb,
                        catch_args,
                        ..
                    } => {
                        let pos = sc.in_edge_counts[catch_bb.0 as usize] as usize;
                        sc.in_edge_counts[catch_bb.0 as usize] = (pos + 1) as u32;
                        sc.in_edge_data[pos] = catch_args;
                    }
                    Term::Return { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::ThrowActive
                    | Term::Unreachable => {}
                }
            }
        }

        // Single combined function scan: build `def_block` (when needed), `def_site`, `inst_base`,
        // AND pre-seed mark-sweep `live_inst` / `live_val` / `worklist` so the common `!any_subst`
        // path performs ONE instruction scan instead of THREE!
        let total_insts: usize = ir.blocks.iter().map(|b| b.insts.len()).sum();
        if has_non_entry_params {
            sc.def_block.clear();
            sc.def_block.resize(n_vals, u32::MAX);
        }
        sc.def_site.clear();
        sc.def_site.resize(n_vals, PruneDefSite::None);
        sc.inst_base.clear();
        sc.inst_base.reserve(n_blocks);
        sc.live_val.clear();
        sc.live_val.resize(n_vals, false);
        sc.live_inst.clear();
        sc.live_inst.resize(total_insts, false);
        sc.worklist.clear();
        let mark = |v: Val, live_val: &mut [bool], worklist: &mut Vec<Val>| {
            let vi = v.0 as usize;
            if !live_val[vi] {
                live_val[vi] = true;
                worklist.push(v);
            }
        };
        for &p in &ir.blocks[0].params {
            sc.live_val[p.0 as usize] = true;
        }
        let mut cur_inst_base = 0usize;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            let b = bi as u32;
            sc.inst_base.push(cur_inst_base);
            if has_non_entry_params {
                for &p in &bb.params {
                    sc.def_block[p.0 as usize] = b;
                }
            }
            if bi > 0 {
                for (k, &p) in bb.params.iter().enumerate() {
                    sc.def_site[p.0 as usize] = PruneDefSite::BlockParam(b, k as u32);
                }
            }
            for (ii, inst) in bb.insts.iter().enumerate() {
                if let Some(r) = inst.res {
                    let ri = r.0 as usize;
                    if has_non_entry_params {
                        sc.def_block[ri] = b;
                    }
                    sc.def_site[ri] = PruneDefSite::Inst(b, ii as u32);
                }
                if has_non_entry_params {
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &rv in ir.pool_slice(rets) {
                                sc.def_block[rv.0 as usize] = b;
                            }
                        }
                        _ => {}
                    }
                }
                if inst.op.has_side_effect() {
                    sc.live_inst[cur_inst_base + ii] = true;
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        mark(v, &mut sc.live_val, &mut sc.worklist)
                    });
                }
            }
            cur_inst_base += bb.insts.len();
            match bb.term {
                Term::Jump { .. } | Term::ThrowActive | Term::Unreachable => {}
                Term::BranchIf { cond, .. } => mark(cond, &mut sc.live_val, &mut sc.worklist),
                Term::CmpBranch { kind, a, b, .. } => {
                    mark(a, &mut sc.live_val, &mut sc.worklist);
                    if !matches!(
                        kind,
                        CmpBranchKind::I32Imm(_, _) | CmpBranchKind::I64Imm(_, _)
                    ) {
                        mark(b, &mut sc.live_val, &mut sc.worklist);
                    }
                }
                Term::BrTable { idx, .. } => mark(idx, &mut sc.live_val, &mut sc.worklist),
                Term::Return { vals } => {
                    for &rv in ir.pool_slice(vals) {
                        mark(rv, &mut sc.live_val, &mut sc.worklist);
                    }
                }
                Term::ReturnCall { args, .. } => {
                    for &av in ir.pool_slice(args) {
                        mark(av, &mut sc.live_val, &mut sc.worklist);
                    }
                }
                Term::ReturnCallIndirect { idx, args, .. } => {
                    mark(idx, &mut sc.live_val, &mut sc.worklist);
                    for &av in ir.pool_slice(args) {
                        mark(av, &mut sc.live_val, &mut sc.worklist);
                    }
                }
                Term::CallCatch { args, ok_bb, .. } => {
                    for &av in ir.pool_slice(args) {
                        mark(av, &mut sc.live_val, &mut sc.worklist);
                    }
                    for &p in &ir.blocks[ok_bb.0 as usize].params {
                        sc.live_val[p.0 as usize] = true;
                    }
                }
                Term::CallIndirectCatch {
                    idx, args, ok_bb, ..
                } => {
                    mark(idx, &mut sc.live_val, &mut sc.worklist);
                    for &av in ir.pool_slice(args) {
                        mark(av, &mut sc.live_val, &mut sc.worklist);
                    }
                    for &p in &ir.blocks[ok_bb.0 as usize].params {
                        sc.live_val[p.0 as usize] = true;
                    }
                }
            }
        }

        // Part A: Redundant block-param elimination (`bi > 0` only; never touch entry ABI `bb0.params`).
        let mut any_subst = false;
        let mut retry = false;
        if has_non_entry_params {
            sc.subst.clear();
            let mut steps = 0usize;
            for _sweep in 0..4 {
                let mut sweep_changed = false;
                for bi in 1..n_blocks {
                    let params = &ir.blocks[bi].params;
                    let es = sc.in_edge_offs[bi] as usize;
                    let ee = sc.in_edge_offs[bi + 1] as usize;
                    if params.is_empty() || es == ee {
                        continue;
                    }
                    let edges = &sc.in_edge_data[es..ee];
                    for (k, &p) in params.iter().enumerate() {
                        steps += 1;
                        if let Some(bg) = budget
                            && (steps & 4095) == 0
                        {
                            bg.check_deadline()?;
                        }
                        if any_subst && sc.subst[p.0 as usize] != p {
                            continue;
                        }
                        let mut unique: Option<Val> = None;
                        let mut conflict = false;
                        for &r in edges {
                            let raw = ir.val_pool[r.start as usize + k];
                            let a = if any_subst {
                                resolve_subst(&sc.subst, raw)
                            } else {
                                raw
                            };
                            if a == p {
                                continue;
                            }
                            match unique {
                                None => unique = Some(a),
                                Some(u) if u == a => {}
                                Some(_) => {
                                    conflict = true;
                                    break;
                                }
                            }
                        }
                        if !conflict
                            && let Some(u) = unique
                            && u != p
                            && sc.def_block[u.0 as usize] != u32::MAX
                            && dom.dominates(sc.def_block[u.0 as usize], bi as u32)
                        {
                            if !any_subst {
                                sc.subst.extend((0..n_vals as u32).map(Val));
                                any_subst = true;
                            }
                            sc.subst[p.0 as usize] = u;
                            sweep_changed = true;
                        }
                    }
                }
                retry = sweep_changed;
                if !sweep_changed {
                    break;
                }
            }
            if any_subst {
                flatten_subst(&mut sc.subst);
                apply_subst_to_func(ir, &sc.subst);
                changed_any = true;
                // Re-seed mark-sweep from rewritten side-effecting ops & terminators.
                sc.live_val.fill(false);
                sc.live_inst.fill(false);
                sc.worklist.clear();
                for &p in &ir.blocks[0].params {
                    sc.live_val[p.0 as usize] = true;
                }
                for (bi, bb) in ir.blocks.iter().enumerate() {
                    let base = sc.inst_base[bi];
                    for (ii, inst) in bb.insts.iter().enumerate() {
                        if inst.op.has_side_effect() {
                            sc.live_inst[base + ii] = true;
                            inst.op.for_each_use(&ir.val_pool, |v| {
                                mark(v, &mut sc.live_val, &mut sc.worklist)
                            });
                        }
                    }
                    match bb.term {
                        Term::Jump { .. } | Term::ThrowActive | Term::Unreachable => {}
                        Term::BranchIf { cond, .. } => {
                            mark(cond, &mut sc.live_val, &mut sc.worklist)
                        }
                        Term::CmpBranch { kind, a, b, .. } => {
                            mark(a, &mut sc.live_val, &mut sc.worklist);
                            if !matches!(
                                kind,
                                CmpBranchKind::I32Imm(_, _) | CmpBranchKind::I64Imm(_, _)
                            ) {
                                mark(b, &mut sc.live_val, &mut sc.worklist);
                            }
                        }
                        Term::BrTable { idx, .. } => mark(idx, &mut sc.live_val, &mut sc.worklist),
                        Term::Return { vals } => {
                            for &rv in ir.pool_slice(vals) {
                                mark(rv, &mut sc.live_val, &mut sc.worklist);
                            }
                        }
                        Term::ReturnCall { args, .. } => {
                            for &av in ir.pool_slice(args) {
                                mark(av, &mut sc.live_val, &mut sc.worklist);
                            }
                        }
                        Term::ReturnCallIndirect { idx, args, .. } => {
                            mark(idx, &mut sc.live_val, &mut sc.worklist);
                            for &av in ir.pool_slice(args) {
                                mark(av, &mut sc.live_val, &mut sc.worklist);
                            }
                        }
                        Term::CallCatch { args, ok_bb, .. } => {
                            for &av in ir.pool_slice(args) {
                                mark(av, &mut sc.live_val, &mut sc.worklist);
                            }
                            for &p in &ir.blocks[ok_bb.0 as usize].params {
                                sc.live_val[p.0 as usize] = true;
                            }
                        }
                        Term::CallIndirectCatch {
                            idx, args, ok_bb, ..
                        } => {
                            mark(idx, &mut sc.live_val, &mut sc.worklist);
                            for &av in ir.pool_slice(args) {
                                mark(av, &mut sc.live_val, &mut sc.worklist);
                            }
                            for &p in &ir.blocks[ok_bb.0 as usize].params {
                                sc.live_val[p.0 as usize] = true;
                            }
                        }
                    }
                }
            }
        }

        // Part B: Exact O(V + E) global mark-sweep liveness over instructions + block params
        // (breaks arbitrary dead loop-carried phi cycles!).

        let mut wl_steps = 0usize;
        while let Some(v) = sc.worklist.pop() {
            wl_steps += 1;
            if let Some(bg) = budget
                && (wl_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            match sc.def_site[v.0 as usize] {
                PruneDefSite::None => {}
                PruneDefSite::Inst(bi, ii) => {
                    let (bu, iu) = (bi as usize, ii as usize);
                    let flat = sc.inst_base[bu] + iu;
                    if !sc.live_inst[flat] {
                        sc.live_inst[flat] = true;
                        ir.blocks[bu].insts[iu].op.for_each_use(&ir.val_pool, |u| {
                            mark(u, &mut sc.live_val, &mut sc.worklist)
                        });
                    }
                }
                PruneDefSite::BlockParam(bi, k) => {
                    let bu = bi as usize;
                    let ku = k as usize;
                    let es = sc.in_edge_offs[bu] as usize;
                    let ee = sc.in_edge_offs[bu + 1] as usize;
                    for &r in &sc.in_edge_data[es..ee] {
                        let arg_v = ir.val_pool[r.start as usize + ku];
                        mark(arg_v, &mut sc.live_val, &mut sc.worklist);
                    }
                }
            }
        }

        let mut drop_any_inst = false;
        let mut drop_any_param = false;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            let base = sc.inst_base[bi];
            if !drop_any_inst
                && sc.live_inst[base..base + bb.insts.len()]
                    .iter()
                    .any(|&k| !k)
            {
                drop_any_inst = true;
            }
            if !drop_any_param && bi > 0 && bb.params.iter().any(|p| !sc.live_val[p.0 as usize]) {
                drop_any_param = true;
            }
        }

        if drop_any_inst {
            for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                let base = sc.inst_base[bi];
                let slice = &sc.live_inst[base..base + bb.insts.len()];
                if slice.iter().any(|&k| !k) {
                    let mut idx = 0usize;
                    bb.insts.retain(|_| {
                        let keep = slice[idx];
                        idx += 1;
                        keep
                    });
                }
            }
            changed_any = true;
        }

        if drop_any_param {
            sc.keep_param_offs.clear();
            sc.keep_param_data.clear();
            sc.keep_param_offs.reserve(n_blocks + 1);
            for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                let start = sc.keep_param_data.len() as u32;
                sc.keep_param_offs.push(start);
                if bi == 0 {
                    sc.keep_param_data
                        .resize(start as usize + bb.params.len(), true);
                } else {
                    for &p in &bb.params {
                        sc.keep_param_data.push(sc.live_val[p.0 as usize]);
                    }
                    let kp = &sc.keep_param_data[start as usize..];
                    let mut idx = 0usize;
                    bb.params.retain(|_| {
                        let k = kp[idx];
                        idx += 1;
                        k
                    });
                }
            }
            sc.keep_param_offs.push(sc.keep_param_data.len() as u32);

            // Compact `val_pool`, filtering edge argument ranges to kept destination params.
            let old_pool = std::mem::take(&mut ir.val_pool);
            let mut new_pool: Vec<Val> = Vec::with_capacity(old_pool.len());
            let push_verbatim = |new_pool: &mut Vec<Val>, r: ValRange| -> ValRange {
                if r.len == 0 {
                    return ValRange::EMPTY;
                }
                let start = new_pool.len() as u32;
                new_pool.extend_from_slice(
                    &old_pool[r.start as usize..r.start as usize + r.len as usize],
                );
                ValRange { start, len: r.len }
            };
            let kp_offs = &sc.keep_param_offs;
            let kp_data = &sc.keep_param_data;
            let push_filtered =
                |new_pool: &mut Vec<Val>, target: BlockId, r: ValRange| -> ValRange {
                    if r.len == 0 {
                        return ValRange::EMPTY;
                    }
                    let ti = target.0 as usize;
                    let kp = &kp_data[kp_offs[ti] as usize..kp_offs[ti + 1] as usize];
                    let start = new_pool.len() as u32;
                    let slice = &old_pool[r.start as usize..r.start as usize + r.len as usize];
                    for (&v, &keep) in slice.iter().zip(kp.iter()) {
                        if keep {
                            new_pool.push(v);
                        }
                    }
                    let new_len = (new_pool.len() as u32) - start;
                    if new_len == 0 {
                        ValRange::EMPTY
                    } else {
                        ValRange {
                            start,
                            len: new_len,
                        }
                    }
                };

            for bb in &mut ir.blocks {
                for inst in &mut bb.insts {
                    match &mut inst.op {
                        Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                            *args = push_verbatim(&mut new_pool, *args);
                            *rets = push_verbatim(&mut new_pool, *rets);
                        }
                        Op::ExnAlloc { args, .. }
                        | Op::StructNew { fields: args, .. }
                        | Op::StructNewDesc { fields: args, .. }
                        | Op::ArrayNewFixed { elems: args, .. }
                        | Op::ContBind { args, .. }
                        | Op::ContSuspend { args, .. }
                        | Op::ContSwitch { args, .. }
                        | Op::ContResume { args, .. } => {
                            *args = push_verbatim(&mut new_pool, *args);
                        }
                        _ => {}
                    }
                }
                match &mut bb.term {
                    Term::Jump { target, args } => {
                        *args = push_filtered(&mut new_pool, *target, *args);
                    }
                    Term::BranchIf {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    }
                    | Term::CmpBranch {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    } => {
                        *then_args = push_filtered(&mut new_pool, *then_bb, *then_args);
                        *else_args = push_filtered(&mut new_pool, *else_bb, *else_args);
                    }
                    Term::Return { vals } => {
                        *vals = push_verbatim(&mut new_pool, *vals);
                    }
                    Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                        *args = push_verbatim(&mut new_pool, *args);
                    }
                    Term::CallCatch {
                        args,
                        catch_bb,
                        catch_args,
                        ..
                    }
                    | Term::CallIndirectCatch {
                        args,
                        catch_bb,
                        catch_args,
                        ..
                    } => {
                        *args = push_verbatim(&mut new_pool, *args);
                        *catch_args = push_filtered(&mut new_pool, *catch_bb, *catch_args);
                    }
                    Term::BrTable { .. } | Term::ThrowActive | Term::Unreachable => {}
                }
            }
            for td in &mut ir.br_tables {
                let mut edge_map: HashMap<(BlockId, u32, u32), ValRange> = fx_map();
                let mut seen_new: HashSet<(BlockId, u32, u32)> = fx_set();
                let mut new_unique: Vec<(BlockId, ValRange)> =
                    Vec::with_capacity(td.unique_edges.len());
                let mut map_edge = |e: (BlockId, ValRange)| -> (BlockId, ValRange) {
                    let key = (e.0, e.1.start, e.1.len);
                    if let Some(&nr) = edge_map.get(&key) {
                        return (e.0, nr);
                    }
                    let nr = push_filtered(&mut new_pool, e.0, e.1);
                    edge_map.insert(key, nr);
                    if seen_new.insert((e.0, nr.start, nr.len)) {
                        new_unique.push((e.0, nr));
                    }
                    (e.0, nr)
                };
                for e in &mut td.targets {
                    *e = map_edge(*e);
                }
                td.default = map_edge(td.default);
                let edges_changed = !td
                    .unique_edges
                    .iter()
                    .map(|&(target, _)| target)
                    .eq(new_unique.iter().map(|&(target, _)| target));
                changed_cfg |= edges_changed;
                retry |= edges_changed;
                td.unique_edges = new_unique;
            }
            ir.val_pool = new_pool;
            changed_any = true;
        }

        // A stable substitution sweep has already resolved every retained
        // parameter. Mark-sweep follows all of its incoming arguments, so
        // dropping dead columns cannot expose another substitution. Retry
        // only if we hit the sweep limit or changed the table edges.
        if !retry {
            break;
        }
    }
    Ok(PassResult {
        changed_ir: changed_any,
        changed_cfg,
    })
}

/// Early per-function CFG compaction + dead/redundant block-param pruning before inlining so
/// small helpers drop dead loop/if local params and inline cleanly without bloating `val_pool`.
pub fn prune_early_block_params(ir: &mut IrFunc, budget: Option<&CompileBudget>) -> Res<()> {
    let mut dom = CfgDom::default();
    let mut cfg_sc = CfgScratch::default();
    let mut prune_sc = PruneScratch::default();
    prune_early_block_params_with_scratch(ir, budget, &mut dom, &mut cfg_sc, &mut prune_sc)
}

/// Same as `prune_early_block_params`, reusing worker-local `CfgDom`/`CfgScratch`/`PruneScratch`.
pub fn prune_early_block_params_with_scratch(
    ir: &mut IrFunc,
    budget: Option<&CompileBudget>,
    dom: &mut CfgDom,
    cfg_sc: &mut CfgScratch,
    prune_sc: &mut PruneScratch,
) -> Res<()> {
    if ir.blocks.len() <= 1 {
        let mut self_edges = 0u32;
        if let Some(b0) = ir.blocks.first_mut() {
            b0.term.for_each_succ(&ir.br_tables, |s| {
                if s.0 == 0 {
                    self_edges = self_edges.saturating_add(1);
                }
            });
            b0.preds = self_edges;
            b0.is_loop_header = self_edges > 0;
        }
        ir.early_pruned = 2;
        return Ok(());
    }
    let blocks_before = ir.blocks.len();
    rebuild_cfg_and_prune_into(ir, dom, budget, cfg_sc)?;
    let pruned = prune_block_params_with_scratch(ir, dom, budget, prune_sc)?;
    ir.early_pruned = if ir.blocks.len() != blocks_before || pruned {
        1
    } else {
        2
    };
    Ok(())
}

/// Converts trivial single-predecessor `if/else` diamonds with <= 2 strictly pure non-trapping
/// GP instructions per arm (plus optional identical-address GP `Op::Store` in both arms) into
/// branchless `Op::CmpSelect` / `Op::Select` + `Term::Jump(merge)`.
/// Returns `true` if any diamond was converted (so caller can compact merged blocks).
fn if_convert_trivial_diamonds(ir: &mut IrFunc, edge_in: &[u32]) -> bool {
    let n = ir.blocks.len();
    let is_trivial_pure = |op: &Op| -> bool {
        matches!(
            *op,
            Op::ConstI32(_)
                | Op::ConstI64(_)
                | Op::I32Eqz(_)
                | Op::I64Eqz(_)
                | Op::I32WrapI64(_)
                | Op::I64ExtendI32S(_)
                | Op::I64ExtendI32U(_)
                | Op::I32Extend8S(_)
                | Op::I32Extend16S(_)
                | Op::I64Extend8S(_)
                | Op::I64Extend16S(_)
                | Op::I64Extend32S(_)
                | Op::I32BinImm(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I64BinImm(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I32Bin(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I64Bin(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
        )
    };

    let mut converted_any = false;
    let mut dead_arm = vec![false; n];
    for bi in 0..n {
        if dead_arm[bi] {
            continue;
        }
        let (cmp_info, then_bb, then_args, else_bb, else_args) = match ir.blocks[bi].term {
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => (Err(cond), then_bb, then_args, else_bb, else_args),
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => (Ok((kind, a, b)), then_bb, then_args, else_bb, else_args),
            _ => continue,
        };
        let ti = then_bb.0 as usize;
        let ei = else_bb.0 as usize;
        if ti == ei || ti == bi || ei == bi || dead_arm[ti] || dead_arm[ei] {
            continue;
        }
        let is_trivial_arm = |idx: usize| -> bool {
            idx != 0
                && !dead_arm[idx]
                && edge_in[idx] == 1
                && ir.blocks[idx].params.is_empty()
                && ir.blocks[idx].insts.len() <= 2
                && ir.blocks[idx]
                    .insts
                    .iter()
                    .all(|ins| is_trivial_pure(&ins.op))
        };

        // Also support 2-arm diamonds where BOTH arms execute an identical-address GP `Op::Store`
        // (plus <= 2 strictly pure GP instructions) before jumping to the same `merge_bb`:
        // `if cond { store(addr, vt); ... } else { store(addr, ve); ... }` ->
        // `vs = select(cond, vt, ve); store(addr, vs); ...`.
        let extract_arm_store = |idx: usize| -> Option<(usize, StoreKind, Val, u64, Val, bool)> {
            if idx == 0 || dead_arm[idx] || edge_in[idx] != 1 || !ir.blocks[idx].params.is_empty() {
                return None;
            }
            let insts = &ir.blocks[idx].insts;
            if insts.len() > 3 {
                return None;
            }
            let mut found: Option<(usize, StoreKind, Val, u64, Val, bool)> = None;
            for (pos, ins) in insts.iter().enumerate() {
                match ins.op {
                    Op::Store {
                        kind:
                            kind @ (StoreKind::I8 | StoreKind::I16 | StoreKind::I32 | StoreKind::I64),
                        addr,
                        offset,
                        val,
                        checked,
                    } if found.is_none() => {
                        found = Some((pos, kind, addr, offset, val, checked));
                    }
                    ref op if is_trivial_pure(op) => {}
                    _ => return None,
                }
            }
            found
        };

        #[derive(Clone, Copy)]
        struct PairedStore {
            t_pos: usize,
            e_pos: usize,
            kind: StoreKind,
            addr: Val,
            offset: u64,
            t_val: Val,
            e_val: Val,
            checked: bool,
        }

        // Case 1: Classic 2-arm diamond (`bi -> ti -> merge`, `bi -> ei -> merge`), pure or paired-store.
        // Case 2: Single-arm triangle (`bi -> ti -> merge`, `bi -> merge` directly via `else_bb`).
        // Case 3: Single-arm triangle (`bi -> merge` directly via `then_bb`, `bi -> ei -> merge`).
        let mut paired_store: Option<PairedStore> = None;
        let (merge_bb, ta, ea, kill_t, kill_e) = if then_args.len == 0
            && else_args.len == 0
            && is_trivial_arm(ti)
            && is_trivial_arm(ei)
            && let (
                Term::Jump {
                    target: tm,
                    args: ta,
                },
                Term::Jump {
                    target: em,
                    args: ea,
                },
            ) = (ir.blocks[ti].term, ir.blocks[ei].term)
            && tm == em
            && ta.len == ea.len
            && tm.0 as usize != ti
            && tm.0 as usize != ei
        {
            (tm, ta, ea, true, true)
        } else if then_args.len == 0
            && else_args.len == 0
            && let Some((t_pos, t_kind, t_addr, t_off, t_val, t_chk)) = extract_arm_store(ti)
            && let Some((e_pos, e_kind, e_addr, e_off, e_val, e_chk)) = extract_arm_store(ei)
            && t_kind == e_kind
            && t_addr == e_addr
            && t_off == e_off
            && t_chk == e_chk
            && ir.val_tys[t_val.0 as usize].is_gp()
            && ir.val_tys[t_val.0 as usize] == ir.val_tys[e_val.0 as usize]
            && !ir.blocks[ti]
                .insts
                .iter()
                .any(|ins| ins.res == Some(t_addr))
            && !ir.blocks[ei]
                .insts
                .iter()
                .any(|ins| ins.res == Some(e_addr))
            && let (
                Term::Jump {
                    target: tm,
                    args: ta,
                },
                Term::Jump {
                    target: em,
                    args: ea,
                },
            ) = (ir.blocks[ti].term, ir.blocks[ei].term)
            && tm == em
            && ta.len == ea.len
            && tm.0 as usize != ti
            && tm.0 as usize != ei
        {
            paired_store = Some(PairedStore {
                t_pos,
                e_pos,
                kind: t_kind,
                addr: t_addr,
                offset: t_off,
                t_val,
                e_val,
                checked: t_chk,
            });
            (tm, ta, ea, true, true)
        } else if then_args.len == 0
            && is_trivial_arm(ti)
            && let Term::Jump {
                target: tm,
                args: ta,
            } = ir.blocks[ti].term
            && tm == else_bb
            && ta.len == else_args.len
            && tm.0 as usize != ti
        {
            (tm, ta, else_args, true, false)
        } else if else_args.len == 0
            && is_trivial_arm(ei)
            && let Term::Jump {
                target: em,
                args: ea,
            } = ir.blocks[ei].term
            && em == then_bb
            && ea.len == then_args.len
            && em.0 as usize != ei
        {
            (em, then_args, ea, false, true)
        } else {
            continue;
        };

        // Check differing positions: allow up to 2 GP values (lowered to branchless `cmovcc`).
        let t_slice = ir.pool_slice(ta);
        let e_slice = ir.pool_slice(ea);
        let mut diffs = 0usize;
        let mut all_gp = true;
        for (&tv, &ev) in t_slice.iter().zip(e_slice.iter()) {
            if tv != ev {
                diffs += 1;
                if !ir.val_tys[tv.0 as usize].is_gp()
                    || ir.val_tys[tv.0 as usize] != ir.val_tys[ev.0 as usize]
                {
                    all_gp = false;
                    break;
                }
            }
        }
        let store_sel_extra = usize::from(paired_store.is_some_and(|p| p.t_val != p.e_val));
        if !all_gp || diffs > 2 {
            continue;
        }
        if ir.val_tys.len() + diffs + store_sel_extra > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + (ta.len as usize) > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // Speculatively hoist trivial arm(s) into `bi` and emit `CmpSelect`/`Select` per diff.
        // Push merged edge args into `val_pool` BEFORE mutating any blocks so an error leaves CFG intact.
        let t_vals: Vec<Val> = t_slice.to_vec();
        let e_vals: Vec<Val> = e_slice.to_vec();
        let mut sel_insts = Vec::with_capacity(diffs + 2);
        let mut deferred_store: Option<Inst> = None;
        if let Some(ps) = paired_store {
            let store_val = if ps.t_val == ps.e_val {
                ps.t_val
            } else {
                let sv = ir.push_val(ir.val_tys[ps.t_val.0 as usize]);
                let sel_op = match cmp_info {
                    Ok((kind, a, b)) => Op::CmpSelect {
                        kind,
                        a,
                        b,
                        tv: ps.t_val,
                        fv: ps.e_val,
                    },
                    Err(cond) => Op::Select {
                        cond,
                        a: ps.t_val,
                        b: ps.e_val,
                    },
                };
                sel_insts.push(Inst {
                    res: Some(sv),
                    op: sel_op,
                });
                sv
            };
            deferred_store = Some(Inst {
                res: None,
                op: Op::Store {
                    kind: ps.kind,
                    addr: ps.addr,
                    offset: ps.offset,
                    val: store_val,
                    checked: ps.checked,
                },
            });
        }
        let mut merged_args = Vec::with_capacity(t_vals.len());
        for (tv, ev) in t_vals.into_iter().zip(e_vals) {
            if tv == ev {
                merged_args.push(tv);
            } else {
                let ty = ir.val_tys[tv.0 as usize];
                let sel_v = ir.push_val(ty);
                let sel_op = match cmp_info {
                    Ok((kind, a, b)) => Op::CmpSelect {
                        kind,
                        a,
                        b,
                        tv,
                        fv: ev,
                    },
                    Err(cond) => Op::Select { cond, a: tv, b: ev },
                };
                sel_insts.push(Inst {
                    res: Some(sel_v),
                    op: sel_op,
                });
                merged_args.push(sel_v);
            }
        }
        // Emit the single merged `Op::Store` AFTER all `CmpSelect` instructions so all
        // `CmpSelect`s stay immediately adjacent and share a single `cmp` via `live_flags`.
        if let Some(st_ins) = deferred_store {
            sel_insts.push(st_ins);
        }
        let Ok(range) = ir.push_pool(&merged_args) else {
            continue;
        };
        if kill_t {
            let mut t_insts = std::mem::take(&mut ir.blocks[ti].insts);
            if let Some(ps) = paired_store {
                t_insts.remove(ps.t_pos);
            }
            ir.blocks[ti].term = Term::Unreachable;
            dead_arm[ti] = true;
            ir.blocks[bi].insts.extend(t_insts);
        }
        if kill_e {
            let mut e_insts = std::mem::take(&mut ir.blocks[ei].insts);
            if let Some(ps) = paired_store {
                e_insts.remove(ps.e_pos);
            }
            ir.blocks[ei].term = Term::Unreachable;
            dead_arm[ei] = true;
            ir.blocks[bi].insts.extend(e_insts);
        }
        ir.blocks[bi].insts.extend(sel_insts);
        ir.blocks[bi].term = Term::Jump {
            target: merge_bb,
            args: range,
        };
        converted_any = true;
    }
    converted_any
}

/// Splits `BranchIf(Or(c1, c2), then, else)` and `BranchIf(And(c1, c2), then, else)` where `c1`
/// and `c2` are pure boolean-producing (`0`/`1`) comparison ops into two short-circuiting
/// conditional branches so `optimize_ir_with_budget` fuses both directly into `CmpBranch`
/// (eliminating `setcc + movzx + or/and + test` in hot inner loops).
pub(super) fn split_short_circuit_branches(ir: &mut IrFunc) -> bool {
    let is_bool_cmp_op = |op: Op| -> bool {
        matches!(
            op,
            Op::I32Cmp(..)
                | Op::I32CmpImm(..)
                | Op::I64Cmp(..)
                | Op::I64CmpImm(..)
                | Op::F32Cmp(..)
                | Op::F64Cmp(..)
                | Op::I32Eqz(_)
                | Op::I64Eqz(_)
        )
    };
    let has_cand = ir.blocks.iter().any(|b| {
        let Term::BranchIf {
            cond,
            then_bb,
            else_bb,
            ..
        } = b.term
        else {
            return false;
        };
        if then_bb == else_bb {
            return false;
        }
        let Some((cond_idx, l, r)) = b.insts.iter().enumerate().rev().find_map(|(i, ins)| {
            if ins.res != Some(cond) {
                return None;
            }
            match ins.op {
                Op::I32Bin(IntBinOp::Or | IntBinOp::And, l, r) if l != r => Some((i, l, r)),
                _ => None,
            }
        }) else {
            return false;
        };
        // Reject obvious bitwise-mask false positives before allocating whole-function arrays:
        // at least one of `l`/`r` must be defined in `b.insts[..cond_idx]` as a boolean cmp,
        // and neither may be defined in `b.insts[..cond_idx]` as a non-boolean op.
        let mut l_local: Option<bool> = None;
        let mut r_local: Option<bool> = None;
        for ins in b.insts[..cond_idx].iter().rev() {
            if ins.res == Some(l) && l_local.is_none() {
                l_local = Some(is_bool_cmp_op(ins.op));
                if r_local.is_some() {
                    break;
                }
            } else if ins.res == Some(r) && r_local.is_none() {
                r_local = Some(is_bool_cmp_op(ins.op));
                if l_local.is_some() {
                    break;
                }
            }
        }
        (l_local == Some(true) && r_local != Some(false))
            || (r_local == Some(true) && l_local != Some(false))
    });
    if !has_cand {
        return false;
    }
    let n_vals = ir.val_tys.len();
    let mut use_count = vec![0u32; n_vals];
    let mut is_bool_cmp = vec![false; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(res) = inst.res
                && matches!(
                    inst.op,
                    Op::I32Cmp(..)
                        | Op::I32CmpImm(..)
                        | Op::I64Cmp(..)
                        | Op::I64CmpImm(..)
                        | Op::F32Cmp(..)
                        | Op::F64Cmp(..)
                        | Op::I32Eqz(_)
                        | Op::I64Eqz(_)
                )
            {
                is_bool_cmp[res.0 as usize] = true;
            }
            inst.op.for_each_use(&ir.val_pool, |v| {
                use_count[v.0 as usize] = use_count[v.0 as usize].saturating_add(1);
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            use_count[v.0 as usize] = use_count[v.0 as usize].saturating_add(1);
        });
    }

    let orig_blocks = ir.blocks.len();
    let mut split_any = false;
    for bi in 0..orig_blocks {
        if ir.blocks.len() >= MAX_BLOCKS_PER_FN {
            break;
        }
        let Term::BranchIf {
            cond,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = ir.blocks[bi].term
        else {
            continue;
        };
        if then_bb == else_bb || use_count[cond.0 as usize] != 1 {
            continue;
        }
        let Some((cond_idx, is_or, lhs, rhs)) = ir.blocks[bi]
            .insts
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, ins)| {
                if ins.res != Some(cond) {
                    return None;
                }
                match ins.op {
                    Op::I32Bin(IntBinOp::Or, l, r) if l != r => Some((i, true, l, r)),
                    Op::I32Bin(IntBinOp::And, l, r) if l != r => Some((i, false, l, r)),
                    _ => None,
                }
            })
        else {
            continue;
        };
        if !is_bool_cmp[lhs.0 as usize] || !is_bool_cmp[rhs.0 as usize] {
            continue;
        }
        let lhs_in_bi = ir.blocks[bi].insts[..cond_idx]
            .iter()
            .any(|ins| ins.res == Some(lhs));
        let rhs_idx_in_bi = ir.blocks[bi].insts[..cond_idx]
            .iter()
            .rposition(|ins| ins.res == Some(rhs));
        if !lhs_in_bi && rhs_idx_in_bi.is_none() {
            continue;
        }

        // Duplicate the shared target's edge arguments before mutating the CFG.
        let shared_args = if is_or { then_args } else { else_args };
        let dup_args = if shared_args.len == 0 {
            ValRange::EMPTY
        } else {
            let copy: Vec<Val> = ir.pool_slice(shared_args).to_vec();
            let Ok(r) = ir.push_pool(&copy) else {
                continue;
            };
            r
        };

        // Remove `cond` (guaranteed `cond_idx > rhs_idx` in SSA), and move `rhs` into `mid_bb`
        // if `rhs` is defined in `bi` with `cond` as its sole use.
        ir.blocks[bi].insts.remove(cond_idx);
        let mut mid_insts = Vec::new();
        if let Some(ri) = rhs_idx_in_bi
            && use_count[rhs.0 as usize] == 1
        {
            let rhs_inst = ir.blocks[bi].insts.remove(ri);
            mid_insts.push(rhs_inst);
        }

        let mid_bb = BlockId(ir.blocks.len() as u32);
        if is_or {
            ir.blocks[then_bb.0 as usize].preds =
                ir.blocks[then_bb.0 as usize].preds.saturating_add(1);
            ir.blocks[bi].term = Term::BranchIf {
                cond: lhs,
                then_bb,
                then_args,
                else_bb: mid_bb,
                else_args: ValRange::EMPTY,
            };
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: mid_insts,
                term: Term::BranchIf {
                    cond: rhs,
                    then_bb,
                    then_args: dup_args,
                    else_bb,
                    else_args,
                },
                is_loop_header: false,
                preds: 1,
            });
        } else {
            ir.blocks[else_bb.0 as usize].preds =
                ir.blocks[else_bb.0 as usize].preds.saturating_add(1);
            ir.blocks[bi].term = Term::BranchIf {
                cond: lhs,
                then_bb: mid_bb,
                then_args: ValRange::EMPTY,
                else_bb,
                else_args,
            };
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: mid_insts,
                term: Term::BranchIf {
                    cond: rhs,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args: dup_args,
                },
                is_loop_header: false,
                preds: 1,
            });
        }
        split_any = true;
    }
    split_any
}

/// Late CFG cleanup: threads single-predecessor empty jump trampolines off `BranchIf`/`CmpBranch`
/// edges (`cur -> tramp(empty) -> m(m_args)` -> `cur -> m(m_args)` when `m != other`), exposing
/// true triangle `if` shapes to `regalloc` without perturbing earlier loop pattern matchers.
fn thread_empty_branch_trampolines(ir: &mut IrFunc, edge_in: &mut [u32]) -> bool {
    let n = ir.blocks.len();
    let mut dead = vec![false; n];
    let mut changed = false;
    for bi in 0..n {
        if dead[bi] {
            continue;
        }
        let (mut then_bb, mut then_args, mut else_bb, mut else_args) = match ir.blocks[bi].term {
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => (then_bb, then_args, else_bb, else_args),
            _ => continue,
        };
        let mut updated = false;
        for is_then in [true, false] {
            let (tgt, t_args, other) = if is_then {
                (&mut then_bb, &mut then_args, else_bb)
            } else {
                (&mut else_bb, &mut else_args, then_bb)
            };
            let ti = tgt.0 as usize;
            if t_args.len == 0
                && ti != 0
                && ti != bi
                && !dead[ti]
                && edge_in[ti] == 1
                && ir.blocks[ti].params.is_empty()
                && ir.blocks[ti].insts.is_empty()
                && let Term::Jump {
                    target: real_t,
                    args: real_args,
                } = ir.blocks[ti].term
                && real_t.0 as usize != ti
                && real_t != other
            {
                *tgt = real_t;
                *t_args = real_args;
                ir.blocks[ti].term = Term::Unreachable;
                dead[ti] = true;
                edge_in[ti] = 0;
                edge_in[real_t.0 as usize] = edge_in[real_t.0 as usize].saturating_add(1);
                updated = true;
                changed = true;
            }
        }
        if updated {
            match &mut ir.blocks[bi].term {
                Term::BranchIf {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                }
                | Term::CmpBranch {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                } => {
                    *tb = then_bb;
                    *ta = then_args;
                    *eb = else_bb;
                    *ea = else_args;
                }
                _ => unreachable!(),
            }
        }
    }
    changed
}

/// For a short-circuit chain, forward a known result through empty join blocks
/// to the branch that consumes it. Loads and other instructions stay on their
/// original paths. A skipped block's parameters must have no uses outside it.
pub(super) fn thread_short_circuit_joins(ir: &mut IrFunc) -> Res<bool> {
    let mut uses = vec![0u32; ir.val_tys.len()];
    let mut consts = vec![None; ir.val_tys.len()];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let (Some(res), Op::ConstI32(value)) = (inst.res, inst.op) {
                consts[res.0 as usize] = Some(value);
            }
            inst.op
                .for_each_use(&ir.val_pool, |v| uses[v.0 as usize] += 1);
        }
        bb.term
            .for_each_use(&ir.val_pool, &ir.br_tables, |v| uses[v.0 as usize] += 1);
    }
    let can_skip: Vec<_> = ir
        .blocks
        .iter()
        .map(|bb| {
            if !bb.insts.is_empty() || bb.is_loop_header {
                return false;
            }
            bb.term
                .for_each_use(&ir.val_pool, &ir.br_tables, |v| uses[v.0 as usize] -= 1);
            let local = bb.params.iter().all(|v| uses[v.0 as usize] == 0);
            bb.term
                .for_each_use(&ir.val_pool, &ir.br_tables, |v| uses[v.0 as usize] += 1);
            local
        })
        .collect();
    let terms: Vec<_> = ir.blocks.iter().map(|bb| bb.term).collect();
    let mut changed = false;
    let mut incoming = Vec::new();
    let mut outgoing = Vec::new();
    for (bi, &original_term) in terms.iter().enumerate() {
        let mut thread = |target: &mut BlockId, args: &mut ValRange| -> Res<()> {
            let start = *target;
            let mut cursor = start;
            incoming.clear();
            incoming.extend_from_slice(ir.pool_slice(*args));
            for _ in 0..16 {
                let idx = cursor.0 as usize;
                if idx == 0 || idx == bi || !can_skip[idx] {
                    break;
                }
                let bb = &ir.blocks[idx];
                let resolve = |v| {
                    bb.params
                        .iter()
                        .position(|&p| p == v)
                        .map_or(v, |i| incoming[i])
                };
                let branch = |v, invert, then_bb, then_args, else_bb, else_args| {
                    let value = consts[resolve(v).0 as usize]?;
                    Some(if (value != 0) ^ invert {
                        (then_bb, then_args)
                    } else {
                        (else_bb, else_args)
                    })
                };
                let edge = match terms[idx] {
                    Term::Jump { target, args } => Some((target, args)),
                    Term::BranchIf {
                        cond,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    } => branch(cond, false, then_bb, then_args, else_bb, else_args),
                    Term::CmpBranch {
                        kind: CmpBranchKind::I32Imm(op @ (CmpOp::Eq | CmpOp::Ne), 0),
                        a,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    } => branch(a, op == CmpOp::Eq, then_bb, then_args, else_bb, else_args),
                    _ => None,
                };
                let Some((next, next_args)) = edge else { break };
                if next == cursor || next == start {
                    break;
                }
                outgoing.clear();
                outgoing.extend(ir.pool_slice(next_args).iter().copied().map(resolve));
                std::mem::swap(&mut incoming, &mut outgoing);
                cursor = next;
            }
            if cursor != start {
                *target = cursor;
                *args = ir.push_pool(&incoming)?;
                changed = true;
            }
            Ok(())
        };
        let mut term = original_term;
        match &mut term {
            Term::Jump { target, args } => thread(target, args)?,
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                thread(then_bb, then_args)?;
                thread(else_bb, else_args)?;
            }
            _ => {}
        }
        ir.blocks[bi].term = term;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x64::ir::Ty;

    fn loop_ir() -> IrFunc {
        let block = |term, preds, is_loop_header| Block {
            params: Vec::new(),
            insts: Vec::new(),
            term,
            preds,
            is_loop_header,
        };
        IrFunc {
            func_index: 0,
            memory64: false,
            uses_gc: false,
            context_switching_funcs: None,
            params: vec![Val(0)],
            result_tys: Vec::new(),
            val_tys: vec![Ty::I32],
            val_ref_kinds: Vec::new(),
            blocks: vec![
                block(
                    Term::Jump {
                        target: BlockId(1),
                        args: ValRange::EMPTY,
                    },
                    0,
                    false,
                ),
                block(
                    Term::BranchIf {
                        cond: Val(0),
                        then_bb: BlockId(1),
                        then_args: ValRange::EMPTY,
                        else_bb: BlockId(2),
                        else_args: ValRange::EMPTY,
                    },
                    2,
                    true,
                ),
                block(
                    Term::Return {
                        vals: ValRange::EMPTY,
                    },
                    1,
                    false,
                ),
            ],
            val_pool: Vec::new(),
            v128_consts: Vec::new(),
            br_tables: Vec::new(),
            cont_handlers: Vec::new(),
            wide_chains: Vec::new(),
            outer_simd_loops: Vec::new(),
            needs_stack_check: false,
            elided_callee_stack_bytes: 0,
            early_pruned: 2,
        }
    }

    #[test]
    fn cfg_cache_retains_analysis_after_instruction_edit_and_rebuilds_after_branch_fold() {
        let mut ir = loop_ir();
        let mut cache = CfgCache::default();
        let mut peephole = OptIrScratch::default();
        let dom = cache.analysis(&ir, None).unwrap();
        assert_eq!(dom.preds(1), &[0, 1]);
        assert_eq!(dom.rpo, [0, 1, 2]);
        assert_eq!(dom.idom, [0, 0, 1]);
        assert_eq!(dom.natural_loops()[0].body, [1]);

        let cond = ir.push_val(Ty::I32);
        ir.blocks[1].insts.push(Inst {
            res: Some(cond),
            op: Op::ConstI32(0),
        });
        cache.optimize_ir(&mut ir, None, &mut peephole).unwrap();
        assert!(!cache.prune(&mut ir, None).unwrap());
        assert!(
            cache
                .analysis(&ir, None)
                .unwrap()
                .natural_loops
                .get()
                .is_some()
        );

        let Term::BranchIf { cond: old_cond, .. } = &mut ir.blocks[1].term else {
            unreachable!()
        };
        *old_cond = cond;
        // The previous peephole eliminated the constant because the branch did not use it.
        ir.blocks[1].insts.push(Inst {
            res: Some(cond),
            op: Op::ConstI32(0),
        });
        cache.optimize_ir(&mut ir, None, &mut peephole).unwrap();
        assert!(!cache.valid);
        let dom = cache.analysis(&ir, None).unwrap();
        assert_eq!(dom.preds(1), &[0]);
        assert!(dom.natural_loops().is_empty());
        assert!(cache.prune(&mut ir, None).unwrap());
        assert_eq!(ir.blocks.len(), 1);
        assert_eq!(cache.analysis(&ir, None).unwrap().idom, [0]);
    }

    #[test]
    fn cfg_cache_detects_branch_inversion_without_compaction() {
        let mut ir = loop_ir();
        let mut cache = CfgCache::default();
        cache.analysis(&ir, None).unwrap();
        let cond = ir.push_val(Ty::I32);
        ir.blocks[1].insts.push(Inst {
            res: Some(cond),
            op: Op::I32Eqz(Val(0)),
        });
        let Term::BranchIf { cond: old_cond, .. } = &mut ir.blocks[1].term else {
            unreachable!()
        };
        *old_cond = cond;
        cache
            .optimize_ir(&mut ir, None, &mut OptIrScratch::default())
            .unwrap();

        assert!(!cache.valid);
        assert!(!cache.prune(&mut ir, None).unwrap());
        assert_eq!(cache.analysis(&ir, None).unwrap().succs(1), &[2, 1]);
    }

    #[test]
    fn pruning_retries_when_loop_parameters_need_more_than_four_sweeps() {
        let mut ir = loop_ir();
        ir.blocks[0].params = vec![Val(0)];
        ir.val_tys.resize(7, Ty::I32);
        ir.blocks[1].params = (1..=6).map(Val).collect();
        // p6 = phi(x, p6), p5 = phi(x, p6), ..., p1 = phi(x, p2).
        // Each forward sweep resolves just one more parameter from the end.
        let initial = ir.push_pool(&[Val(0); 6]).unwrap();
        let back = ir
            .push_pool(&[Val(2), Val(3), Val(4), Val(5), Val(6), Val(6)])
            .unwrap();
        ir.blocks[0].term = Term::Jump {
            target: BlockId(1),
            args: initial,
        };
        ir.blocks[1].term = Term::BranchIf {
            cond: Val(1),
            then_bb: BlockId(1),
            then_args: back,
            else_bb: BlockId(2),
            else_args: ValRange::EMPTY,
        };

        let mut cache = CfgCache::default();
        cache.prune_params(&mut ir, None).unwrap();
        assert!(ir.blocks[1].params.is_empty());
        assert!(matches!(
            ir.blocks[1].term,
            Term::BranchIf {
                cond: Val(0),
                then_args: ValRange::EMPTY,
                ..
            }
        ));
    }

    #[test]
    fn cfg_cache_invalidates_when_param_pruning_coalesces_table_edges() {
        let mut ir = loop_ir();
        ir.blocks.truncate(2);
        ir.params.push(Val(1));
        ir.val_tys.resize(3, Ty::I32);
        ir.blocks[1].params.push(Val(2));
        ir.blocks[1].term = Term::Return {
            vals: ValRange::EMPTY,
        };
        ir.blocks[1].is_loop_header = false;
        let a = (BlockId(1), ir.push_pool(&[Val(0)]).unwrap());
        let b = (BlockId(1), ir.push_pool(&[Val(1)]).unwrap());
        ir.br_tables.push(BrTableData {
            targets: vec![a],
            default: b,
            unique_edges: vec![a, b],
        });
        ir.blocks[0].term = Term::BrTable {
            idx: Val(0),
            table_idx: 0,
        };

        let mut cache = CfgCache::default();
        cache.prune_params(&mut ir, None).unwrap();
        assert!(ir.blocks[1].params.is_empty());
        assert_eq!(
            ir.br_tables[0].unique_edges,
            [(BlockId(1), ValRange::EMPTY)]
        );
        assert!(!cache.valid);
        assert!(cache.prune(&mut ir, None).unwrap());
        assert_eq!(ir.blocks[1].preds, 1);
        assert_eq!(cache.analysis(&ir, None).unwrap().preds(1), &[0]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "Stage 2 CFG changed without cache invalidation")]
    fn cfg_cache_fingerprint_rejects_unreported_edge_order_change() {
        let mut ir = loop_ir();
        let mut cache = CfgCache::default();
        cache.analysis(&ir, None).unwrap();
        let Term::BranchIf {
            then_bb, else_bb, ..
        } = &mut ir.blocks[1].term
        else {
            unreachable!()
        };
        std::mem::swap(then_bb, else_bb);
        let _ = cache.analysis(&ir, None);
    }
}

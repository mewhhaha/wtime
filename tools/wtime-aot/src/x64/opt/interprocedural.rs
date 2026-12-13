//! Call-graph analysis, function effects, and stack and trap-check elision.

use super::Res;
use crate::x64::ir::{ByteMaskCombine, IntBinOp, IrFunc, Op, Term};
use crate::x64::module::{CompileBudget, X64Module};
use crate::x64::regalloc::AllocResult;

/// Fallibly computes Tarjan SCCs directly from a `(u32, u32)` callee-count slice lookup (zero
/// per-function `Vec<usize>` allocation), returning `None` on allocation failure.
pub fn try_call_graph_sccs_from_pair_lookup<'a, F>(
    n: usize,
    edges_of: F,
) -> Option<(Vec<bool>, Vec<usize>)>
where
    F: Fn(usize) -> &'a [(u32, u32)],
{
    let mut index = Vec::new();
    index.try_reserve_exact(n).ok()?;
    index.resize(n, u32::MAX);
    let mut lowlink = Vec::new();
    lowlink.try_reserve_exact(n).ok()?;
    lowlink.resize(n, 0u32);
    let mut on_stack = Vec::new();
    on_stack.try_reserve_exact(n).ok()?;
    on_stack.resize(n, false);
    let mut stack: Vec<usize> = Vec::new();
    stack.try_reserve_exact(n).ok()?;
    let mut cur_idx = 0u32;
    let mut in_cycle = Vec::new();
    in_cycle.try_reserve_exact(n).ok()?;
    in_cycle.resize(n, false);
    let mut topo_bottom_up = Vec::new();
    topo_bottom_up.try_reserve_exact(n).ok()?;
    let mut frames: Vec<(usize, usize)> = Vec::new();
    frames.try_reserve_exact(n).ok()?;
    let mut scc: Vec<usize> = Vec::new();
    scc.try_reserve_exact(n).ok()?;

    for start in 0..n {
        if index[start] != u32::MAX {
            continue;
        }
        index[start] = cur_idx;
        lowlink[start] = cur_idx;
        cur_idx += 1;
        stack.push(start);
        on_stack[start] = true;
        frames.push((start, 0));

        while let Some((v, ei)) = frames.last_mut() {
            let v = *v;
            let row = edges_of(v);
            if *ei < row.len() {
                let w = row[*ei].0 as usize;
                *ei += 1;
                if index[w] == u32::MAX {
                    index[w] = cur_idx;
                    lowlink[w] = cur_idx;
                    cur_idx += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(index[w]);
                }
            } else {
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == index[v] {
                    scc.clear();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let cyclic = scc.len() > 1
                        || (scc.len() == 1
                            && edges_of(scc[0]).iter().any(|&(c, _)| c == scc[0] as u32));
                    for &node in &scc {
                        if cyclic {
                            in_cycle[node] = true;
                        }
                        topo_bottom_up.push(node);
                    }
                }
            }
        }
    }
    Some((in_cycle, topo_bottom_up))
}

/// Fallibly computes Tarjan SCCs directly from a `u32` callee-slice lookup (zero per-function
/// `Vec<usize>` allocation), returning `None` on allocation failure.
pub fn try_call_graph_sccs_from_u32_lookup<'a, F>(
    n: usize,
    edges_of: F,
) -> Option<(Vec<bool>, Vec<usize>)>
where
    F: Fn(usize) -> &'a [u32],
{
    let mut index = Vec::new();
    index.try_reserve_exact(n).ok()?;
    index.resize(n, u32::MAX);
    let mut lowlink = Vec::new();
    lowlink.try_reserve_exact(n).ok()?;
    lowlink.resize(n, 0u32);
    let mut on_stack = Vec::new();
    on_stack.try_reserve_exact(n).ok()?;
    on_stack.resize(n, false);
    let mut stack: Vec<usize> = Vec::new();
    stack.try_reserve_exact(n).ok()?;
    let mut cur_idx = 0u32;
    let mut in_cycle = Vec::new();
    in_cycle.try_reserve_exact(n).ok()?;
    in_cycle.resize(n, false);
    let mut topo_bottom_up = Vec::new();
    topo_bottom_up.try_reserve_exact(n).ok()?;
    let mut frames: Vec<(usize, usize)> = Vec::new();
    frames.try_reserve_exact(n).ok()?;
    let mut scc: Vec<usize> = Vec::new();
    scc.try_reserve_exact(n).ok()?;

    for start in 0..n {
        if index[start] != u32::MAX {
            continue;
        }
        index[start] = cur_idx;
        lowlink[start] = cur_idx;
        cur_idx += 1;
        stack.push(start);
        on_stack[start] = true;
        frames.push((start, 0));

        while let Some((v, ei)) = frames.last_mut() {
            let v = *v;
            let row = edges_of(v);
            if *ei < row.len() {
                let w = row[*ei] as usize;
                *ei += 1;
                if index[w] == u32::MAX {
                    index[w] = cur_idx;
                    lowlink[w] = cur_idx;
                    cur_idx += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(index[w]);
                }
            } else {
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == index[v] {
                    scc.clear();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let cyclic = scc.len() > 1
                        || (scc.len() == 1 && edges_of(scc[0]).contains(&(scc[0] as u32)));
                    for &node in &scc {
                        if cyclic {
                            in_cycle[node] = true;
                        }
                        topo_bottom_up.push(node);
                    }
                }
            }
        }
    }
    Some((in_cycle, topo_bottom_up))
}

/// Fallibly computes Tarjan SCCs from an adjacency list of defined-function edges,
/// returning `None` on allocation failure so optional cache preparation can degrade cleanly.
#[allow(dead_code)]
pub fn try_call_graph_sccs_from_edges(edges: &[Vec<usize>]) -> Option<(Vec<bool>, Vec<usize>)> {
    let n = edges.len();
    let mut index = Vec::new();
    index.try_reserve_exact(n).ok()?;
    index.resize(n, u32::MAX);
    let mut lowlink = Vec::new();
    lowlink.try_reserve_exact(n).ok()?;
    lowlink.resize(n, 0u32);
    let mut on_stack = Vec::new();
    on_stack.try_reserve_exact(n).ok()?;
    on_stack.resize(n, false);
    let mut stack: Vec<usize> = Vec::new();
    stack.try_reserve_exact(n).ok()?;
    let mut cur_idx = 0u32;
    let mut in_cycle = Vec::new();
    in_cycle.try_reserve_exact(n).ok()?;
    in_cycle.resize(n, false);
    let mut topo_bottom_up = Vec::new();
    topo_bottom_up.try_reserve_exact(n).ok()?;
    let mut frames: Vec<(usize, usize)> = Vec::new();
    frames.try_reserve_exact(n).ok()?;
    let mut scc: Vec<usize> = Vec::new();
    scc.try_reserve_exact(n).ok()?;

    // Iterative Tarjan SCC so deep call chains never overflow the host stack.
    for start in 0..n {
        if index[start] != u32::MAX {
            continue;
        }
        index[start] = cur_idx;
        lowlink[start] = cur_idx;
        cur_idx += 1;
        stack.push(start);
        on_stack[start] = true;
        frames.push((start, 0));

        while let Some((v, ei)) = frames.last_mut() {
            let v = *v;
            if *ei < edges[v].len() {
                let w = edges[v][*ei];
                *ei += 1;
                if index[w] == u32::MAX {
                    index[w] = cur_idx;
                    lowlink[w] = cur_idx;
                    cur_idx += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(index[w]);
                }
            } else {
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == index[v] {
                    scc.clear();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let cyclic =
                        scc.len() > 1 || (scc.len() == 1 && edges[scc[0]].contains(&scc[0]));
                    for &node in &scc {
                        if cyclic {
                            in_cycle[node] = true;
                        }
                        topo_bottom_up.push(node);
                    }
                }
            }
        }
    }
    Some((in_cycle, topo_bottom_up))
}

/// Computes Tarjan SCCs from an adjacency list of defined-function edges and returns `(in_cycle, topo_bottom_up)`.
pub fn call_graph_sccs_from_edges(edges: &[Vec<usize>]) -> (Vec<bool>, Vec<usize>) {
    let n = edges.len();
    let mut index = vec![u32::MAX; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut cur_idx = 0u32;
    let mut in_cycle = vec![false; n];
    let mut topo_bottom_up = Vec::with_capacity(n);

    // Iterative Tarjan SCC so deep call chains never overflow the host stack.
    let mut frames: Vec<(usize, usize)> = Vec::new();
    for start in 0..n {
        if index[start] != u32::MAX {
            continue;
        }
        index[start] = cur_idx;
        lowlink[start] = cur_idx;
        cur_idx += 1;
        stack.push(start);
        on_stack[start] = true;
        frames.push((start, 0));

        while let Some((v, ei)) = frames.last_mut() {
            let v = *v;
            if *ei < edges[v].len() {
                let w = edges[v][*ei];
                *ei += 1;
                if index[w] == u32::MAX {
                    index[w] = cur_idx;
                    lowlink[w] = cur_idx;
                    cur_idx += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(index[w]);
                }
            } else {
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == index[v] {
                    let mut scc = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    let cyclic =
                        scc.len() > 1 || (scc.len() == 1 && edges[scc[0]].contains(&scc[0]));
                    for &node in &scc {
                        if cyclic {
                            in_cycle[node] = true;
                        }
                        topo_bottom_up.push(node);
                    }
                }
            }
        }
    }
    (in_cycle, topo_bottom_up)
}

// ============================================================================
// 3. Interprocedural Effect Analysis
// ============================================================================

/// Computes Store interprocedural context-effect flags (`CTX_FLAG_*`) for all functions:
/// - `CTX_FLAG_TAIL_SWITCH`: callee can finish in a different Store instance via tail calls
///   (determines whether a direct local call must save/restore `R15`).
/// - `CTX_FLAG_CLOBBERS_MEM_REGS`: callee can transitively execute any import or indirect call
///   (non-tail or tail), overwriting `R13`/`R14` without saving/restoring them in memoryless modules
///   (determines whether a memoryless function can safely borrow `R13`/`R14` across local calls).
pub fn mark_context_switching_functions(
    irs: &mut [IrFunc],
    n_imports: usize,
    budget: &CompileBudget,
) -> Result<(), String> {
    let n_funcs = n_imports + irs.len();
    let mut flags = vec![0u8; n_funcs];
    flags[..n_imports]
        .fill(crate::x64::ir::CTX_FLAG_TAIL_SWITCH | crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS);
    let mut tail_callers = vec![Vec::new(); n_funcs];
    let mut all_callers = vec![Vec::new(); n_funcs];
    let mut tail_work: Vec<usize> = (0..n_imports).collect();
    let mut mem_work: Vec<usize> = (0..n_imports).collect();
    for ir in irs.iter() {
        budget.check_deadline()?;
        let fi = ir.func_index;
        for bb in &ir.blocks {
            for inst in &bb.insts {
                match inst.op {
                    Op::Call { func, .. } => {
                        all_callers[func as usize].push(fi);
                    }
                    Op::CallIndirect { .. }
                    | Op::ContNew { .. }
                    | Op::ContBind { .. }
                    | Op::ContSuspend { .. }
                    | Op::ContSwitch { .. }
                    | Op::ContResume { .. }
                        if (flags[fi] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 =>
                    {
                        flags[fi] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
                        mem_work.push(fi);
                    }
                    _ => {}
                }
            }
            match bb.term {
                Term::ReturnCall { func, .. } => {
                    tail_callers[func as usize].push(fi);
                    all_callers[func as usize].push(fi);
                }
                Term::CallCatch { func, .. } => {
                    all_callers[func as usize].push(fi);
                }
                Term::ReturnCallIndirect { .. } => {
                    if (flags[fi] & crate::x64::ir::CTX_FLAG_TAIL_SWITCH) == 0 {
                        flags[fi] |= crate::x64::ir::CTX_FLAG_TAIL_SWITCH;
                        tail_work.push(fi);
                    }
                    if (flags[fi] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 {
                        flags[fi] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
                        mem_work.push(fi);
                    }
                }
                Term::CallIndirectCatch { .. }
                    if (flags[fi] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 =>
                {
                    flags[fi] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
                    mem_work.push(fi);
                }
                _ => {}
            }
        }
    }
    while let Some(f) = tail_work.pop() {
        for &caller in &tail_callers[f] {
            if (flags[caller] & crate::x64::ir::CTX_FLAG_TAIL_SWITCH) == 0 {
                flags[caller] |= crate::x64::ir::CTX_FLAG_TAIL_SWITCH;
                tail_work.push(caller);
            }
        }
    }
    while let Some(f) = mem_work.pop() {
        for &caller in &all_callers[f] {
            if (flags[caller] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 {
                flags[caller] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
                mem_work.push(caller);
            }
        }
    }
    let effects: std::sync::Arc<[u8]> = flags.into();
    for ir in irs {
        ir.context_switching_funcs = Some(effects.clone());
    }
    Ok(())
}

/// Extracts per-function Store context-switch inputs post-inlining:
/// - `ctx_local_flags`: bit 0 = has `Term::ReturnCallIndirect`; bit 1 = has any indirect call.
/// - `tail_callees`: sorted unique `Term::ReturnCall { func }` targets `< n_total`.
pub fn try_extract_ctx_switch_info(ir: &IrFunc, n_total: usize) -> Option<(u8, Vec<u32>)> {
    let mut local_flags = 0u8;
    let mut tail_callees: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if matches!(inst.op, Op::CallIndirect { .. }) || inst.op.is_cont_call() {
                local_flags |= 2;
            }
        }
        match bb.term {
            Term::ReturnCall { func, .. } if (func as usize) < n_total => {
                if tail_callees.len() == tail_callees.capacity() {
                    tail_callees.try_reserve(1).ok()?;
                }
                tail_callees.push(func);
            }
            Term::ReturnCallIndirect { .. } => {
                local_flags |= 3;
            }
            Term::CallIndirectCatch { .. } => {
                local_flags |= 2;
            }
            _ => {}
        }
    }
    crate::x64::sort::sort_u32(&mut tail_callees);
    tail_callees.dedup();
    Some((local_flags, tail_callees))
}

/// Fallibly computes the exact same `CTX_FLAG_*` array as `mark_context_switching_functions`
/// strictly from cached/fresh `(ctx_local_flags, tail_callees, direct_callees)` per defined fn.
pub fn try_compute_context_switching_flags_from_lookup<'a, F>(
    n_imports: usize,
    n_defs: usize,
    get: F,
) -> Option<std::sync::Arc<[u8]>>
where
    F: Fn(usize) -> (u8, &'a [u32], &'a [u32]),
{
    let n_funcs = n_imports.checked_add(n_defs)?;
    let mut flags = Vec::new();
    flags.try_reserve_exact(n_funcs).ok()?;
    flags.resize(n_funcs, 0u8);
    flags[..n_imports]
        .fill(crate::x64::ir::CTX_FLAG_TAIL_SWITCH | crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS);
    let mut tail_callers = Vec::new();
    tail_callers.try_reserve_exact(n_funcs).ok()?;
    tail_callers.resize_with(n_funcs, Vec::new);
    let mut all_callers = Vec::new();
    all_callers.try_reserve_exact(n_funcs).ok()?;
    all_callers.resize_with(n_funcs, Vec::new);
    let mut tail_work = Vec::new();
    tail_work.try_reserve(n_imports).ok()?;
    let mut mem_work = Vec::new();
    mem_work.try_reserve(n_imports).ok()?;
    for i in 0..n_imports {
        tail_work.push(i);
        mem_work.push(i);
    }
    for bi in 0..n_defs {
        let fi = n_imports + bi;
        let (local_flags, tail_cs, direct_cs) = get(bi);
        if (local_flags & 1) != 0 && (flags[fi] & crate::x64::ir::CTX_FLAG_TAIL_SWITCH) == 0 {
            flags[fi] |= crate::x64::ir::CTX_FLAG_TAIL_SWITCH;
            if tail_work.len() == tail_work.capacity() {
                tail_work.try_reserve(1).ok()?;
            }
            tail_work.push(fi);
        }
        if (local_flags & 2) != 0 && (flags[fi] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 {
            flags[fi] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
            if mem_work.len() == mem_work.capacity() {
                mem_work.try_reserve(1).ok()?;
            }
            mem_work.push(fi);
        }
        for &c in tail_cs {
            let cu = c as usize;
            if cu < n_funcs {
                let row = &mut tail_callers[cu];
                if row.len() == row.capacity() {
                    row.try_reserve(1).ok()?;
                }
                row.push(fi);
            }
        }
        for &c in direct_cs {
            let cu = c as usize;
            if cu < n_funcs {
                let row = &mut all_callers[cu];
                if row.len() == row.capacity() {
                    row.try_reserve(1).ok()?;
                }
                row.push(fi);
            }
        }
    }
    while let Some(f) = tail_work.pop() {
        for &caller in &tail_callers[f] {
            if (flags[caller] & crate::x64::ir::CTX_FLAG_TAIL_SWITCH) == 0 {
                flags[caller] |= crate::x64::ir::CTX_FLAG_TAIL_SWITCH;
                if tail_work.len() == tail_work.capacity() {
                    tail_work.try_reserve(1).ok()?;
                }
                tail_work.push(caller);
            }
        }
    }
    while let Some(f) = mem_work.pop() {
        for &caller in &all_callers[f] {
            if (flags[caller] & crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS) == 0 {
                flags[caller] |= crate::x64::ir::CTX_FLAG_CLOBBERS_MEM_REGS;
                if mem_work.len() == mem_work.capacity() {
                    mem_work.try_reserve(1).ok()?;
                }
                mem_work.push(caller);
            }
        }
    }
    Some(flags.into())
}

/// Non-transitive own side-effect summary of one defined function (post-inlining, pre-Stage-2 opt).
#[derive(Clone, PartialEq, Eq)]
pub struct FnOwnEffects {
    pub writes_mem: bool,
    pub grows_mem: bool,
    pub writes_all_globals: bool,
    pub written_globals: Vec<u64>,
    pub writes_all_tables: bool,
    pub written_tables: u64,
    pub writes_gc: bool,
    pub allocs_gc: bool,
    /// Unique sorted direct callee Wasm function indices (imports + defined).
    pub direct_callees: Vec<u32>,
}

/// Borrowed view of [`FnOwnEffects`] supporting zero-allocation CSR cache pools.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FnOwnEffectsRef<'a> {
    pub writes_mem: bool,
    pub grows_mem: bool,
    pub writes_all_globals: bool,
    pub written_globals: &'a [u64],
    pub writes_all_tables: bool,
    pub written_tables: u64,
    pub writes_gc: bool,
    pub allocs_gc: bool,
    pub direct_callees: &'a [u32],
}

impl FnOwnEffects {
    #[inline]
    pub fn as_ref(&self) -> FnOwnEffectsRef<'_> {
        FnOwnEffectsRef {
            writes_mem: self.writes_mem,
            grows_mem: self.grows_mem,
            writes_all_globals: self.writes_all_globals,
            written_globals: &self.written_globals,
            writes_all_tables: self.writes_all_tables,
            written_tables: self.written_tables,
            writes_gc: self.writes_gc,
            allocs_gc: self.allocs_gc,
            direct_callees: &self.direct_callees,
        }
    }
}

pub fn try_compute_fn_own_effects(
    ir: &IrFunc,
    module: &X64Module,
    n_total: usize,
) -> Option<FnOwnEffects> {
    try_compute_fn_own_effects_and_ctx(ir, module, n_total, false).map(|(eff, _)| eff)
}

/// Computes [`FnOwnEffects`] and, when `want_ctx` is true, Store context-switch inputs
/// (`(ctx_local_flags, tail_callees)`) in a single IR scan.
pub fn try_compute_fn_own_effects_and_ctx(
    ir: &IrFunc,
    module: &X64Module,
    n_total: usize,
    want_ctx: bool,
) -> Option<(FnOwnEffects, (u8, Vec<u32>))> {
    let global_words = module.globals.len().div_ceil(64);
    let any_mem_can_grow = module.fixed32.is_none() || !module.extra_memories.is_empty();
    let mut writes_mem = false;
    let mut grows_mem = false;
    let mut writes_all_globals = false;
    let mut written_globals = Vec::new();
    written_globals.try_reserve_exact(global_words).ok()?;
    written_globals.resize(global_words, 0u64);
    let mut writes_all_tables = false;
    let mut written_tables = 0u64;
    let mut writes_gc = false;
    let mut allocs_gc = false;
    let mut direct_callees: Vec<u32> = Vec::new();
    let mut ctx_local_flags = 0u8;
    let mut tail_callees: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::Store { .. }
                | Op::StoreScaled { .. }
                | Op::StoreMem { .. }
                | Op::V128StoreLane { .. }
                | Op::V128StoreLaneMem { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemInit { .. }
                | Op::MemCopyConst { .. }
                | Op::MemFillConst { .. }
                | Op::MemByteBlur3Div { .. }
                | Op::AtomicFence
                | Op::AtomicLoad { .. }
                | Op::AtomicStore { .. }
                | Op::AtomicRmw { .. }
                | Op::AtomicCmpxchg { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. }
                | Op::F64x4BinMem { .. }
                | Op::SlpWideChain { .. }
                | Op::F64AxpyLoop { .. }
                | Op::VecElemLoop { .. } => writes_mem = true,
                Op::MemGrow(_) | Op::MemGrowIdx { .. } => {
                    writes_mem = true;
                    grows_mem = any_mem_can_grow;
                }
                Op::GlobalSet(g, _) => {
                    let gi = g as usize;
                    if (gi >> 6) < global_words {
                        written_globals[gi >> 6] |= 1u64 << (gi & 63);
                    }
                }
                Op::TableSet { table, .. }
                | Op::TableInit { table, .. }
                | Op::TableCopy {
                    dst_table: table, ..
                }
                | Op::TableGrow { table, .. }
                | Op::TableFill { table, .. } => {
                    if table < 64 {
                        written_tables |= 1u64 << table;
                    } else {
                        writes_all_tables = true;
                    }
                }
                Op::StructSet { .. }
                | Op::ArraySet { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. } => {
                    writes_gc = true;
                }
                Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::AnyConvertExtern(_)
                | Op::ExnAlloc { .. } => {
                    allocs_gc = true;
                }
                Op::CallIndirect { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. } => {
                    writes_mem = true;
                    grows_mem = any_mem_can_grow;
                    writes_all_globals = true;
                    writes_all_tables = true;
                    writes_gc = true;
                    allocs_gc = true;
                    if want_ctx {
                        ctx_local_flags |= 2;
                    }
                }
                Op::Call { func, .. } if (func as usize) < n_total => {
                    if direct_callees.len() == direct_callees.capacity() {
                        direct_callees.try_reserve(1).ok()?;
                    }
                    direct_callees.push(func);
                }
                _ => {}
            }
        }
        match bb.term {
            Term::ReturnCall { func, .. } if (func as usize) < n_total => {
                if direct_callees.len() == direct_callees.capacity() {
                    direct_callees.try_reserve(1).ok()?;
                }
                direct_callees.push(func);
                if want_ctx {
                    if tail_callees.len() == tail_callees.capacity() {
                        tail_callees.try_reserve(1).ok()?;
                    }
                    tail_callees.push(func);
                }
            }
            Term::CallCatch { func, .. } if (func as usize) < n_total => {
                if direct_callees.len() == direct_callees.capacity() {
                    direct_callees.try_reserve(1).ok()?;
                }
                direct_callees.push(func);
            }
            Term::ReturnCallIndirect { .. } => {
                writes_mem = true;
                grows_mem = any_mem_can_grow;
                writes_all_globals = true;
                writes_all_tables = true;
                writes_gc = true;
                allocs_gc = true;
                if want_ctx {
                    ctx_local_flags |= 3;
                }
            }
            Term::CallIndirectCatch { .. } => {
                writes_mem = true;
                grows_mem = any_mem_can_grow;
                writes_all_globals = true;
                writes_all_tables = true;
                writes_gc = true;
                allocs_gc = true;
                if want_ctx {
                    ctx_local_flags |= 2;
                }
            }
            _ => {}
        }
    }
    crate::x64::sort::sort_u32(&mut direct_callees);
    direct_callees.dedup();
    if want_ctx && tail_callees.len() > 1 {
        crate::x64::sort::sort_u32(&mut tail_callees);
        tail_callees.dedup();
    }
    Some((
        FnOwnEffects {
            writes_mem,
            grows_mem,
            writes_all_globals,
            written_globals,
            writes_all_tables,
            written_tables,
            writes_gc,
            allocs_gc,
            direct_callees,
        },
        (ctx_local_flags, tail_callees),
    ))
}

pub struct ModuleEffects {
    pub writes_mem: Vec<bool>,
    pub grows_mem: Vec<bool>,
    pub writes_all_globals: Vec<bool>,
    /// Flat row-major bitset of length `n_total * global_words`.
    pub written_globals: Vec<u64>,
    pub global_words: usize,
    pub writes_all_tables: Vec<bool>,
    pub written_tables: Vec<u64>,
    pub writes_gc: Vec<bool>,
    pub allocs_gc: Vec<bool>,
}

impl ModuleEffects {
    #[inline]
    pub fn written_globals_slice(&self, fi: usize) -> &[u64] {
        let base = fi * self.global_words;
        &self.written_globals[base..base + self.global_words]
    }
}

/// Fallibly computes transitive `ModuleEffects` directly from per-function `FnOwnEffects`
/// summaries, returning `Ok(None)` on allocation failure so optional cache work can fall back cleanly.
pub fn try_compute_module_effects_from_summaries(
    summaries: &[FnOwnEffects],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Option<ModuleEffects>> {
    try_compute_module_effects_from_lookup(
        summaries.len(),
        |i| summaries[i].as_ref(),
        None,
        module,
        budget,
    )
}

/// Zero-clone, optionally topologically-ordered `ModuleEffects` computation.
pub fn try_compute_module_effects_from_lookup<'a, F>(
    n_defs: usize,
    get: F,
    topo_bottom_up: Option<&[usize]>,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Option<ModuleEffects>>
where
    F: Fn(usize) -> FnOwnEffectsRef<'a>,
{
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    let n_imports = module.imports.len();
    let n_total = n_imports + n_defs;
    let global_words = module.globals.len().div_ceil(64);
    let any_mem_can_grow = module.fixed32.is_none() || !module.extra_memories.is_empty();
    let flat_gw_len = n_total.checked_mul(global_words);

    let alloc_res = (|| -> Option<_> {
        let gw_len = flat_gw_len?;
        let mut writes_mem = Vec::new();
        writes_mem.try_reserve_exact(n_total).ok()?;
        writes_mem.resize(n_total, false);
        let mut grows_mem = Vec::new();
        grows_mem.try_reserve_exact(n_total).ok()?;
        grows_mem.resize(n_total, false);
        let mut writes_all_globals = Vec::new();
        writes_all_globals.try_reserve_exact(n_total).ok()?;
        writes_all_globals.resize(n_total, false);
        let mut written_globals = Vec::new();
        written_globals.try_reserve_exact(gw_len).ok()?;
        written_globals.resize(gw_len, 0u64);
        let mut writes_all_tables = Vec::new();
        writes_all_tables.try_reserve_exact(n_total).ok()?;
        writes_all_tables.resize(n_total, false);
        let mut written_tables = Vec::new();
        written_tables.try_reserve_exact(n_total).ok()?;
        written_tables.resize(n_total, 0u64);
        let mut writes_gc = Vec::new();
        writes_gc.try_reserve_exact(n_total).ok()?;
        writes_gc.resize(n_total, false);
        let mut allocs_gc = Vec::new();
        allocs_gc.try_reserve_exact(n_total).ok()?;
        allocs_gc.resize(n_total, false);
        Some((
            writes_mem,
            grows_mem,
            writes_all_globals,
            written_globals,
            writes_all_tables,
            written_tables,
            writes_gc,
            allocs_gc,
        ))
    })();
    let Some((
        mut writes_mem,
        mut grows_mem,
        mut writes_all_globals,
        mut written_globals,
        mut writes_all_tables,
        mut written_tables,
        mut writes_gc,
        mut allocs_gc,
    )) = alloc_res
    else {
        return Ok(None);
    };

    for fi in 0..n_imports {
        writes_mem[fi] = true;
        grows_mem[fi] = any_mem_can_grow;
        writes_all_globals[fi] = true;
        writes_all_tables[fi] = true;
        writes_gc[fi] = true;
        allocs_gc[fi] = true;
    }
    for bi in 0..n_defs {
        let s = get(bi);
        let fi = n_imports + bi;
        writes_mem[fi] = s.writes_mem;
        grows_mem[fi] = s.grows_mem;
        writes_all_globals[fi] = s.writes_all_globals;
        let base = fi * global_words;
        for w in 0..global_words {
            written_globals[base + w] = s.written_globals.get(w).copied().unwrap_or(0);
        }
        writes_all_tables[fi] = s.writes_all_tables;
        written_tables[fi] = s.written_tables;
        writes_gc[fi] = s.writes_gc;
        allocs_gc[fi] = s.allocs_gc;
    }

    let mut changed = true;
    let mut fix_steps = 0usize;
    while changed {
        changed = false;
        let step_fn = |bi: usize,
                       changed: &mut bool,
                       fix_steps: &mut usize,
                       writes_mem: &mut [bool],
                       grows_mem: &mut [bool],
                       writes_all_globals: &mut [bool],
                       written_globals: &mut [u64],
                       writes_all_tables: &mut [bool],
                       written_tables: &mut [u64],
                       writes_gc: &mut [bool],
                       allocs_gc: &mut [bool]|
         -> Res<()> {
            let s = get(bi);
            let fi = n_imports + bi;
            for &c_u32 in s.direct_callees {
                let c = c_u32 as usize;
                *fix_steps = fix_steps.saturating_add(global_words.max(1));
                if let Some(bg) = budget
                    && *fix_steps >= 4096
                {
                    *fix_steps = 0;
                    bg.check_deadline()?;
                }
                if writes_mem[c] && !writes_mem[fi] {
                    writes_mem[fi] = true;
                    *changed = true;
                }
                if grows_mem[c] && !grows_mem[fi] {
                    grows_mem[fi] = true;
                    *changed = true;
                }
                if writes_all_globals[c] && !writes_all_globals[fi] {
                    writes_all_globals[fi] = true;
                    *changed = true;
                } else if !writes_all_globals[fi] && c != fi && global_words > 0 {
                    if global_words == 1 {
                        let old = written_globals[fi];
                        let nv = old | written_globals[c];
                        if nv != old {
                            written_globals[fi] = nv;
                            *changed = true;
                        }
                    } else {
                        let dst_base = fi * global_words;
                        let src_base = c * global_words;
                        for w in 0..global_words {
                            let old = written_globals[dst_base + w];
                            let nv = old | written_globals[src_base + w];
                            if nv != old {
                                written_globals[dst_base + w] = nv;
                                *changed = true;
                            }
                        }
                    }
                }
                if writes_all_tables[c] && !writes_all_tables[fi] {
                    writes_all_tables[fi] = true;
                    *changed = true;
                } else if !writes_all_tables[fi] {
                    let old = written_tables[fi];
                    let nv = old | written_tables[c];
                    if nv != old {
                        written_tables[fi] = nv;
                        *changed = true;
                    }
                }
                if writes_gc[c] && !writes_gc[fi] {
                    writes_gc[fi] = true;
                    *changed = true;
                }
                if allocs_gc[c] && !allocs_gc[fi] {
                    allocs_gc[fi] = true;
                    *changed = true;
                }
            }
            Ok(())
        };
        if let Some(order) = topo_bottom_up {
            for &bi in order {
                step_fn(
                    bi,
                    &mut changed,
                    &mut fix_steps,
                    &mut writes_mem,
                    &mut grows_mem,
                    &mut writes_all_globals,
                    &mut written_globals,
                    &mut writes_all_tables,
                    &mut written_tables,
                    &mut writes_gc,
                    &mut allocs_gc,
                )?;
            }
        } else {
            for bi in 0..n_defs {
                step_fn(
                    bi,
                    &mut changed,
                    &mut fix_steps,
                    &mut writes_mem,
                    &mut grows_mem,
                    &mut writes_all_globals,
                    &mut written_globals,
                    &mut writes_all_tables,
                    &mut written_tables,
                    &mut writes_gc,
                    &mut allocs_gc,
                )?;
            }
        }
    }

    Ok(Some(ModuleEffects {
        writes_mem,
        grows_mem,
        writes_all_globals,
        written_globals,
        global_words,
        writes_all_tables,
        written_tables,
        writes_gc,
        allocs_gc,
    }))
}

/// Computes exact transitive `ModuleEffects` restricted strictly to the call-graph cone reachable
/// from `roots` (defined-function indices `0..n_defs`). Every function `fi` in the cone receives
/// bit-identical effects to full-module `try_compute_module_effects_from_lookup`, enabling fast
/// incremental rebuilds when `own_effects` did not change.
pub fn try_compute_module_effects_subset_from_lookup<'a, F>(
    n_defs: usize,
    roots: &[usize],
    get: F,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Option<ModuleEffects>>
where
    F: Fn(usize) -> FnOwnEffectsRef<'a>,
{
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    let n_imports = module.imports.len();
    let n_total = n_imports + n_defs;
    let global_words = module.globals.len().div_ceil(64);
    let any_mem_can_grow = module.fixed32.is_none() || !module.extra_memories.is_empty();
    let flat_gw_len = n_total.checked_mul(global_words);

    let alloc_res = (|| -> Option<_> {
        let gw_len = flat_gw_len?;
        let mut writes_mem = Vec::new();
        writes_mem.try_reserve_exact(n_total).ok()?;
        writes_mem.resize(n_total, false);
        let mut grows_mem = Vec::new();
        grows_mem.try_reserve_exact(n_total).ok()?;
        grows_mem.resize(n_total, false);
        let mut writes_all_globals = Vec::new();
        writes_all_globals.try_reserve_exact(n_total).ok()?;
        writes_all_globals.resize(n_total, false);
        let mut written_globals = Vec::new();
        written_globals.try_reserve_exact(gw_len).ok()?;
        written_globals.resize(gw_len, 0u64);
        let mut writes_all_tables = Vec::new();
        writes_all_tables.try_reserve_exact(n_total).ok()?;
        writes_all_tables.resize(n_total, false);
        let mut written_tables = Vec::new();
        written_tables.try_reserve_exact(n_total).ok()?;
        written_tables.resize(n_total, 0u64);
        let mut writes_gc = Vec::new();
        writes_gc.try_reserve_exact(n_total).ok()?;
        writes_gc.resize(n_total, false);
        let mut allocs_gc = Vec::new();
        allocs_gc.try_reserve_exact(n_total).ok()?;
        allocs_gc.resize(n_total, false);
        let mut in_cone = Vec::new();
        in_cone.try_reserve_exact(n_defs).ok()?;
        in_cone.resize(n_defs, false);
        let mut cone = Vec::new();
        cone.try_reserve(roots.len().min(n_defs)).ok()?;
        Some((
            writes_mem,
            grows_mem,
            writes_all_globals,
            written_globals,
            writes_all_tables,
            written_tables,
            writes_gc,
            allocs_gc,
            in_cone,
            cone,
        ))
    })();
    let Some((
        mut writes_mem,
        mut grows_mem,
        mut writes_all_globals,
        mut written_globals,
        mut writes_all_tables,
        mut written_tables,
        mut writes_gc,
        mut allocs_gc,
        mut in_cone,
        mut cone,
    )) = alloc_res
    else {
        return Ok(None);
    };

    for &bi in roots {
        if bi < n_defs && !in_cone[bi] {
            in_cone[bi] = true;
            if cone.len() == cone.capacity() && cone.try_reserve(16).is_err() {
                return Ok(None);
            }
            cone.push(bi);
        }
    }
    let mut head = 0usize;
    while head < cone.len() {
        let bi = cone[head];
        head += 1;
        for &c_u32 in get(bi).direct_callees {
            let c = c_u32 as usize;
            if c >= n_imports {
                let cb = c - n_imports;
                if cb < n_defs && !in_cone[cb] {
                    in_cone[cb] = true;
                    if cone.len() == cone.capacity() && cone.try_reserve(32).is_err() {
                        return Ok(None);
                    }
                    cone.push(cb);
                }
            }
        }
    }

    for fi in 0..n_imports {
        writes_mem[fi] = true;
        grows_mem[fi] = any_mem_can_grow;
        writes_all_globals[fi] = true;
        writes_all_tables[fi] = true;
        writes_gc[fi] = true;
        allocs_gc[fi] = true;
    }
    for &bi in &cone {
        let s = get(bi);
        let fi = n_imports + bi;
        writes_mem[fi] = s.writes_mem;
        grows_mem[fi] = s.grows_mem;
        writes_all_globals[fi] = s.writes_all_globals;
        let base = fi * global_words;
        for w in 0..global_words {
            written_globals[base + w] = s.written_globals.get(w).copied().unwrap_or(0);
        }
        writes_all_tables[fi] = s.writes_all_tables;
        written_tables[fi] = s.written_tables;
        writes_gc[fi] = s.writes_gc;
        allocs_gc[fi] = s.allocs_gc;
    }

    let mut changed = true;
    let mut fix_steps = 0usize;
    while changed {
        changed = false;
        for &bi in cone.iter().rev() {
            let s = get(bi);
            let fi = n_imports + bi;
            for &c_u32 in s.direct_callees {
                let c = c_u32 as usize;
                fix_steps = fix_steps.saturating_add(global_words.max(1));
                if let Some(bg) = budget
                    && fix_steps >= 4096
                {
                    fix_steps = 0;
                    bg.check_deadline()?;
                }
                if writes_mem[c] && !writes_mem[fi] {
                    writes_mem[fi] = true;
                    changed = true;
                }
                if grows_mem[c] && !grows_mem[fi] {
                    grows_mem[fi] = true;
                    changed = true;
                }
                if writes_all_globals[c] && !writes_all_globals[fi] {
                    writes_all_globals[fi] = true;
                    changed = true;
                } else if !writes_all_globals[fi] && c != fi && global_words > 0 {
                    if global_words == 1 {
                        let old = written_globals[fi];
                        let nv = old | written_globals[c];
                        if nv != old {
                            written_globals[fi] = nv;
                            changed = true;
                        }
                    } else {
                        let dst_base = fi * global_words;
                        let src_base = c * global_words;
                        for w in 0..global_words {
                            let old = written_globals[dst_base + w];
                            let nv = old | written_globals[src_base + w];
                            if nv != old {
                                written_globals[dst_base + w] = nv;
                                changed = true;
                            }
                        }
                    }
                }
                if writes_all_tables[c] && !writes_all_tables[fi] {
                    writes_all_tables[fi] = true;
                    changed = true;
                } else if !writes_all_tables[fi] {
                    let old = written_tables[fi];
                    let nv = old | written_tables[c];
                    if nv != old {
                        written_tables[fi] = nv;
                        changed = true;
                    }
                }
                if writes_gc[c] && !writes_gc[fi] {
                    writes_gc[fi] = true;
                    changed = true;
                }
                if allocs_gc[c] && !allocs_gc[fi] {
                    allocs_gc[fi] = true;
                    changed = true;
                }
            }
        }
    }

    Ok(Some(ModuleEffects {
        writes_mem,
        grows_mem,
        writes_all_globals,
        written_globals,
        global_words,
        writes_all_tables,
        written_tables,
        writes_gc,
        allocs_gc,
    }))
}

/// Computes transitive `ModuleEffects` directly from per-function `FnOwnEffects` summaries.
pub fn compute_module_effects_from_summaries(
    summaries: &[FnOwnEffects],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<ModuleEffects> {
    try_compute_module_effects_from_summaries(summaries, module, budget)?
        .ok_or_else(|| "x64: out of memory allocating module effects".to_string())
}

pub fn compute_module_effects(
    irs: &[IrFunc],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<ModuleEffects> {
    let n_total = module.imports.len() + irs.len();
    let mut summaries = Vec::new();
    summaries
        .try_reserve_exact(irs.len())
        .map_err(|_| "x64: out of memory allocating function effect summaries".to_string())?;
    for ir in irs {
        let s = try_compute_fn_own_effects(ir, module, n_total)
            .ok_or_else(|| "x64: out of memory allocating function effect summary".to_string())?;
        summaries.push(s);
    }
    compute_module_effects_from_summaries(&summaries, module, budget)
}

// ============================================================================
// 6. Strictly Coupled 2-Phase Stack-Check Elision (8a) -> Direct-Call Trap-Check Elision (8b)
// ============================================================================

const ELIDE_MAX_SUBTREE_STACK_BYTES: i32 = 8192;
const PURE_HELPER_STACK_BYTES: i32 = 64;

fn op_may_trap_locally(op: &Op) -> bool {
    match *op {
        Op::Avx2ByteMask32 {
            combine,
            checked_a,
            checked_b,
            ..
        } => !checked_a || (combine != ByteMaskCombine::None && !checked_b),
        Op::I32Bin(bop, _, _) | Op::I64Bin(bop, _, _) => {
            matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            )
        }
        Op::I32BinImm(bop, _, imm) | Op::I64BinImm(bop, _, imm) => {
            matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            ) && (imm == 0 || (bop == IntBinOp::DivS && imm == -1))
        }
        Op::Trunc(t, _) => t.can_trap(),
        Op::Load { checked: false, .. }
        | Op::Store { checked: false, .. }
        | Op::V128LoadLane { checked: false, .. }
        | Op::V128StoreLane { checked: false, .. }
        | Op::LoadMem { .. }
        | Op::StoreMem { .. }
        | Op::V128LoadLaneMem { .. }
        | Op::V128StoreLaneMem { .. }
        | Op::BoundsCheck { .. }
        | Op::TableGet { .. }
        | Op::TableSet { .. }
        | Op::MemCopy { .. }
        | Op::MemFill { .. }
        | Op::MemCopyIdx { .. }
        | Op::MemFillIdx { .. }
        | Op::MemInit { .. }
        | Op::TableInit { .. }
        | Op::TableCopy { .. }
        | Op::TableFill { .. }
        | Op::MemCopyConst {
            dst_checked: false, ..
        }
        | Op::MemCopyConst {
            src_checked: false, ..
        }
        | Op::MemFillConst { checked: false, .. }
        | Op::CallIndirect { .. }
        | Op::ExnAlloc { .. }
        | Op::I31GetS(_)
        | Op::I31GetU(_)
        | Op::AnyConvertExtern(_)
        | Op::StructNew { .. }
        | Op::StructNewDefault(_)
        | Op::StructNewDesc { .. }
        | Op::StructNewDefaultDesc { .. }
        | Op::RefGetDesc { .. }
        | Op::StructGet { .. }
        | Op::StructSet { .. }
        | Op::ArrayNew { .. }
        | Op::ArrayNewDefault { .. }
        | Op::ArrayNewFixed { .. }
        | Op::ArrayNewData { .. }
        | Op::ArrayNewElem { .. }
        | Op::ArrayGet { .. }
        | Op::ArraySet { .. }
        | Op::ArrayLen(_)
        | Op::ArrayFill { .. }
        | Op::ArrayCopy { .. }
        | Op::ArrayInitData { .. }
        | Op::ArrayInitElem { .. }
        | Op::RefCast { .. }
        | Op::RefTestDescEq { .. }
        | Op::RefCastDescEq { .. }
        | Op::AtomicLoad { .. }
        | Op::AtomicStore { .. }
        | Op::AtomicRmw { .. }
        | Op::AtomicCmpxchg { .. }
        | Op::AtomicWait { .. }
        | Op::AtomicNotify { .. }
        | Op::ContNew { .. }
        | Op::ContBind { .. }
        | Op::ContSuspend { .. }
        | Op::ContSwitch { .. }
        | Op::ContResume { .. }
        | Op::Trap(_) => true,
        _ => false,
    }
}

/// Per-function post-opt/post-regalloc input to Step 8a/8b stack & trap-check elision.
#[derive(Clone, PartialEq, Eq)]
pub struct FnElideInput {
    pub own_stack_bytes: i32,
    pub local_may_trap: bool,
    pub calls_import_or_indirect: bool,
    pub max_helper_bytes: i32,
    /// Unique sorted direct defined callee indices `callee_bi` (`0..n_defs`).
    pub direct_def_callees: Vec<u32>,
}

/// Borrowed view of [`FnElideInput`] supporting zero-allocation CSR cache pools.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FnElideInputRef<'a> {
    pub own_stack_bytes: i32,
    pub local_may_trap: bool,
    pub calls_import_or_indirect: bool,
    pub max_helper_bytes: i32,
    pub direct_def_callees: &'a [u32],
}

impl FnElideInput {
    #[inline]
    pub fn as_ref(&self) -> FnElideInputRef<'_> {
        FnElideInputRef {
            own_stack_bytes: self.own_stack_bytes,
            local_may_trap: self.local_may_trap,
            calls_import_or_indirect: self.calls_import_or_indirect,
            max_helper_bytes: self.max_helper_bytes,
            direct_def_callees: &self.direct_def_callees,
        }
    }
}

pub fn try_compute_fn_elide_input(
    ir: &IrFunc,
    alloc: &AllocResult,
    n_imports: usize,
    n_defs: usize,
) -> Option<FnElideInput> {
    let own_stack_bytes = alloc
        .frame_size
        .saturating_add((alloc.used_callee_gp.len() as i32) * 8)
        .saturating_add(8);
    let mut local_may_trap = false;
    let mut calls_import_or_indirect = false;
    let mut max_helper_bytes = 0i32;
    let mut direct_def_callees: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        match bb.term {
            Term::Unreachable | Term::ThrowActive => {
                local_may_trap = true;
            }
            Term::ReturnCall { func, .. } | Term::CallCatch { func, .. } => {
                if matches!(bb.term, Term::CallCatch { .. }) {
                    local_may_trap = true;
                }
                let f = func as usize;
                if f < n_imports {
                    calls_import_or_indirect = true;
                    local_may_trap = true;
                } else if f - n_imports < n_defs {
                    if direct_def_callees.len() == direct_def_callees.capacity() {
                        direct_def_callees.try_reserve(1).ok()?;
                    }
                    direct_def_callees.push((f - n_imports) as u32);
                }
            }
            Term::ReturnCallIndirect { .. } | Term::CallIndirectCatch { .. } => {
                calls_import_or_indirect = true;
                local_may_trap = true;
            }
            _ => {}
        }
        for inst in &bb.insts {
            if op_may_trap_locally(&inst.op) {
                local_may_trap = true;
            }
            match inst.op {
                Op::Call { func, .. } => {
                    let f = func as usize;
                    if f < n_imports {
                        calls_import_or_indirect = true;
                    } else if f - n_imports < n_defs {
                        if direct_def_callees.len() == direct_def_callees.capacity() {
                            direct_def_callees.try_reserve(1).ok()?;
                        }
                        direct_def_callees.push((f - n_imports) as u32);
                    }
                }
                Op::CallIndirect { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. } => {
                    calls_import_or_indirect = true;
                }
                Op::Trunc(_, _)
                | Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. } => {
                    max_helper_bytes = max_helper_bytes.max(PURE_HELPER_STACK_BYTES);
                }
                op if op.is_gc_alloc()
                    || matches!(
                        op,
                        Op::ArrayFill { .. }
                            | Op::ArrayCopy { .. }
                            | Op::ArrayInitData { .. }
                            | Op::ArrayInitElem { .. }
                    ) =>
                {
                    calls_import_or_indirect = true;
                }
                _ => {}
            }
        }
    }
    crate::x64::sort::sort_u32(&mut direct_def_callees);
    direct_def_callees.dedup();
    Some(FnElideInput {
        own_stack_bytes,
        local_may_trap,
        calls_import_or_indirect,
        max_helper_bytes,
        direct_def_callees,
    })
}

/// Output of Step 8a/8b stack & trap-check elision across all defined functions.
pub struct ElideOutput {
    pub needs_stack_check: Vec<bool>,
    pub elided_callee_stack_bytes: Vec<i32>,
    pub fn_can_trap: Vec<bool>,
}

/// Fallibly runs Step 8a + Step 8b strictly from per-function `FnElideInput` summaries,
/// returning `Ok(None)` on allocation failure so optional cache work can fall back cleanly.
pub fn try_run_stack_and_trap_elision_from_summaries(
    inputs: &[FnElideInput],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Option<ElideOutput>> {
    try_run_stack_and_trap_elision_from_lookup(inputs.len(), |i| inputs[i].as_ref(), module, budget)
}

/// Zero-clone Step 8a + Step 8b stack & trap elision from indexed `FnElideInputRef` lookup.
pub fn try_run_stack_and_trap_elision_from_lookup<'a, F>(
    n_defs: usize,
    get: F,
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Option<ElideOutput>>
where
    F: Fn(usize) -> FnElideInputRef<'a>,
{
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    let n_imports = module.imports.len();
    let n_total = n_imports + n_defs;

    let setup = (|| -> Option<_> {
        let (in_cycle, topo_bottom_up) =
            try_call_graph_sccs_from_u32_lookup(n_defs, |bi| get(bi).direct_def_callees)?;
        let mut cannot_elide = Vec::new();
        cannot_elide.try_reserve_exact(n_defs).ok()?;
        cannot_elide.resize(n_defs, false);
        let mut elided = Vec::new();
        elided.try_reserve_exact(n_defs).ok()?;
        elided.resize(n_defs, false);
        let mut subtree_bytes = Vec::new();
        subtree_bytes.try_reserve_exact(n_defs).ok()?;
        subtree_bytes.resize(n_defs, 0i32);
        let mut needs_stack_check = Vec::new();
        needs_stack_check.try_reserve_exact(n_defs).ok()?;
        needs_stack_check.resize(n_defs, true);
        let mut elided_callee_stack_bytes = Vec::new();
        elided_callee_stack_bytes.try_reserve_exact(n_defs).ok()?;
        elided_callee_stack_bytes.resize(n_defs, 0i32);
        let mut fn_can_trap = Vec::new();
        fn_can_trap.try_reserve_exact(n_total).ok()?;
        fn_can_trap.resize(n_total, true);
        Some((
            in_cycle,
            topo_bottom_up,
            cannot_elide,
            elided,
            subtree_bytes,
            needs_stack_check,
            elided_callee_stack_bytes,
            fn_can_trap,
        ))
    })();
    let Some((
        in_cycle,
        topo_bottom_up,
        mut cannot_elide,
        mut elided,
        mut subtree_bytes,
        mut needs_stack_check,
        mut elided_callee_stack_bytes,
        mut fn_can_trap,
    )) = setup
    else {
        return Ok(None);
    };

    for &(_, f) in &module.exported_funcs {
        if f >= n_imports && f - n_imports < n_defs {
            cannot_elide[f - n_imports] = true;
        }
    }
    if let Some(st_fi) = module.start {
        let f = st_fi as usize;
        if f >= n_imports && f - n_imports < n_defs {
            cannot_elide[f - n_imports] = true;
        }
    }
    for ci in &module.ci_sigs {
        for &(_, fi) in &ci.targets {
            let f = fi as usize;
            if f >= n_imports && f - n_imports < n_defs {
                cannot_elide[f - n_imports] = true;
            }
        }
    }
    if module.target == crate::x64::module::X64Target::StoreCdylib {
        cannot_elide.fill(true);
    }
    if module.uses_call_ref || module.uses_dyn_ci {
        let mut dyn_or_ref_sigs: Vec<u32> = Vec::new();
        for ci in &module.ci_sigs {
            if ci.is_dynamic || ci.is_call_ref {
                if dyn_or_ref_sigs.len() == dyn_or_ref_sigs.capacity()
                    && dyn_or_ref_sigs.try_reserve(1).is_err()
                {
                    return Ok(None);
                }
                dyn_or_ref_sigs.push(ci.canon_sig);
            }
        }
        crate::x64::sort::sort_u32(&mut dyn_or_ref_sigs);
        dyn_or_ref_sigs.dedup();
        if !dyn_or_ref_sigs.is_empty() {
            for (bi, flag) in cannot_elide.iter_mut().enumerate() {
                if dyn_or_ref_sigs
                    .binary_search(&module.func_canon_sig[n_imports + bi])
                    .is_ok()
                {
                    *flag = true;
                }
            }
        }
    }
    for bi in 0..n_defs {
        let inp = get(bi);
        if in_cycle[bi] || inp.calls_import_or_indirect {
            cannot_elide[bi] = true;
        }
    }

    for &bi in &topo_bottom_up {
        if cannot_elide[bi] {
            continue;
        }
        let inp = get(bi);
        if inp.direct_def_callees.iter().any(|&c| !elided[c as usize]) {
            continue;
        }
        let max_callee = inp
            .direct_def_callees
            .iter()
            .map(|&c| subtree_bytes[c as usize])
            .max()
            .unwrap_or(0)
            .max(inp.max_helper_bytes);
        let total = inp.own_stack_bytes.saturating_add(max_callee);
        if total <= ELIDE_MAX_SUBTREE_STACK_BYTES {
            elided[bi] = true;
            subtree_bytes[bi] = total;
        }
    }

    for bi in 0..n_defs {
        if elided[bi] {
            needs_stack_check[bi] = false;
            elided_callee_stack_bytes[bi] = 0;
        } else {
            needs_stack_check[bi] = true;
            let reserve = get(bi)
                .direct_def_callees
                .iter()
                .filter(|&&c| elided[c as usize])
                .map(|&c| subtree_bytes[c as usize])
                .max()
                .unwrap_or(0);
            elided_callee_stack_bytes[bi] = reserve;
        }
    }

    for (bi, &need_sc) in needs_stack_check.iter().enumerate() {
        let inp = get(bi);
        let fi = n_imports + bi;
        fn_can_trap[fi] = need_sc || inp.local_may_trap || inp.calls_import_or_indirect;
    }
    let mut changed = true;
    let mut fix_steps = 0usize;
    while changed {
        changed = false;
        for &bi in &topo_bottom_up {
            fix_steps += 1;
            if let Some(bg) = budget
                && (fix_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let fi = n_imports + bi;
            if fn_can_trap[fi] {
                continue;
            }
            if get(bi)
                .direct_def_callees
                .iter()
                .any(|&c| fn_can_trap[n_imports + c as usize])
            {
                fn_can_trap[fi] = true;
                changed = true;
            }
        }
    }

    Ok(Some(ElideOutput {
        needs_stack_check,
        elided_callee_stack_bytes,
        fn_can_trap,
    }))
}

/// Runs Step 8a + Step 8b strictly from per-function `FnElideInput` summaries.
pub fn run_stack_and_trap_elision_from_summaries(
    inputs: &[FnElideInput],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<ElideOutput> {
    try_run_stack_and_trap_elision_from_summaries(inputs, module, budget)?
        .ok_or_else(|| "x64: out of memory allocating stack/trap elision buffers".to_string())
}

/// Runs Step 8a (native-frame stack-check elision using final post-regalloc `frame_size`)
/// and strictly after it Step 8b (transitive direct-call trap-check elision).
/// Returns `fn_can_trap: Vec<bool>` indexed by Wasm `func_index` (`0..n_imports + n_defs`).
pub fn run_stack_and_trap_elision(
    irs: &mut [IrFunc],
    allocs: &[AllocResult],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<Vec<bool>> {
    let n_imports = module.imports.len();
    let n_defs = irs.len();
    let mut inputs = Vec::new();
    inputs
        .try_reserve_exact(n_defs)
        .map_err(|_| "x64: out of memory allocating elision summaries".to_string())?;
    for (ir, alloc) in irs.iter().zip(allocs) {
        let inp = try_compute_fn_elide_input(ir, alloc, n_imports, n_defs)
            .ok_or_else(|| "x64: out of memory allocating elision summary".to_string())?;
        inputs.push(inp);
    }
    let out = run_stack_and_trap_elision_from_summaries(&inputs, module, budget)?;
    for (bi, ir) in irs.iter_mut().enumerate() {
        ir.needs_stack_check = out.needs_stack_check[bi];
        ir.elided_callee_stack_bytes = out.elided_callee_stack_bytes[bi];
    }
    Ok(out.fn_can_trap)
}

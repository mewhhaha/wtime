//! Planning and emitting independent chunks of large functions.

use super::abi::{
    CRetAbi, MultiRets, c_fn_call_args, c_fn_params, c_ret_trap, c_ret_type, c_ty_tag, c_type,
    c_zero,
};
use super::arith::c_numeric_arity;
use super::control::{block_type, emit_c_insn};
use super::function::{CEmitter, EmittedFn, Frame, Kind, OutlineCtx, OutlinedChunk};
use super::mem::{match_const_store32_run, try_emit_coalesced_mem_run, uses_memory_length};
use super::{Res, host_range, simd};
use crate::codegen::{BitSet, GLOBAL_LINES_PER_INSTRUCTION, MAX_SOURCE_BYTES, Module};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

pub(super) const OUTLINE_MIN_INSNS: usize = 2_400;
const OUTLINE_CHUNK_TARGET: usize = 1_300;
const OUTLINE_CHUNK_MAX: usize = 2_400;
pub(super) const OUTLINE_MAX_LOCALS: usize = 8_000;

struct OutlinePlan {
    start_pc: usize,
    end_pc: usize,
    outer_frames: Vec<(Kind, Vec<ValType>)>,
}

/// Finds disjoint, loop-free, stack-independent Wasm instruction ranges
/// `[start_pc, end_pc)` suitable for parallel compilation in separate `.c` shards.
/// Supports non-zero baseline operand-stack heights `base_h` whenever no
/// instruction inside `[start_pc, end_pc)` reads or pops any slot `< base_h`.
fn find_outline_chunks(
    module: &Module,
    index: usize,
    code: &[Instruction],
) -> Option<Vec<OutlinePlan>> {
    struct WFrame {
        id: usize,
        kind: Kind,
        height: usize,
        params: usize,
        results: Vec<ValType>,
        unreachable: bool,
        in_else: bool,
    }
    let ty = &module.types[index];
    let mut frames = vec![WFrame {
        id: 0,
        kind: Kind::Function,
        height: 0,
        params: 0,
        results: ty.results.clone(),
        unreachable: false,
        in_else: false,
    }];
    let mut next_id = 1usize;
    let mut stack_len = 0usize;
    let mut dead = 0usize;
    let mut in_loop = 0usize;

    // Lowest operand-stack slot read/popped by `code[pc]` (`usize::MAX` if dead/pure push).
    let mut min_slot_touched = vec![usize::MAX; code.len()];
    // Group cut points by `(frame_id, in_else, stack_len)` -> `(depth, base_h, outer_frames, Vec<pc>)`.
    type CutSeq = (usize, usize, Vec<(Kind, Vec<ValType>)>, Vec<usize>);
    let mut seq_depth: BTreeMap<(usize, bool, usize), CutSeq> = BTreeMap::new();
    let mut effective_total = 0usize;

    let br_arity = |fr: &WFrame| -> usize {
        if fr.kind == Kind::Loop {
            fr.params
        } else {
            fr.results.len()
        }
    };

    let mut pc = 0usize;
    while pc < code.len() {
        let i = &code[pc];
        let op = i.opcode;
        if frames.last().is_some_and(|f| f.unreachable) {
            match op {
                0x02..=0x04 => {
                    dead += 1;
                    pc += 1;
                    continue;
                }
                0x05 if dead > 0 => {
                    pc += 1;
                    continue;
                }
                0x0b if dead > 0 => {
                    dead -= 1;
                    pc += 1;
                    continue;
                }
                0x05 | 0x0b => {}
                _ => {
                    pc += 1;
                    continue;
                }
            }
        }
        // Record cut point BEFORE executing `code[pc]` when loop-free.
        if !frames.last().unwrap().unreachable && in_loop == 0 {
            let cur = frames.last().unwrap();
            let key = (cur.id, cur.in_else, stack_len);
            let entry = seq_depth.entry(key).or_insert_with(|| {
                let snap: Vec<(Kind, Vec<ValType>)> =
                    frames.iter().map(|f| (f.kind, f.results.clone())).collect();
                (frames.len() - 1, stack_len, snap, Vec::new())
            });
            entry.3.push(pc);
        }
        // Skip coalescable constant-store runs as 1 effective instruction (net stack delta 0).
        if !frames.last().unwrap().unreachable
            && let Some((_, _, _, next_pc)) = match_const_store32_run(code, pc)
        {
            for slot in &mut min_slot_touched[pc..next_pc] {
                *slot = stack_len;
            }
            effective_total += 1;
            pc = next_pc;
            continue;
        }
        effective_total += 1;

        match op {
            0x00 => frames.last_mut().unwrap().unreachable = true,
            0x01 => {}
            0x02 | 0x03 => {
                let (params, results) = block_type(module, &i.immediate).ok()?;
                let height = stack_len.checked_sub(params.len())?;
                min_slot_touched[pc] = height;
                let kind = if op == 0x03 {
                    in_loop += 1;
                    Kind::Loop
                } else {
                    Kind::Block
                };
                frames.push(WFrame {
                    id: next_id,
                    kind,
                    height,
                    params: params.len(),
                    results,
                    unreachable: false,
                    in_else: false,
                });
                next_id += 1;
            }
            0x04 => {
                let (params, results) = block_type(module, &i.immediate).ok()?;
                let height = stack_len.checked_sub(params.len() + 1)?;
                min_slot_touched[pc] = height;
                stack_len -= 1;
                frames.push(WFrame {
                    id: next_id,
                    kind: Kind::If,
                    height,
                    params: params.len(),
                    results,
                    unreachable: false,
                    in_else: false,
                });
                next_id += 1;
            }
            0x05 => {
                let f = frames.last_mut()?;
                min_slot_touched[pc] = f.height;
                f.in_else = true;
                f.unreachable = false;
                stack_len = f.height + f.params;
                dead = 0;
            }
            0x0b => {
                let f = frames.pop()?;
                min_slot_touched[pc] = f.height;
                if f.kind == Kind::Loop {
                    in_loop -= 1;
                }
                if f.kind == Kind::Function {
                    break;
                }
                stack_len = f.height + f.results.len();
            }
            0x0c => {
                let Immediate::Index(d) = i.immediate else {
                    return None;
                };
                let at = frames.len().checked_sub(d as usize + 1)?;
                min_slot_touched[pc] = stack_len.checked_sub(br_arity(&frames[at]))?;
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0d => {
                let Immediate::Index(d) = i.immediate else {
                    return None;
                };
                let at = frames.len().checked_sub(d as usize + 1)?;
                stack_len = stack_len.checked_sub(1)?;
                min_slot_touched[pc] = stack_len.checked_sub(br_arity(&frames[at]))?;
            }
            0x0e => {
                let Immediate::BrTable(ref targets, default) = i.immediate else {
                    return None;
                };
                stack_len = stack_len.checked_sub(1)?;
                let mut m = stack_len;
                for &d in targets.iter().chain(std::iter::once(&default)) {
                    let at = frames.len().checked_sub(d as usize + 1)?;
                    m = m.min(stack_len.checked_sub(br_arity(&frames[at]))?);
                }
                min_slot_touched[pc] = m;
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0f => {
                min_slot_touched[pc] = stack_len.checked_sub(frames[0].results.len())?;
                frames.last_mut().unwrap().unreachable = true;
            }
            0x10 => {
                let Immediate::Index(f) = i.immediate else {
                    return None;
                };
                let fty = module.types.get(f as usize)?;
                let base = stack_len.checked_sub(fty.params.len())?;
                min_slot_touched[pc] = base;
                stack_len = base + fty.results.len();
                if module
                    .noreturn_imports
                    .get(f as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    frames.last_mut().unwrap().unreachable = true;
                }
            }
            0x11 => {
                let Immediate::Pair(ti, _) = i.immediate else {
                    return None;
                };
                let fty = module.module_types.get(ti as usize)?;
                let base = stack_len.checked_sub(fty.params.len() + 1)?;
                min_slot_touched[pc] = base;
                stack_len = base + fty.results.len();
            }
            0x1a => {
                stack_len = stack_len.checked_sub(1)?;
                min_slot_touched[pc] = stack_len;
            }
            0x1b | 0x1c => {
                let base = stack_len.checked_sub(3)?;
                min_slot_touched[pc] = base;
                stack_len = base + 1;
            }
            0x20 | 0x23 | 0x3f | 0x41..=0x44 | 0xd0 => {
                min_slot_touched[pc] = stack_len;
                stack_len += 1;
            }
            0x21 | 0x24 => {
                stack_len = stack_len.checked_sub(1)?;
                min_slot_touched[pc] = stack_len;
            }
            0x22 | 0x25 | 0x28..=0x35 | 0x40 | 0xd1 => {
                min_slot_touched[pc] = stack_len.checked_sub(1)?;
            }
            0x26 | 0x36..=0x3e => {
                stack_len = stack_len.checked_sub(2)?;
                min_slot_touched[pc] = stack_len;
            }
            0xfc0a | 0xfc0b => {
                stack_len = stack_len.checked_sub(3)?;
                min_slot_touched[pc] = stack_len;
            }
            _ => {
                let (pops, pushes) = c_numeric_arity(op).or_else(|| simd::stack_effect(op))?;
                let base = stack_len.checked_sub(pops)?;
                min_slot_touched[pc] = base;
                stack_len = base + pushes;
            }
        }
        pc += 1;
    }

    if effective_total < OUTLINE_MIN_INSNS {
        return None;
    }

    // Greedily select disjoint outline intervals outermost-first; track skipped
    // large gaps `[prev, cur)` so huge single loops (which have no deeper cuts)
    // can still be outlined as standalone chunks in a second pass.
    let mut seqs: Vec<CutSeq> = seq_depth.into_values().collect();
    seqs.sort_by_key(|(depth, _, _, pts)| (*depth, pts.first().copied().unwrap_or(usize::MAX)));

    type DeferredGap = (usize, usize, usize, Vec<(Kind, Vec<ValType>)>);
    let mut chosen: Vec<OutlinePlan> = Vec::new();
    let mut deferred_gaps: Vec<DeferredGap> = Vec::new();
    let overlaps = |chosen: &[OutlinePlan], a: usize, b: usize| -> bool {
        chosen.iter().any(|c| a < c.end_pc && c.start_pc < b)
    };
    let stack_safe = |a: usize, b: usize, base_h: usize| -> bool {
        min_slot_touched[a..b].iter().all(|&m| m >= base_h)
    };

    for (_, base_h, snap, pts) in seqs {
        if pts.len() < 2 {
            continue;
        }
        let mut run_start = pts[0];
        let mut prev = pts[0];
        for &cur in &pts[1..] {
            let step = cur - prev;
            let step_safe = stack_safe(prev, cur, base_h);
            if step > OUTLINE_CHUNK_MAX || !step_safe || overlaps(&chosen, prev, cur) {
                if prev > run_start
                    && prev - run_start >= OUTLINE_CHUNK_TARGET / 2
                    && prev - run_start < code.len().saturating_sub(200)
                    && !overlaps(&chosen, run_start, prev)
                    && stack_safe(run_start, prev, base_h)
                {
                    chosen.push(OutlinePlan {
                        start_pc: run_start,
                        end_pc: prev,
                        outer_frames: snap.clone(),
                    });
                }
                if step > OUTLINE_CHUNK_MAX
                    && step < code.len().saturating_sub(200)
                    && step_safe
                    && !overlaps(&chosen, prev, cur)
                {
                    deferred_gaps.push((prev, cur, base_h, snap.clone()));
                }
                run_start = cur;
                prev = cur;
                continue;
            }
            if cur - run_start >= OUTLINE_CHUNK_TARGET {
                let end = if cur - run_start <= OUTLINE_CHUNK_MAX {
                    cur
                } else {
                    prev
                };
                if end > run_start
                    && end - run_start < code.len().saturating_sub(200)
                    && !overlaps(&chosen, run_start, end)
                    && stack_safe(run_start, end, base_h)
                {
                    chosen.push(OutlinePlan {
                        start_pc: run_start,
                        end_pc: end,
                        outer_frames: snap.clone(),
                    });
                    run_start = end;
                } else {
                    run_start = cur;
                }
            }
            prev = cur;
        }
        if prev > run_start
            && prev - run_start >= OUTLINE_CHUNK_TARGET / 2
            && prev - run_start < code.len().saturating_sub(200)
            && !overlaps(&chosen, run_start, prev)
            && stack_safe(run_start, prev, base_h)
        {
            chosen.push(OutlinePlan {
                start_pc: run_start,
                end_pc: prev,
                outer_frames: snap,
            });
        }
    }

    // Second pass: outline any remaining huge un-split single loops/blocks as their own shards.
    for (a, b, base_h, snap) in deferred_gaps {
        if !overlaps(&chosen, a, b) && stack_safe(a, b, base_h) {
            chosen.push(OutlinePlan {
                start_pc: a,
                end_pc: b,
                outer_frames: snap,
            });
        }
    }

    if chosen.len() < 2 {
        return None;
    }
    chosen.sort_by_key(|c| c.start_pc);
    Some(chosen)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_outline_c_function(
    module: &Module,
    multi: &MultiRets,
    index: usize,
    locals: &[ValType],
    code: &[Instruction],
    budget: usize,
) -> Res<Option<EmittedFn>> {
    let Some(plans) = find_outline_chunks(module, index, code) else {
        return Ok(None);
    };
    let n_chunks = plans.len();
    let ty = &module.types[index];
    let fn_abi = multi.lookup(&ty.results);
    let n_params = ty.params.len();
    let n_globals = module.globals.len();
    let fn_reg_globals = module.fn_reg_globals(index);
    let reg_set: BTreeSet<u32> = fn_reg_globals.iter().copied().collect();
    let is_fixed = module.fixed32.is_some();
    let ml_expr: String = match module.fixed32 {
        Some(bytes) => format!("{bytes}ULL"),
        None => "ml".into(),
    };

    // Scan local reads/writes and global writes across each chunk vs parent glue.
    let mut chunk_reads: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); n_chunks];
    let mut chunk_writes: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); n_chunks];
    let mut chunk_may_grow: Vec<bool> = vec![false; n_chunks];
    let mut chunk_reg_writes: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); n_chunks];
    let mut written_reg_globals: BTreeSet<u32> = BTreeSet::new();

    let mut parent_locals: BTreeSet<u32> = (0..n_params as u32).collect();
    let mut chunk_of_pc: Vec<Option<usize>> = vec![None; code.len()];
    for (ci, pl) in plans.iter().enumerate() {
        for slot in &mut chunk_of_pc[pl.start_pc..pl.end_pc] {
            *slot = Some(ci);
        }
    }

    for (pc, i) in code.iter().enumerate() {
        if let Some(ci) = chunk_of_pc[pc] {
            match (i.opcode, &i.immediate) {
                (0x20, Immediate::Index(x)) => {
                    chunk_reads[ci].insert(*x);
                }
                (0x21 | 0x22, Immediate::Index(x)) => {
                    chunk_writes[ci].insert(*x);
                }
                (0x24, Immediate::Index(x))
                    if (*x as usize) < n_globals && module.global_consts[*x as usize].is_none() =>
                {
                    if reg_set.contains(x) {
                        chunk_reg_writes[ci].insert(*x);
                        written_reg_globals.insert(*x);
                    }
                }
                (0x10, Immediate::Index(c))
                    if !module
                        .noreturn_imports
                        .get(*c as usize)
                        .copied()
                        .unwrap_or(false) =>
                {
                    if module
                        .fn_may_grow
                        .get(*c as usize)
                        .copied()
                        .unwrap_or(false)
                    {
                        chunk_may_grow[ci] = true;
                    }
                }
                (0x11, Immediate::Pair(ti, tbl)) => {
                    if let Some(&cid) = module.ci_index.get(&(*tbl, *ti))
                        && module.ci_may_grow[cid]
                    {
                        chunk_may_grow[ci] = true;
                    }
                }
                (0x40, _) if !is_fixed => {
                    chunk_may_grow[ci] = true;
                }
                _ => {}
            }
        } else {
            match (i.opcode, &i.immediate) {
                (0x20..=0x22, Immediate::Index(x)) => {
                    parent_locals.insert(*x);
                }
                (0x24, Immediate::Index(x)) if reg_set.contains(x) => {
                    written_reg_globals.insert(*x);
                }
                _ => {}
            }
        }
    }

    // A local `x` is shared (placed in `F{index}State`) iff it appears in >= 2 regions
    // among `{parent_locals, chunk_0, chunk_1, ...}`.
    let mut region_count = vec![0usize; locals.len()];
    for &x in &parent_locals {
        if let Some(c) = region_count.get_mut(x as usize) {
            *c += 1;
        }
    }
    let mut chunk_touches: Vec<BTreeSet<u32>> = Vec::with_capacity(n_chunks);
    for ci in 0..n_chunks {
        let mut t: BTreeSet<u32> = chunk_reads[ci].union(&chunk_writes[ci]).copied().collect();
        for &x in &t {
            if let Some(c) = region_count.get_mut(x as usize) {
                *c += 1;
            }
        }
        // Keep sorted set.
        t.retain(|&x| (x as usize) < locals.len());
        chunk_touches.push(t);
    }
    let shared_locals: BTreeSet<u32> = region_count
        .iter()
        .enumerate()
        .filter(|&(_, &cnt)| cnt >= 2)
        .map(|(x, _)| x as u32)
        .collect();
    let written_regs_vec: Vec<u32> = fn_reg_globals
        .iter()
        .copied()
        .filter(|g| written_reg_globals.contains(g))
        .collect();
    let param_regs_vec: Vec<u32> = fn_reg_globals
        .iter()
        .copied()
        .filter(|g| !written_reg_globals.contains(g))
        .collect();

    // Emit each chunk as its own standalone helper function `uint32_t f{index}_c{ci}(...)`.
    struct ChunkMeta {
        chunk: OutlinedChunk,
        touch_shared: Vec<u32>,
        write_shared: Vec<u32>,
        write_regs: Vec<u32>,
        outer_exits: BTreeSet<usize>,
        used_return: bool,
    }
    let mut chunk_metas: Vec<ChunkMeta> = Vec::with_capacity(n_chunks);
    let mut all_br_slots: BTreeMap<(usize, &'static str), &'static str> = BTreeMap::new();
    let mut any_used_return = false;

    for (ci, pl) in plans.iter().enumerate() {
        let slice = &code[pl.start_pc..pl.end_pc];
        let touch_shared: Vec<u32> = chunk_touches[ci]
            .iter()
            .copied()
            .filter(|x| shared_locals.contains(x))
            .collect();
        let write_shared: Vec<u32> = chunk_writes[ci]
            .iter()
            .copied()
            .filter(|x| shared_locals.contains(x))
            .collect();
        let private_locals: Vec<u32> = chunk_touches[ci]
            .iter()
            .copied()
            .filter(|x| !shared_locals.contains(x))
            .collect();
        let write_regs: Vec<u32> = written_regs_vec
            .iter()
            .copied()
            .filter(|g| chunk_reg_writes[ci].contains(g))
            .collect();

        // Analyze globals & ml usage inside this chunk slice.
        let mut uses: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
        let mut call_targets: Vec<usize> = Vec::new();
        let mut ci_calls: Vec<usize> = Vec::new();
        let mut sites = 1usize;
        let mut uses_ml = false;
        for i in slice {
            match (i.opcode, &i.immediate) {
                (0x23 | 0x24, Immediate::Index(x))
                    if (*x as usize) < n_globals
                        && module.global_consts[*x as usize].is_none()
                        && !reg_set.contains(x) =>
                {
                    let entry = uses.entry(*x).or_default();
                    if i.opcode == 0x23 {
                        entry.0 += 1;
                    } else {
                        entry.1 += 1;
                    }
                }
                (0x0c..=0x0f, _) => sites += 1,
                (0x10, Immediate::Index(c))
                    if !module
                        .noreturn_imports
                        .get(*c as usize)
                        .copied()
                        .unwrap_or(false) =>
                {
                    sites += 1;
                    call_targets.push(*c as usize);
                }
                (0x11, Immediate::Pair(ti, tbl)) => {
                    sites += 1;
                    if let Some(&cid) = module.ci_index.get(&(*tbl, *ti)) {
                        ci_calls.push(cid);
                    }
                }
                (op, _) if !is_fixed && uses_memory_length(op) => {
                    uses_ml = true;
                }
                _ => {}
            }
        }
        let mut ranked: Vec<(u32, usize, usize)> =
            uses.into_iter().map(|(x, (r, w))| (x, r, w)).collect();
        ranked.sort_by_key(|&(x, r, w)| (std::cmp::Reverse(r + w), x));
        let allowance = GLOBAL_LINES_PER_INSTRUCTION * slice.len() + 64;
        let mut cost = 0;
        let mut cached = reg_set.clone();
        let mut init_cached = Vec::new();
        let mut set = Vec::new();
        let mut globals_reloaded = Vec::new();
        for (x, reads, writes) in ranked {
            let is_set = writes > 0;
            let mutable = module.globals_mutable[x as usize];
            if mutable {
                let mut spill_sites = 0usize;
                let mut reload_sites = 0usize;
                for &c in &call_targets {
                    if is_set && (module.fn_reads[c].contains(x) || module.fn_writes[c].contains(x))
                    {
                        spill_sites += 1;
                    }
                    if module.fn_net_writes[c].contains(x) {
                        reload_sites += 1;
                    }
                }
                for &cid in &ci_calls {
                    if is_set
                        && (module.ci_reads[cid].contains(x) || module.ci_writes[cid].contains(x))
                    {
                        spill_sites += 1;
                    }
                    if module.ci_net_writes[cid].contains(x) {
                        reload_sites += 1;
                    }
                }
                let total_uses = reads + writes;
                if !is_set && reads <= reload_sites + 1 {
                    continue;
                }
                if is_set
                    && spill_sites + reload_sites > total_uses * 2
                    && spill_sites + reload_sites > 2
                {
                    continue;
                }
            }
            let lines = (usize::from(is_set) + usize::from(mutable)) * sites;
            if cost + lines > allowance {
                continue;
            }
            cost += lines;
            cached.insert(x);
            init_cached.push(x);
            if is_set {
                set.push(x);
            }
            if mutable {
                globals_reloaded.push(x);
            }
        }
        init_cached.sort_unstable();
        set.sort_unstable();
        globals_reloaded.sort_unstable();

        let mut loop_written_globals: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
        if !set.is_empty() {
            let mut open_loops: Vec<(usize, usize)> = Vec::new();
            let mut depth = 0usize;
            for (lpc, i) in slice.iter().enumerate() {
                match i.opcode {
                    0x02 | 0x04 => depth += 1,
                    0x03 => {
                        depth += 1;
                        open_loops.push((lpc, depth));
                    }
                    0x0b => {
                        if open_loops.last().is_some_and(|&(_, d)| d == depth) {
                            open_loops.pop();
                        }
                        depth = depth.saturating_sub(1);
                    }
                    0x24 => {
                        if let Immediate::Index(x) = i.immediate
                            && set.binary_search(&x).is_ok()
                        {
                            for &(lp, _) in &open_loops {
                                let v = loop_written_globals.entry(lp).or_default();
                                if !v.contains(&x) {
                                    v.push(x);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let seed_frames: Vec<Frame> = pl
            .outer_frames
            .iter()
            .map(|(kind, res)| Frame {
                kind: *kind,
                label: 0,
                results: res.clone(),
                height: 0,
                unreachable: false,
                result_vars: vec![],
                loop_vars: vec![],
                if_params: vec![],
                has_else: false,
                if_entry_dirty: BitSet::default(),
                end_dirty: BitSet::new(n_globals),
            })
            .collect();
        let outer_count = seed_frames.len();
        let mut ce = CEmitter {
            s: String::with_capacity(slice.len() * 36),
            next: 0,
            ret_abi: CRetAbi::Void,
            stack: Vec::new(),
            deps: Vec::new(),
            frames: seed_frames,
            dead: 0,
            pending: Vec::new(),
            globals_set: set.clone(),
            globals_return_store: set,
            globals_reloaded,
            globals_cached: cached,
            dirty_globals: BitSet::new(n_globals),
            n_globals,
            reg_globals: fn_reg_globals.clone(),
            uses_ml,
            called_funcs: BTreeSet::new(),
            called_cis: BTreeSet::new(),
            scratch_decls: BTreeMap::new(),
            used_oob: false,
            used_table_oob: false,
            used_tr_label: false,
            outline: Some(OutlineCtx {
                outer_count,
                write_shared_locals: write_shared.clone(),
                write_reg_globals: write_regs.clone(),
                parent_ret_abi: fn_abi.clone(),
                outer_exits: BTreeSet::new(),
                used_return: false,
                outer_br_slots: BTreeMap::new(),
            }),
            budget,
            local_bounds: BTreeMap::new(),
            over: false,
        };

        let mut spc = 0usize;
        let mut cstore_id = 0usize;
        let mut coalesced = 0usize;
        while spc < slice.len() {
            if slice[spc].opcode == 0x03 {
                host_range::try_emit(
                    module,
                    multi,
                    locals,
                    &ml_expr,
                    &mut ce,
                    slice,
                    spc,
                    &loop_written_globals,
                )?;
            }
            if ce.frames.last().is_some_and(|f| !f.unreachable)
                && !module.memory64
                && let Some((next_spc, ops)) = try_emit_coalesced_mem_run(
                    &mut ce,
                    slice,
                    spc,
                    locals,
                    &ml_expr,
                    &mut cstore_id,
                )?
            {
                coalesced += ops;
                spc = next_spc;
                continue;
            }
            let i = &slice[spc];
            emit_c_insn(
                module,
                multi,
                locals,
                &ml_expr,
                &mut ce,
                spc,
                i,
                &loop_written_globals,
            )
            .map_err(|err| {
                format!(
                    "function {index} chunk {ci} insn {spc} ({:#x}): {err}",
                    i.opcode
                )
            })?;
            if ce.over {
                return Err(format!(
                    "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                ));
            }
            spc += 1;
        }
        // Normal fallthrough exit at end of chunk.
        if !ce.frames.last().unwrap().unreachable {
            for &x in &write_shared {
                ce.line(&format!("st->l{x} = l{x};"));
            }
            for &g in &write_regs {
                ce.line(&format!("st->gv{g} = gv{g};"));
            }
            ce.store_globals_all_dirty();
            ce.line("return 0u;");
        }

        let oc = ce.outline.take().unwrap();
        any_used_return |= oc.used_return;
        for (k, v) in oc.outer_br_slots {
            all_br_slots.insert(k, v);
        }

        let cname = format!("f{index}_c{ci}");
        let mut p_types = vec!["Ctx *restrict".to_string(), "uint8_t *restrict".to_string()];
        let mut p_named = vec![
            "Ctx *restrict ctx".to_string(),
            "uint8_t *restrict mb".to_string(),
        ];
        for &g in &param_regs_vec {
            let rt = c_type(module.globals[g as usize].0)?;
            p_types.push(rt.to_string());
            p_named.push(format!("{rt} gv{g}"));
        }
        p_types.push(format!("F{index}State *restrict"));
        p_named.push(format!("F{index}State *restrict st"));

        let mut csrc = String::with_capacity(ce.s.len() + 1024);
        let chunk_slots = touch_shared
            .len()
            .saturating_add(private_locals.len())
            .saturating_add(ce.scratch_decls.len());
        let chunk_stub = chunk_slots > 64;
        let chunk_est = (chunk_slots as u64).saturating_mul(16).saturating_add(4096);
        if chunk_stub {
            writeln!(
                csrc,
                "static __attribute__((noinline)) uint32_t {cname}_body({}) {{",
                p_named.join(", ")
            )
            .unwrap();
        } else {
            writeln!(csrc, "uint32_t {cname}({}) {{", p_named.join(", ")).unwrap();
        }
        if uses_ml {
            writeln!(
                csrc,
                "  size_t ml = ctx->mem.len;\n  WT_ASSUME_MEM0_MIN(ml);"
            )
            .unwrap();
        }
        for &ro_m in module.host_ro_mems.keys() {
            writeln!(
                csrc,
                "  const uint8_t *const wt_ro_ptr_{ro_m} = ctx->ro_ptr_{ro_m}; const size_t wt_ro_len_{ro_m} = ctx->ro_len_{ro_m}; (void)wt_ro_ptr_{ro_m}; (void)wt_ro_len_{ro_m};"
            )
            .unwrap();
        }
        for &g in &written_regs_vec {
            let rt = c_type(module.globals[g as usize].0)?;
            writeln!(csrc, "  {rt} gv{g} = st->gv{g};").unwrap();
        }
        for &x in &touch_shared {
            writeln!(csrc, "  {} l{x} = st->l{x};", c_type(locals[x as usize])?).unwrap();
        }
        for &x in &private_locals {
            writeln!(
                csrc,
                "  {} l{x} = {};",
                c_type(locals[x as usize])?,
                c_zero(locals[x as usize])?
            )
            .unwrap();
        }
        for &x in &init_cached {
            let t = module.globals[x as usize].0;
            writeln!(csrc, "  {} gv{x} = ctx->g{x};", c_type(t)?).unwrap();
        }
        for (name, ty_name) in &ce.scratch_decls {
            writeln!(csrc, "  {ty_name} {name};").unwrap();
        }
        csrc.push_str(&ce.s);
        if ce.used_oob {
            csrc.push_str("wt_oob: return (0x100u | TRAP_OOB);\n");
        }
        if ce.used_table_oob {
            csrc.push_str("wt_toob: return (0x100u | TRAP_TABLE_OOB);\n");
        }
        if ce.used_tr_label {
            csrc.push_str("wt_trap: return (0x100u | (uint32_t)wt_tc);\n");
        }
        csrc.push_str("  __builtin_unreachable();\n}\n\n");
        if chunk_stub {
            let mut cargs = vec!["ctx".to_string(), "mb".to_string()];
            for &g in &param_regs_vec {
                cargs.push(format!("gv{g}"));
            }
            cargs.push("st".to_string());
            writeln!(
                csrc,
                "uint32_t {cname}({}) {{\n  uint8_t sp_probe;\n  uintptr_t sp = (uintptr_t)&sp_probe;\n  if (WT_UNLIKELY(sp <= ctx->stack_floor || sp - ctx->stack_floor < {chunk_est}ULL)) return (0x100u | TRAP_CALL_STACK);\n  return {cname}_body({});\n}}\n",
                p_named.join(", "),
                cargs.join(", ")
            )
            .unwrap();
        }

        chunk_metas.push(ChunkMeta {
            chunk: OutlinedChunk {
                name: cname,
                params_sig: p_types.join(", "),
                source: csrc,
                called_funcs: ce.called_funcs,
                called_cis: ce.called_cis,
                insns: slice.len().saturating_sub(coalesced * 3),
            },
            touch_shared,
            write_shared,
            write_regs,
            outer_exits: oc.outer_exits,
            used_return: oc.used_return,
        });
    }

    // Build per-function state header `f{index}_st.h`.
    let hdr_name = format!("f{index}_st.h");
    let mut hdr = format!(
        "#ifndef WT_F{index}_ST_H\n#define WT_F{index}_ST_H\n#include \"types.h\"\n\ntypedef struct F{index}State {{\n"
    );
    for &x in &shared_locals {
        writeln!(hdr, "  {} l{x};", c_type(locals[x as usize])?).unwrap();
    }
    for &g in &written_regs_vec {
        writeln!(hdr, "  {} gv{g};", c_type(module.globals[g as usize].0)?).unwrap();
    }
    if any_used_return && fn_abi != CRetAbi::Void {
        writeln!(hdr, "  {} ret;", c_ret_type(&fn_abi)).unwrap();
    }
    for ((k, tag), cty) in &all_br_slots {
        writeln!(hdr, "  {cty} br_{k}_{tag};").unwrap();
    }
    if shared_locals.is_empty()
        && written_regs_vec.is_empty()
        && !(any_used_return && fn_abi != CRetAbi::Void)
        && all_br_slots.is_empty()
    {
        hdr.push_str("  uint8_t _dummy;\n");
    }
    writeln!(hdr, "}} F{index}State;\n#endif").unwrap();

    // Now emit the compact parent wrapper function `f{index}`, invoking each chunk at `start_pc`.
    let mut uses_ml = false;
    for (pc, i) in code.iter().enumerate() {
        if chunk_of_pc[pc].is_some() {
            continue;
        }
        if !is_fixed && uses_memory_length(i.opcode) {
            uses_ml = true;
        }
    }
    // Keep parent globals uncached except reg_globals (parent only has glue between chunks).
    let mut e = CEmitter {
        s: String::with_capacity(4096),
        next: 0,
        ret_abi: fn_abi.clone(),
        stack: Vec::new(),
        deps: Vec::new(),
        frames: vec![Frame {
            kind: Kind::Function,
            label: 0,
            results: ty.results.clone(),
            height: 0,
            unreachable: false,
            result_vars: vec![],
            loop_vars: vec![],
            if_params: vec![],
            has_else: false,
            if_entry_dirty: BitSet::default(),
            end_dirty: BitSet::default(),
        }],
        dead: 0,
        pending: Vec::new(),
        globals_set: Vec::new(),
        globals_return_store: Vec::new(),
        globals_reloaded: Vec::new(),
        globals_cached: reg_set,
        dirty_globals: BitSet::new(n_globals),
        n_globals,
        reg_globals: fn_reg_globals,
        uses_ml,
        called_funcs: BTreeSet::new(),
        called_cis: BTreeSet::new(),
        scratch_decls: BTreeMap::new(),
        used_oob: false,
        used_table_oob: false,
        used_tr_label: false,
        outline: None,
        local_bounds: BTreeMap::new(),
        budget,
        over: false,
    };
    e.declare("wt_oc", "uint32_t");
    let empty_loops: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    let chunk_by_start: BTreeMap<usize, usize> = plans
        .iter()
        .enumerate()
        .map(|(ci, pl)| (pl.start_pc, ci))
        .collect();

    let mut pc = 0usize;
    let mut parent_insns = 0usize;
    while pc < code.len() {
        if let Some(&ci) = chunk_by_start.get(&pc) {
            let pl = &plans[ci];
            let cm = &chunk_metas[ci];
            e.materialize(|_| true, None)?;
            e.flush_all_dirty_globals();
            for &x in &cm.touch_shared {
                e.line(&format!("st.l{x} = l{x};"));
            }
            for &g in &written_regs_vec {
                e.line(&format!("st.gv{g} = gv{g};"));
            }
            let mut args = vec!["ctx".to_string(), "mb".to_string()];
            for &g in &param_regs_vec {
                args.push(format!("gv{g}"));
            }
            args.push("&st".to_string());
            e.line(&format!("wt_oc = {}({});", cm.chunk.name, args.join(", ")));
            let go_tr = e.trap_code_goto("wt_oc & 0xffu");
            e.line(&format!("if (WT_UNLIKELY(wt_oc >= 0x100u)) {go_tr}"));
            if cm.used_return {
                if fn_abi == CRetAbi::Void {
                    e.line("if (WT_UNLIKELY(wt_oc == 1u)) return 0;");
                } else {
                    e.line("if (WT_UNLIKELY(wt_oc == 1u)) return st.ret;");
                }
            }
            for &x in &cm.write_shared {
                e.line(&format!("l{x} = st.l{x};"));
            }
            for &g in &cm.write_regs {
                e.line(&format!("gv{g} = st.gv{g};"));
            }
            if chunk_may_grow[ci] {
                e.refresh_ml(module);
            }
            if !cm.outer_exits.is_empty() {
                e.line("if (WT_UNLIKELY(wt_oc != 0u)) {");
                e.line("  switch (wt_oc) {");
                for &at in &cm.outer_exits {
                    let lbl = e.frames[at].label;
                    let rvars = e.frames[at].result_vars.clone();
                    let rtys = e.frames[at].results.clone();
                    e.line(&format!("  case {}u: {{", 2 + at));
                    for (k, (rv, &rt)) in rvars.iter().zip(&rtys).enumerate() {
                        e.line(&format!("    {rv} = st.br_{k}_{};", c_ty_tag(rt)));
                    }
                    e.line(&format!("    goto L{lbl}_end;"));
                    e.line("  }");
                }
                e.line("  }");
                e.line("}");
            }
            pc = pl.end_pc;
            continue;
        }
        let i = &code[pc];
        emit_c_insn(module, multi, locals, &ml_expr, &mut e, pc, i, &empty_loops)
            .map_err(|err| format!("function {index} parent insn {pc} ({:#x}): {err}", i.opcode))?;
        if e.over {
            return Err(format!(
                "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
            ));
        }
        if e.frames.is_empty() {
            break;
        }
        parent_insns += 1;
        pc += 1;
    }

    // Declare only locals referenced by parent glue or shared across chunks.
    let mut parent_decl_locals: BTreeSet<u32> = parent_locals;
    parent_decl_locals.extend(shared_locals.iter().copied());

    let mut out = String::with_capacity(e.s.len() + parent_decl_locals.len() * 24 + 512);
    let ret_ty = c_ret_type(&fn_abi);
    let params = c_fn_params(module, index, true)?;
    let extra_est = (parent_decl_locals
        .len()
        .saturating_add(e.scratch_decls.len()) as u64)
        .saturating_mul(16)
        .saturating_add(4096);
    let cold_attr = if module.is_squid_cold(index) {
        "WT_COLD "
    } else {
        ""
    };
    let body_attr = if module.is_squid_cold(index) {
        "WT_COLD"
    } else {
        "__attribute__((noinline))"
    };
    writeln!(
        out,
        "static {body_attr} {ret_ty} f{index}_body({params}) {{"
    )
    .unwrap();
    if uses_ml {
        writeln!(
            out,
            "  size_t ml = ctx->mem.len;\n  WT_ASSUME_MEM0_MIN(ml);"
        )
        .unwrap();
    }
    for &ro_m in module.host_ro_mems.keys() {
        writeln!(
            out,
            "  const uint8_t *const wt_ro_ptr_{ro_m} = ctx->ro_ptr_{ro_m}; const size_t wt_ro_len_{ro_m} = ctx->ro_len_{ro_m}; (void)wt_ro_ptr_{ro_m}; (void)wt_ro_len_{ro_m};"
        )
        .unwrap();
    }
    writeln!(out, "  F{index}State st = {{0}};").unwrap();
    for &x in &parent_decl_locals {
        if (x as usize) >= n_params && (x as usize) < locals.len() {
            let t = locals[x as usize];
            writeln!(out, "  {} l{x} = {};", c_type(t)?, c_zero(t)?).unwrap();
        }
    }
    for (name, ty_name) in &e.scratch_decls {
        writeln!(out, "  {ty_name} {name};").unwrap();
    }
    out.push_str(&e.s);
    if e.used_oob {
        writeln!(out, "wt_oob: return {};", c_ret_trap(&fn_abi, "TRAP_OOB")).unwrap();
    }
    if e.used_table_oob {
        writeln!(
            out,
            "wt_toob: return {};",
            c_ret_trap(&fn_abi, "TRAP_TABLE_OOB")
        )
        .unwrap();
    }
    if e.used_tr_label {
        writeln!(out, "wt_trap: return {};", c_ret_trap(&fn_abi, "wt_tc")).unwrap();
    }
    out.push_str("  __builtin_unreachable();\n}\n\n");
    let st_tr = c_ret_trap(&fn_abi, "TRAP_CALL_STACK");
    let call_args = c_fn_call_args(module, index);
    writeln!(
        out,
        "{cold_attr}{ret_ty} f{index}({params}) {{\n  uint8_t sp_probe;\n  uintptr_t sp = (uintptr_t)&sp_probe;\n  uintptr_t need = (uintptr_t)sizeof(F{index}State) + {extra_est}ULL;\n  if (WT_UNLIKELY(sp <= ctx->stack_floor || sp - ctx->stack_floor < need)) return {st_tr};\n  return f{index}_body({call_args});\n}}\n"
    )
    .unwrap();

    let chunks: Vec<OutlinedChunk> = chunk_metas.into_iter().map(|cm| cm.chunk).collect();
    Ok(Some(EmittedFn {
        index,
        source: out,
        called_funcs: e.called_funcs,
        called_cis: e.called_cis,
        insns: parent_insns,
        n_locals: locals.len(),
        has_loops: module.fn_has_loops[index],
        n_labels: e.next,
        state_header: Some((hdr_name, hdr)),
        chunks,
    }))
}

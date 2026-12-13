mod builder;
mod gc;
mod memory;
mod numeric;
mod simd;

use builder::Builder;

use super::{
    BlockId, BrTableData, CmpBranchKind, CmpOp, ContResumeKind, GcHeapTarget, IrFunc, Op,
    OptIrScratch, Res, Term, Ty, Val, ValRange, ValRefKind, optimize_ir_with_budget_and_scratch,
};
use crate::x64::module::{
    CompileBudget, GcRefFamily, MAX_FRAME_SCAN_WRITES, MAX_IF_SNAPSHOT_ENTRIES, X64ConstVal,
    X64FunctionLimits, X64Module,
};
use crate::x64::{TRAP_INDIRECT_CALL, TRAP_UNREACHABLE};
use wtime_types::{HeapType, ValType};
use wtime_validate::{DecodedModule, Immediate, Instruction};

/// Pre-scanned per-frame modified live locals stored in a single flat CSR pool so structured
/// Wasm lowers cleanly in one pass without per-frame heap allocations.
struct FrameScan {
    /// Dense map `pc -> index in `frame_ranges`` (`u32::MAX` if no frame at `pc`).
    pc_to_slot: Vec<u32>,
    /// Flat contiguous deduplicated live modified locals across all frames.
    locals_pool: Vec<u32>,
    /// Per-frame `(start, end)` index range into `locals_pool`.
    frame_ranges: Vec<(u32, u32)>,
}

impl FrameScan {
    #[inline]
    fn frame_count(&self) -> usize {
        self.frame_ranges.len()
    }

    #[inline]
    fn carried_range(&self, pc: usize) -> (u32, u32) {
        if let Some(&slot) = self.pc_to_slot.get(pc)
            && slot != u32::MAX
        {
            self.frame_ranges[slot as usize]
        } else {
            (0, 0)
        }
    }

    #[inline]
    fn carried_slice(&self, range: (u32, u32)) -> &[u32] {
        &self.locals_pool[range.0 as usize..range.1 as usize]
    }
}

fn scan_frame_locals(
    code: &[Instruction],
    n_locals: usize,
    budget: Option<&CompileBudget>,
) -> Res<FrameScan> {
    // Pass 1: assign dense `frame_id` (0..n_frames) and matching `end_pc` for every
    // `block`/`loop`/`if`/`try_table`. Allocate `pc_to_slot` lazily on the first frame so
    // straight-line functions perform zero heap allocations in one pass.
    let mut pc_to_slot: Vec<u32> = Vec::new();
    let mut frame_open_pc: Vec<usize> = Vec::new();
    let mut frame_end_pc: Vec<usize> = Vec::new();
    let mut stk: Vec<u32> = Vec::new();
    for (pc, insn) in code.iter().enumerate() {
        if let Some(bg) = budget
            && (pc & 4095) == 4095
        {
            bg.check_deadline()?;
        }
        match insn.opcode {
            0x02..=0x04 | 0x1f => {
                if pc_to_slot.is_empty() {
                    pc_to_slot.resize(code.len(), u32::MAX);
                }
                let fid = frame_open_pc.len() as u32;
                pc_to_slot[pc] = fid;
                frame_open_pc.push(pc);
                frame_end_pc.push(0);
                stk.push(fid);
            }
            0x0b => {
                if let Some(fid) = stk.pop() {
                    frame_end_pc[fid as usize] = pc;
                }
            }
            _ => {}
        }
    }
    let n_frames = frame_open_pc.len();
    if n_frames == 0 {
        return Ok(FrameScan {
            pc_to_slot: Vec::new(),
            locals_pool: Vec::new(),
            frame_ranges: Vec::new(),
        });
    }

    let mut open_frames: Vec<(u32, bool)> = Vec::new(); // (frame_id, is_loop)
    let mut open_loops: Vec<u32> = Vec::new();
    let mut write_head: Vec<u32> = vec![u32::MAX; n_frames];
    let mut write_nodes: Vec<(u32, u32)> = Vec::new();
    let mut last_read = vec![0usize; n_locals];
    let mut last_write_pc_plus1 = vec![0usize; n_locals];
    let mut total_marks = 0usize;

    for (pc, insn) in code.iter().enumerate() {
        if let Some(bg) = budget
            && (pc & 4095) == 4095
        {
            bg.check_deadline()?;
        }
        match insn.opcode {
            0x02 | 0x04 | 0x1f => open_frames.push((pc_to_slot[pc], false)),
            0x03 => {
                let fid = pc_to_slot[pc];
                open_frames.push((fid, true));
                open_loops.push(fid);
            }
            0x0b => {
                if let Some((_, is_loop)) = open_frames.pop()
                    && is_loop
                {
                    open_loops.pop();
                }
            }
            0x20 => {
                if let Immediate::Index(x) = insn.immediate {
                    let xu = x as usize;
                    if xu < n_locals {
                        let eff_end = open_loops
                            .first()
                            .map_or(pc, |&outer| frame_end_pc[outer as usize].max(pc));
                        if eff_end > last_read[xu] {
                            last_read[xu] = eff_end;
                        }
                    }
                }
            }
            0x21 | 0x22 => {
                if let Immediate::Index(x) = insn.immediate {
                    total_marks = total_marks.saturating_add(open_frames.len());
                    if total_marks > MAX_FRAME_SCAN_WRITES {
                        return Err(format!(
                            "x64: nested frame local-write scan ({total_marks}) exceeds cap {MAX_FRAME_SCAN_WRITES}"
                        ));
                    }
                    let xu = x as usize;
                    let prev_plus1 = last_write_pc_plus1.get(xu).copied().unwrap_or(0);
                    // Frames on `open_frames` have strictly increasing `frame_open_pc`. Any frame
                    // opened before `prev_plus1` was already open at the previous write of `x`
                    // (strict LIFO nesting), so `x` is already recorded in it and all ancestors.
                    for &(fid, _) in open_frames.iter().rev() {
                        if frame_open_pc[fid as usize] < prev_plus1 {
                            break;
                        }
                        let head = &mut write_head[fid as usize];
                        let node_idx = write_nodes.len() as u32;
                        write_nodes.push((x, *head));
                        *head = node_idx;
                    }
                    if let Some(slot) = last_write_pc_plus1.get_mut(xu) {
                        *slot = pc + 1;
                    }
                }
            }
            _ => {}
        }
    }

    let mut locals_pool: Vec<u32> = Vec::with_capacity(write_nodes.len().min(4096));
    let mut frame_ranges: Vec<(u32, u32)> = Vec::with_capacity(n_frames);
    for fid in 0..n_frames {
        let mut cur = write_head[fid];
        if cur == u32::MAX {
            frame_ranges.push((0, 0));
            continue;
        }
        let fpc = frame_open_pc[fid];
        let is_loop = code[fpc].opcode == 0x03;
        let epc = frame_end_pc[fid];
        let start = locals_pool.len();
        while cur != u32::MAX {
            let (x, next) = write_nodes[cur as usize];
            let lr = last_read[x as usize];
            if if is_loop { lr > fpc } else { lr > epc } {
                locals_pool.push(x);
            }
            cur = next;
        }
        let end = locals_pool.len();
        if end > start {
            if end - start > 1 {
                let slice = &mut locals_pool[start..end];
                crate::x64::sort::sort_u32(slice);
                let mut w = 1usize;
                for r in 1..slice.len() {
                    if slice[r] != slice[w - 1] {
                        slice[w] = slice[r];
                        w += 1;
                    }
                }
                locals_pool.truncate(start + w);
            }
            frame_ranges.push((start as u32, locals_pool.len() as u32));
        } else {
            frame_ranges.push((0, 0));
        }
    }
    Ok(FrameScan {
        pc_to_slot,
        locals_pool,
        frame_ranges,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Function,
    Block,
    Loop,
    If,
    TryTable,
}

struct TryTableState {
    catch_bb: BlockId,
    catches: Vec<(u8, Option<u32>, u32)>,
    entry_locals: Vec<Val>,
}

struct BuildFrame {
    kind: FrameKind,
    height: usize,
    params_len: usize,
    results_len: usize,
    /// Target block for `br`: loop header (for Loop) or merge block (for Block/If/TryTable). Unused for Function.
    target_bb: BlockId,
    /// Range into `FrameScan::locals_pool` of locals carried into `target_bb` as trailing params.
    carried_range: (u32, u32),
    /// For `If`: else block, entry operand values, undo-log mark into `local_undo`, whether `else` was seen.
    else_bb: Option<BlockId>,
    if_entry_params: Vec<Val>,
    if_undo_mark: usize,
    has_else: bool,
    unreachable: bool,
    /// For `TryTable`: catch dispatcher block, source-order catch clauses, and entry locals snapshot.
    try_state: Option<Box<TryTableState>>,
}

enum SmallTys {
    Empty,
    One(Ty),
    Many(Vec<Ty>),
}

impl SmallTys {
    #[inline]
    fn from_val_types(tys: &[ValType]) -> Self {
        match tys {
            [] => Self::Empty,
            [t] => Self::One(Ty::from_val(*t)),
            many => Self::Many(many.iter().map(|&v| Ty::from_val(v)).collect()),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Ty] {
        match self {
            Self::Empty => &[],
            Self::One(t) => std::slice::from_ref(t),
            Self::Many(v) => v.as_slice(),
        }
    }
}

fn block_type_tys(module: &X64Module, imm: &Immediate) -> Res<(SmallTys, SmallTys)> {
    Ok(match imm {
        Immediate::Block(-64) => (SmallTys::Empty, SmallTys::Empty),
        Immediate::Block(-1) => (SmallTys::Empty, SmallTys::One(Ty::I32)),
        Immediate::Block(-2) => (SmallTys::Empty, SmallTys::One(Ty::I64)),
        Immediate::Block(-3) => (SmallTys::Empty, SmallTys::One(Ty::F32)),
        Immediate::Block(-4) => (SmallTys::Empty, SmallTys::One(Ty::F64)),
        Immediate::Block(-5) => (SmallTys::Empty, SmallTys::One(Ty::V128)),
        Immediate::Block(-16)
        | Immediate::Block(-17)
        | Immediate::Block(-24)
        | Immediate::Block(-23)
        | Immediate::Block(-22..=-18)
        | Immediate::Block(-15..=-11) => (SmallTys::Empty, SmallTys::One(Ty::I64)),
        Immediate::BlockType(t) => (SmallTys::Empty, SmallTys::One(Ty::from_val(*t))),
        Immediate::Block(i) if *i >= 0 => {
            let t = module
                .module_types
                .get(*i as usize)
                .ok_or("block type index")?;
            (
                SmallTys::from_val_types(&t.params),
                SmallTys::from_val_types(&t.results),
            )
        }
        _ => return Err("unexpected block type immediate".into()),
    })
}

/// Lowers defined Wasm function `func_index` (`>= module.imports.len()`) into optimized SSA IR.
pub fn lower_wasm_to_ir(
    decoded: &DecodedModule,
    module: &X64Module,
    func_index: usize,
) -> Res<IrFunc> {
    lower_wasm_to_ir_with_budget(decoded, module, func_index, true, None)
}

/// Lowers defined Wasm function `func_index` (`>= module.imports.len()`) into raw unoptimized SSA IR
/// (disabling construction-time constant/algebraic/select/fixed-memsize folding and skipping `optimize_ir`),
/// enabling differential verification of unoptimized vs optimized lowering.
pub fn lower_wasm_to_ir_unopt(
    decoded: &DecodedModule,
    module: &X64Module,
    func_index: usize,
) -> Res<IrFunc> {
    lower_wasm_to_ir_with_budget(decoded, module, func_index, false, None)
}

/// Lowers defined Wasm function `func_index` into SSA IR with cooperative deadline checks and block caps.
pub fn lower_wasm_to_ir_with_budget(
    decoded: &DecodedModule,
    module: &X64Module,
    func_index: usize,
    opt: bool,
    budget: Option<&CompileBudget>,
) -> Res<IrFunc> {
    let mut opt_scratch = OptIrScratch::default();
    lower_wasm_to_ir_with_budget_and_scratch(
        decoded,
        module,
        func_index,
        opt,
        budget,
        &mut opt_scratch,
    )
}

/// Same as `lower_wasm_to_ir_with_budget`, reusing worker-local `OptIrScratch` buffers.
pub fn lower_wasm_to_ir_with_budget_and_scratch(
    decoded: &DecodedModule,
    module: &X64Module,
    func_index: usize,
    opt: bool,
    budget: Option<&CompileBudget>,
    opt_scratch: &mut OptIrScratch,
) -> Res<IrFunc> {
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }
    let body_idx = func_index - module.imports.len();
    lower_body(
        &decoded.code[body_idx],
        module,
        func_index,
        opt,
        budget,
        opt_scratch,
    )
}
/// SSA fallback for a complete function decoded on the current worker.
pub(in crate::x64) fn lower_body(
    body: &wtime_validate::FunctionBody,
    module: &X64Module,
    func_index: usize,
    opt: bool,
    budget: Option<&CompileBudget>,
    opt_scratch: &mut OptIrScratch,
) -> Res<IrFunc> {
    let ty = module
        .func_type(func_index)
        .ok_or("function type index out of range")?;
    let result_tys: Vec<Ty> = ty.results.iter().map(|&v| Ty::from_val(v)).collect();

    let mut local_tys: Vec<Ty> = ty.params.iter().map(|&v| Ty::from_val(v)).collect();
    for &vt in &body.locals {
        local_tys.push(Ty::from_val(vt));
    }

    let scan = scan_frame_locals(&body.instructions, local_tys.len(), budget)?;
    let mut local_undo: Vec<(u32, Val)> = Vec::new();
    let mut active_if_then_depth: usize = 0;
    let mut try_table_depth: usize = 0;
    let mut total_if_snapshot_entries: usize = 0;
    let fn_limits = budget.map_or_else(X64FunctionLimits::default, CompileBudget::fn_limits);
    let max_blocks_per_fn = fn_limits.max_blocks_per_fn;
    let max_ir_vals_per_fn = fn_limits.max_ir_vals_per_fn;
    let max_val_pool_per_fn = fn_limits.max_val_pool_per_fn;
    let fn_results_len = result_tys.len();
    // Stage 1 checks prospective stack depth on every frame; Stage 2 can elide only based on
    // allocated native frame bytes and call depth.
    let mut b = Builder::new(
        func_index,
        module.memory64,
        module.needs_safepoints(),
        result_tys,
        true,
        opt,
        body.instructions.len(),
        scan.frame_count().saturating_mul(2).saturating_add(1),
        fn_limits,
    );

    // Initialize params and zero locals in entry block (bb0).
    let mut locals: Vec<Val> = Vec::with_capacity(local_tys.len());
    for &t in &local_tys[..ty.params.len()] {
        let v = b.add_block_param(BlockId(0), t);
        b.ir.params.push(v);
        locals.push(v);
    }
    let mut cached_zeros: [Option<Val>; 7] = [None; 7];
    for (&t, &vt) in local_tys[ty.params.len()..].iter().zip(&body.locals) {
        let idx = match t {
            Ty::I32 => 0,
            Ty::I64 => match module.val_ref_kind(vt) {
                ValRefKind::None => 1,
                ValRefKind::GcRef => 5,
                ValRefKind::ExternRef => 6,
            },
            Ty::F32 => 2,
            Ty::F64 => 3,
            Ty::V128 => 4,
        };
        let z = match cached_zeros[idx] {
            Some(v) => v,
            None => {
                let v = match idx {
                    5 => b.emit(Ty::I64, Op::GcNull),
                    6 => b.emit(Ty::I64, Op::ExternNull),
                    _ => b.const_zero(t),
                };
                cached_zeros[idx] = Some(v);
                v
            }
        };
        locals.push(z);
    }

    let mut stack: Vec<Val> = Vec::with_capacity(32);
    let mut frames: Vec<BuildFrame> = vec![BuildFrame {
        kind: FrameKind::Function,
        height: 0,
        params_len: 0,
        results_len: fn_results_len,
        target_bb: BlockId(0),
        carried_range: (0, 0),
        else_bb: None,
        if_entry_params: Vec::new(),
        if_undo_mark: 0,
        has_else: false,
        unreachable: false,
        try_state: None,
    }];
    let mut dead: usize = 0;

    let set_local = |locals: &mut [Val],
                     local_undo: &mut Vec<(u32, Val)>,
                     active_if_then_depth: usize,
                     total_if_snapshot_entries: &mut usize,
                     lx: usize,
                     new_val: Val|
     -> Res<()> {
        let old = locals[lx];
        if active_if_then_depth > 0 && old != new_val {
            *total_if_snapshot_entries = total_if_snapshot_entries.saturating_add(1);
            if *total_if_snapshot_entries > MAX_IF_SNAPSHOT_ENTRIES {
                return Err(format!(
                    "x64: function {func_index} if-nesting snapshot budget ({}) exceeds cap {MAX_IF_SNAPSHOT_ENTRIES}",
                    *total_if_snapshot_entries
                ));
            }
            local_undo.push((lx as u32, old));
        }
        locals[lx] = new_val;
        Ok(())
    };

    let build_branch_args =
        |b: &mut Builder, stack: &[Val], locals: &[Val], frame: &BuildFrame| -> Res<ValRange> {
            let arity = if frame.kind == FrameKind::Loop {
                frame.params_len
            } else {
                frame.results_len
            };
            let carried = scan.carried_slice(frame.carried_range);
            let count = arity + carried.len();
            if count == 0 {
                return Ok(ValRange::EMPTY);
            }
            let new_len = b.ir.val_pool.len().saturating_add(count);
            if new_len > max_val_pool_per_fn {
                return Err(format!(
                    "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                    b.ir.func_index
                ));
            }
            let start = u32::try_from(b.ir.val_pool.len())
                .map_err(|_| "x64: val_pool exceeded u32::MAX")?;
            let len = u32::try_from(count).map_err(|_| "x64: val range exceeded u32::MAX")?;
            let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
            let base = stack.len() - arity;
            b.ir.val_pool.reserve(count);
            b.ir.val_pool.extend_from_slice(&stack[base..]);
            for &lx in carried {
                b.ir.val_pool.push(locals[lx as usize]);
            }
            Ok(ValRange { start, len })
        };

    for (pc, insn) in body.instructions.iter().enumerate() {
        if let Some(bg) = budget
            && (pc & 4095) == 0
        {
            bg.check_deadline()?;
        }
        if b.ir.blocks.len() > max_blocks_per_fn {
            return Err(format!(
                "x64: function {func_index} blocks ({}) exceeds cap {max_blocks_per_fn}",
                b.ir.blocks.len()
            ));
        }
        if b.ir.val_tys.len() > max_ir_vals_per_fn {
            return Err(format!(
                "x64: function {func_index} SSA values ({}) exceeds cap {max_ir_vals_per_fn}",
                b.ir.val_tys.len()
            ));
        }
        let op = insn.opcode;
        if frames.last().is_some_and(|f| f.unreachable) {
            match op {
                0x02..=0x04 | 0x1f => {
                    dead += 1;
                    continue;
                }
                0x05 if dead > 0 => continue,
                0x0b if dead > 0 => {
                    dead -= 1;
                    continue;
                }
                0x05 | 0x0b => {}
                _ => continue,
            }
        }

        let imm_idx = || match insn.immediate {
            Immediate::Index(x) => Ok(x),
            _ => Err(format!("fn {func_index} pc {pc}: expected index")),
        };

        match op {
            0x00 => {
                // unreachable
                b.terminate(Term::Unreachable);
                frames.last_mut().unwrap().unreachable = true;
            }
            0x01 => {} // nop
            0x02 => {
                // block
                let (params, results) = block_type_tys(module, &insn.immediate)?;
                let height = stack.len() - params.len();
                let merge_bb = b.new_block(false)?;
                let carried_range = scan.carried_range(pc);
                let carried = scan.carried_slice(carried_range);
                let n_new = results.len().saturating_add(carried.len());
                if b.ir.val_tys.len().saturating_add(n_new) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                for &rt in results.as_slice() {
                    b.add_block_param(merge_bb, rt);
                }
                for &lx in carried {
                    b.add_block_param(merge_bb, local_tys[lx as usize]);
                }
                frames.push(BuildFrame {
                    kind: FrameKind::Block,
                    height,
                    params_len: params.len(),
                    results_len: results.len(),
                    target_bb: merge_bb,
                    carried_range,
                    else_bb: None,
                    if_entry_params: Vec::new(),
                    if_undo_mark: 0,
                    has_else: false,
                    unreachable: false,
                    try_state: None,
                });
            }
            0x03 => {
                // loop
                let (params, results) = block_type_tys(module, &insn.immediate)?;
                let height = stack.len() - params.len();
                let header_bb = b.new_block(true)?;
                let carried_range = scan.carried_range(pc);
                let carried = scan.carried_slice(carried_range);
                let n_params = params.len();
                let n_new = n_params.saturating_add(carried.len());
                if b.ir.val_tys.len().saturating_add(n_new) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                let args_r = if n_new == 0 {
                    ValRange::EMPTY
                } else {
                    let new_len = b.ir.val_pool.len().saturating_add(n_new);
                    if new_len > max_val_pool_per_fn {
                        return Err(format!(
                            "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                            b.ir.func_index
                        ));
                    }
                    let start = u32::try_from(b.ir.val_pool.len())
                        .map_err(|_| "x64: val_pool exceeded u32::MAX")?;
                    let len =
                        u32::try_from(n_new).map_err(|_| "x64: val range exceeded u32::MAX")?;
                    let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
                    b.ir.val_pool.reserve(n_new);
                    b.ir.val_pool
                        .extend_from_slice(&stack[height..height + n_params]);
                    for &lx in carried {
                        b.ir.val_pool.push(locals[lx as usize]);
                    }
                    ValRange { start, len }
                };
                for &pt in params.as_slice() {
                    b.add_block_param(header_bb, pt);
                }
                for &lx in carried {
                    b.add_block_param(header_bb, local_tys[lx as usize]);
                }
                b.terminate(Term::Jump {
                    target: header_bb,
                    args: args_r,
                });
                b.add_pred(header_bb);
                b.cur_bb = header_bb;
                let hparams = &b.ir.blocks[header_bb.0 as usize].params;
                for (k, &v) in hparams[..n_params].iter().enumerate() {
                    stack[height + k] = v;
                }
                for (&lx, &v) in carried.iter().zip(&hparams[n_params..]) {
                    set_local(
                        &mut locals,
                        &mut local_undo,
                        active_if_then_depth,
                        &mut total_if_snapshot_entries,
                        lx as usize,
                        v,
                    )?;
                }
                frames.push(BuildFrame {
                    kind: FrameKind::Loop,
                    height,
                    params_len: n_params,
                    results_len: results.len(),
                    target_bb: header_bb,
                    carried_range,
                    else_bb: None,
                    if_entry_params: Vec::new(),
                    if_undo_mark: 0,
                    has_else: false,
                    unreachable: false,
                    try_state: None,
                });
            }
            0x04 => {
                // if
                let (params, results) = block_type_tys(module, &insn.immediate)?;
                let cond = stack.pop().ok_or("if cond underflow")?;
                let height = stack.len() - params.len();
                let then_bb = b.new_block(false)?;
                let else_bb = b.new_block(false)?;
                let merge_bb = b.new_block(false)?;
                let carried_range = scan.carried_range(pc);
                let carried = scan.carried_slice(carried_range);
                let n_new = results.len().saturating_add(carried.len());
                if b.ir.val_tys.len().saturating_add(n_new) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                for &rt in results.as_slice() {
                    b.add_block_param(merge_bb, rt);
                }
                for &lx in carried {
                    b.add_block_param(merge_bb, local_tys[lx as usize]);
                }
                b.terminate(Term::BranchIf {
                    cond,
                    then_bb,
                    then_args: ValRange::EMPTY,
                    else_bb,
                    else_args: ValRange::EMPTY,
                });
                b.add_pred(then_bb);
                b.add_pred(else_bb);
                b.cur_bb = then_bb;
                let param_entries = stack.len() - height;
                total_if_snapshot_entries = total_if_snapshot_entries.saturating_add(param_entries);
                if total_if_snapshot_entries > MAX_IF_SNAPSHOT_ENTRIES {
                    return Err(format!(
                        "x64: function {func_index} if-nesting snapshot budget ({total_if_snapshot_entries}) exceeds cap {MAX_IF_SNAPSHOT_ENTRIES}"
                    ));
                }
                let if_entry_params = stack[height..].to_vec();
                let if_undo_mark = local_undo.len();
                active_if_then_depth += 1;
                frames.push(BuildFrame {
                    kind: FrameKind::If,
                    height,
                    params_len: params.len(),
                    results_len: results.len(),
                    target_bb: merge_bb,
                    carried_range,
                    else_bb: Some(else_bb),
                    if_entry_params,
                    if_undo_mark,
                    has_else: false,
                    unreachable: false,
                    try_state: None,
                });
            }
            0x1f => {
                // try_table
                let Immediate::TryTable(ref tt) = insn.immediate else {
                    return Err("try_table immediate".into());
                };
                let (params, results) = block_type_tys(module, &tt.block)?;
                let height = stack.len() - params.len();
                let merge_bb = b.new_block(false)?;
                let catch_bb = b.new_block(false)?;
                let carried_range = scan.carried_range(pc);
                let carried = scan.carried_slice(carried_range);
                let n_new = results
                    .len()
                    .saturating_add(carried.len().saturating_mul(2));
                if b.ir.val_tys.len().saturating_add(n_new) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                for &rt in results.as_slice() {
                    b.add_block_param(merge_bb, rt);
                }
                for &lx in carried {
                    b.add_block_param(merge_bb, local_tys[lx as usize]);
                    b.add_block_param(catch_bb, local_tys[lx as usize]);
                }
                let catches = tt
                    .catches
                    .iter()
                    .map(|c| (c.kind, c.tag, c.label))
                    .collect();
                try_table_depth += 1;
                frames.push(BuildFrame {
                    kind: FrameKind::TryTable,
                    height,
                    params_len: params.len(),
                    results_len: results.len(),
                    target_bb: merge_bb,
                    carried_range,
                    else_bb: None,
                    if_entry_params: Vec::new(),
                    if_undo_mark: 0,
                    has_else: false,
                    unreachable: false,
                    try_state: Some(Box::new(TryTableState {
                        catch_bb,
                        catches,
                        entry_locals: locals.clone(),
                    })),
                });
            }
            0x08 => {
                // throw tag
                let tag = imm_idx()?;
                let fti = *module
                    .tags
                    .get(tag as usize)
                    .ok_or("throw tag out of range")?;
                let tag_ty = module
                    .module_types
                    .get(fti as usize)
                    .ok_or("throw tag type")?;
                let n = tag_ty.params.len();
                let at = stack.len() - n;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let h = b.emit(Ty::I64, Op::ExnAlloc { tag, args });
                b.emit_void(Op::ExnSetActive(h));
                if try_table_depth > 0
                    && let Some(tf) = frames.iter().rev().find(|f| f.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let vr = b.push_pool(&cargs)?;
                    b.terminate(Term::Jump {
                        target: catch_bb,
                        args: vr,
                    });
                    b.add_pred(catch_bb);
                } else {
                    b.terminate(Term::ThrowActive);
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0a => {
                // throw_ref
                let exn_val = stack.pop().ok_or("throw_ref val")?;
                let trap_bb = b.new_block(false)?;
                let throw_bb = b.new_block(false)?;
                let is_null = b.emit(Ty::I32, Op::I64Eqz(exn_val));
                b.terminate(Term::BranchIf {
                    cond: is_null,
                    then_bb: trap_bb,
                    then_args: ValRange::EMPTY,
                    else_bb: throw_bb,
                    else_args: ValRange::EMPTY,
                });
                b.add_pred(trap_bb);
                b.add_pred(throw_bb);
                b.cur_bb = trap_bb;
                b.emit_void(Op::Trap(TRAP_INDIRECT_CALL));
                b.terminate(Term::Unreachable);
                b.cur_bb = throw_bb;
                b.emit_void(Op::ExnSetActive(exn_val));
                if try_table_depth > 0
                    && let Some(tf) = frames.iter().rev().find(|f| f.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let vr = b.push_pool(&cargs)?;
                    b.terminate(Term::Jump {
                        target: catch_bb,
                        args: vr,
                    });
                    b.add_pred(catch_bb);
                } else {
                    b.terminate(Term::ThrowActive);
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x05 => {
                // else
                let f = frames.last().ok_or("else without if")?;
                if !f.unreachable {
                    let args_r = build_branch_args(&mut b, &stack, &locals, f)?;
                    let target = f.target_bb;
                    b.terminate(Term::Jump {
                        target,
                        args: args_r,
                    });
                    b.add_pred(target);
                }
                let f = frames.last_mut().unwrap();
                debug_assert!(!f.has_else && active_if_then_depth > 0);
                f.has_else = true;
                f.unreachable = false;
                dead = 0;
                b.cur_bb = f.else_bb.unwrap();
                stack.truncate(f.height);
                stack.extend_from_slice(&f.if_entry_params);
                active_if_then_depth -= 1;
                while local_undo.len() > f.if_undo_mark {
                    let (lx, old_val) = local_undo.pop().unwrap();
                    locals[lx as usize] = old_val;
                }
            }
            0x0b => {
                // end
                let f = frames.pop().ok_or("end without frame")?;
                if f.kind == FrameKind::TryTable {
                    try_table_depth -= 1;
                }
                match f.kind {
                    FrameKind::Function => {
                        if !f.unreachable {
                            let base = stack.len() - f.results_len;
                            let vals = b.push_pool(&stack[base..])?;
                            b.terminate(Term::Return { vals });
                        }
                        break;
                    }
                    FrameKind::Loop => {
                        if f.unreachable {
                            frames.last_mut().unwrap().unreachable = true;
                        } else {
                            let base = stack.len() - f.results_len;
                            if base > f.height {
                                stack.copy_within(base.., f.height);
                            }
                            stack.truncate(f.height + f.results_len);
                        }
                    }
                    FrameKind::Block | FrameKind::If | FrameKind::TryTable => {
                        let f_carried = scan.carried_slice(f.carried_range);
                        if !f.unreachable {
                            let args_r = build_branch_args(&mut b, &stack, &locals, &f)?;
                            let target = f.target_bb;
                            b.terminate(Term::Jump {
                                target,
                                args: args_r,
                            });
                            b.add_pred(target);
                        }
                        if let Some(ts) = f.try_state
                            && b.ir.blocks[ts.catch_bb.0 as usize].preds > 0
                        {
                            // Build catch dispatcher using `catch_locals` without mutating `locals`/`local_undo`.
                            let mut catch_locals = ts.entry_locals;
                            for (&lx, &lv) in f_carried
                                .iter()
                                .zip(&b.ir.blocks[ts.catch_bb.0 as usize].params)
                            {
                                catch_locals[lx as usize] = lv;
                            }
                            b.cur_bb = ts.catch_bb;
                            let exn = b.emit(Ty::I64, Op::ExnGetActive);
                            let exn_tag = if ts.catches.iter().any(|(_, t, _)| t.is_some()) {
                                Some(b.emit(Ty::I32, Op::ExnGetTag(exn)))
                            } else {
                                None
                            };
                            let mut matched_all = false;
                            for &(kind, tag_opt, label) in &ts.catches {
                                let match_bb = b.new_block(false)?;
                                let next_bb = if let Some(tag_idx) = tag_opt {
                                    let nbb = b.new_block(false)?;
                                    let tc = if module.target
                                        == crate::x64::module::X64Target::StoreCdylib
                                    {
                                        b.emit(Ty::I32, Op::TagId(tag_idx))
                                    } else {
                                        b.const_i32(tag_idx as i32)
                                    };
                                    let eq = b.emit_i32_cmp(CmpOp::Eq, exn_tag.unwrap(), tc);
                                    b.terminate(Term::BranchIf {
                                        cond: eq,
                                        then_bb: match_bb,
                                        then_args: ValRange::EMPTY,
                                        else_bb: nbb,
                                        else_args: ValRange::EMPTY,
                                    });
                                    b.add_pred(match_bb);
                                    b.add_pred(nbb);
                                    Some(nbb)
                                } else {
                                    b.terminate(Term::Jump {
                                        target: match_bb,
                                        args: ValRange::EMPTY,
                                    });
                                    b.add_pred(match_bb);
                                    None
                                };
                                b.cur_bb = match_bb;
                                b.emit_void(Op::ExnClearActive);
                                let mut vals = Vec::new();
                                if let Some(tag_idx) = tag_opt {
                                    let fti = module.tags[tag_idx as usize] as usize;
                                    for (field_i, &vt) in
                                        module.module_types[fti].params.iter().enumerate()
                                    {
                                        let ty = Ty::from_val(vt);
                                        vals.push(b.emit(
                                            ty,
                                            Op::ExnGetPayload {
                                                handle: exn,
                                                tag: tag_idx,
                                                field: field_i as u32,
                                                ty,
                                            },
                                        ));
                                    }
                                }
                                if kind == 1 || kind == 3 {
                                    vals.push(exn);
                                }
                                let tfi = frames.len() - 1 - label as usize;
                                let tf = &frames[tfi];
                                if tf.kind == FrameKind::Function {
                                    let vr = b.push_pool(&vals)?;
                                    b.terminate(Term::Return { vals: vr });
                                } else {
                                    for &lx in scan.carried_slice(tf.carried_range) {
                                        vals.push(catch_locals[lx as usize]);
                                    }
                                    let vr = b.push_pool(&vals)?;
                                    let tgt = tf.target_bb;
                                    b.terminate(Term::Jump {
                                        target: tgt,
                                        args: vr,
                                    });
                                    b.add_pred(tgt);
                                }
                                if let Some(nbb) = next_bb {
                                    b.cur_bb = nbb;
                                } else {
                                    matched_all = true;
                                    break;
                                }
                            }
                            if !matched_all {
                                if try_table_depth > 0
                                    && let Some(enc) = frames
                                        .iter()
                                        .rev()
                                        .find(|fr| fr.kind == FrameKind::TryTable)
                                {
                                    let enc_bb = enc.try_state.as_ref().unwrap().catch_bb;
                                    let enc_carried = scan.carried_slice(enc.carried_range);
                                    let mut enc_args = Vec::with_capacity(enc_carried.len());
                                    for &lx in enc_carried {
                                        enc_args.push(catch_locals[lx as usize]);
                                    }
                                    let vr = b.push_pool(&enc_args)?;
                                    b.terminate(Term::Jump {
                                        target: enc_bb,
                                        args: vr,
                                    });
                                    b.add_pred(enc_bb);
                                } else {
                                    b.terminate(Term::ThrowActive);
                                }
                            }
                        }
                        if f.kind == FrameKind::If && !f.has_else {
                            // Unwind `then`-branch local mutations back to exact `if`-entry state,
                            // then emit implicit else -> merge_bb edge carrying entry params & locals.
                            debug_assert!(active_if_then_depth > 0);
                            active_if_then_depth -= 1;
                            while local_undo.len() > f.if_undo_mark {
                                let (lx, old_val) = local_undo.pop().unwrap();
                                locals[lx as usize] = old_val;
                            }
                            b.cur_bb = f.else_bb.unwrap();
                            let count = f.if_entry_params.len() + f_carried.len();
                            let args_r = if count == 0 {
                                ValRange::EMPTY
                            } else {
                                let new_len = b.ir.val_pool.len().saturating_add(count);
                                if new_len > max_val_pool_per_fn {
                                    return Err(format!(
                                        "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                                        b.ir.func_index
                                    ));
                                }
                                let start = u32::try_from(b.ir.val_pool.len())
                                    .map_err(|_| "x64: val_pool exceeded u32::MAX")?;
                                let len = u32::try_from(count)
                                    .map_err(|_| "x64: val range exceeded u32::MAX")?;
                                let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
                                b.ir.val_pool.reserve(count);
                                b.ir.val_pool.extend_from_slice(&f.if_entry_params);
                                for &lx in f_carried {
                                    b.ir.val_pool.push(locals[lx as usize]);
                                }
                                ValRange { start, len }
                            };
                            b.terminate(Term::Jump {
                                target: f.target_bb,
                                args: args_r,
                            });
                            b.add_pred(f.target_bb);
                        }
                        if b.ir.blocks[f.target_bb.0 as usize].preds == 0 {
                            frames.last_mut().unwrap().unreachable = true;
                        } else {
                            b.cur_bb = f.target_bb;
                            stack.truncate(f.height);
                            let mparams = &b.ir.blocks[f.target_bb.0 as usize].params;
                            let n_res = f.results_len;
                            stack.extend_from_slice(&mparams[..n_res]);
                            for (&lx, &lv) in f_carried.iter().zip(&mparams[n_res..]) {
                                set_local(
                                    &mut locals,
                                    &mut local_undo,
                                    active_if_then_depth,
                                    &mut total_if_snapshot_entries,
                                    lx as usize,
                                    lv,
                                )?;
                            }
                        }
                    }
                }
            }
            0x0c => {
                // br
                let depth = imm_idx()? as usize;
                let fi = frames.len() - 1 - depth;
                let f = &frames[fi];
                if f.kind == FrameKind::Function {
                    let base = stack.len() - f.results_len;
                    let vals = b.push_pool(&stack[base..])?;
                    b.terminate(Term::Return { vals });
                } else {
                    let args_r = build_branch_args(&mut b, &stack, &locals, f)?;
                    let target = f.target_bb;
                    b.terminate(Term::Jump {
                        target,
                        args: args_r,
                    });
                    b.add_pred(target);
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0d => {
                // br_if
                let depth = imm_idx()? as usize;
                let cond = stack.pop().ok_or("br_if cond")?;
                let fi = frames.len() - 1 - depth;
                let fall_bb = b.new_block(false)?;
                if frames[fi].kind == FrameKind::Function {
                    let ret_bb = b.new_block(false)?;
                    let n_res = frames[fi].results_len;
                    b.terminate(Term::BranchIf {
                        cond,
                        then_bb: ret_bb,
                        then_args: ValRange::EMPTY,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(ret_bb);
                    b.add_pred(fall_bb);
                    b.cur_bb = ret_bb;
                    let vr = b.push_pool(&stack[stack.len() - n_res..])?;
                    b.terminate(Term::Return { vals: vr });
                    b.cur_bb = fall_bb;
                } else {
                    let args_r = build_branch_args(&mut b, &stack, &locals, &frames[fi])?;
                    let target = frames[fi].target_bb;
                    b.terminate(Term::BranchIf {
                        cond,
                        then_bb: target,
                        then_args: args_r,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(target);
                    b.add_pred(fall_bb);
                    b.cur_bb = fall_bb;
                }
            }
            0x0e => {
                // br_table
                let Immediate::BrTable(ref raw_targets, raw_default) = insn.immediate else {
                    return Err("br_table immediate".into());
                };
                let idx = stack.pop().ok_or("br_table idx")?;
                let mut ret_bb_cache: Option<BlockId> = None;
                let mut depth_cache: Vec<(BlockId, ValRange)> =
                    vec![(BlockId(u32::MAX), ValRange::EMPTY); frames.len()];
                let mut unique_edges: Vec<(BlockId, ValRange)> = Vec::new();
                let mut resolve_depth = |b: &mut Builder, d: u32| -> Res<(BlockId, ValRange)> {
                    let du = d as usize;
                    let cached = depth_cache[du];
                    if cached.0 != BlockId(u32::MAX) {
                        return Ok(cached);
                    }
                    let fi = frames.len() - 1 - du;
                    let f = &frames[fi];
                    let resolved = if f.kind == FrameKind::Function {
                        let rbb = match ret_bb_cache {
                            Some(bb) => bb,
                            None => {
                                let bb = b.new_block(false)?;
                                let saved = b.cur_bb;
                                b.cur_bb = bb;
                                let base = stack.len() - f.results_len;
                                let vr = b.push_pool(&stack[base..])?;
                                b.terminate(Term::Return { vals: vr });
                                b.cur_bb = saved;
                                ret_bb_cache = Some(bb);
                                bb
                            }
                        };
                        b.add_pred(rbb);
                        (rbb, ValRange::EMPTY)
                    } else {
                        let args_r = build_branch_args(b, &stack, &locals, f)?;
                        b.add_pred(f.target_bb);
                        (f.target_bb, args_r)
                    };
                    depth_cache[du] = resolved;
                    unique_edges.push(resolved);
                    Ok(resolved)
                };
                let mut targets = Vec::with_capacity(raw_targets.len());
                for &d in raw_targets.iter() {
                    targets.push(resolve_depth(&mut b, d)?);
                }
                let default = resolve_depth(&mut b, raw_default)?;
                let tid = b.ir.br_tables.len() as u32;
                b.ir.br_tables.push(BrTableData {
                    targets,
                    default,
                    unique_edges,
                });
                b.terminate(Term::BrTable {
                    idx,
                    table_idx: tid,
                });
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0f => {
                // return
                let n_res = frames[0].results_len;
                let base = stack.len() - n_res;
                let vals = b.push_pool(&stack[base..])?;
                b.terminate(Term::Return { vals });
                frames.last_mut().unwrap().unreachable = true;
            }
            0x10 => {
                // call
                let f = imm_idx()? as usize;
                let fty = module.func_type(f).ok_or("call func index")?;
                let n = fty.params.len();
                let at = stack.len() - n;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let n_ret = fty.results.len();
                if b.ir.val_tys.len().saturating_add(n_ret) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                if try_table_depth > 0
                    && let Some(tf) = frames
                        .iter()
                        .rev()
                        .find(|fr| fr.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let catch_args = b.push_pool(&cargs)?;
                    let ok_bb = b.new_block(false)?;
                    stack.reserve(n_ret);
                    for &rt in &fty.results {
                        stack.push(b.add_block_param(ok_bb, Ty::from_val(rt)));
                    }
                    b.terminate(Term::CallCatch {
                        func: f as u32,
                        args,
                        ok_bb,
                        catch_bb,
                        catch_args,
                    });
                    b.add_pred(ok_bb);
                    b.add_pred(catch_bb);
                    b.cur_bb = ok_bb;
                } else {
                    let rets = if n_ret == 0 {
                        ValRange::EMPTY
                    } else {
                        let new_len = b.ir.val_pool.len().saturating_add(n_ret);
                        if new_len > max_val_pool_per_fn {
                            return Err(format!(
                                "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                                b.ir.func_index
                            ));
                        }
                        let start = u32::try_from(b.ir.val_pool.len())
                            .map_err(|_| "x64: val_pool exceeded u32::MAX")?;
                        let len =
                            u32::try_from(n_ret).map_err(|_| "x64: val range exceeded u32::MAX")?;
                        let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
                        b.ir.val_pool.reserve(n_ret);
                        stack.reserve(n_ret);
                        for &rt in &fty.results {
                            let v = b.ir.push_val(Ty::from_val(rt));
                            b.consts.push(None);
                            b.ir.val_pool.push(v);
                            stack.push(v);
                        }
                        ValRange { start, len }
                    };
                    b.emit_void(Op::Call {
                        func: f as u32,
                        args,
                        rets,
                    });
                }
            }
            0x11 | 0x14 => {
                // call_indirect / call_ref
                let (ti, tbl) = if op == 0x11 {
                    let Immediate::Pair(ti, tbl) = insn.immediate else {
                        return Err("call_indirect immediate".into());
                    };
                    (ti, tbl)
                } else {
                    (imm_idx()?, u32::MAX)
                };
                let &ci_id = module
                    .ci_index
                    .get(&(tbl, ti))
                    .ok_or("call_indirect/call_ref not registered")?;
                let fty = module
                    .module_types
                    .get(ti as usize)
                    .ok_or("call_indirect/call_ref type")?;
                let idx = stack.pop().ok_or("ci idx")?;
                let n = fty.params.len();
                let at = stack.len() - n;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let n_ret = fty.results.len();
                if b.ir.val_tys.len().saturating_add(n_ret) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                if try_table_depth > 0
                    && let Some(tf) = frames
                        .iter()
                        .rev()
                        .find(|fr| fr.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let catch_args = b.push_pool(&cargs)?;
                    let ok_bb = b.new_block(false)?;
                    stack.reserve(n_ret);
                    for &rt in &fty.results {
                        stack.push(b.add_block_param(ok_bb, Ty::from_val(rt)));
                    }
                    b.terminate(Term::CallIndirectCatch {
                        ci_id: ci_id as u32,
                        idx,
                        args,
                        ok_bb,
                        catch_bb,
                        catch_args,
                    });
                    b.add_pred(ok_bb);
                    b.add_pred(catch_bb);
                    b.cur_bb = ok_bb;
                } else {
                    let rets = if n_ret == 0 {
                        ValRange::EMPTY
                    } else {
                        let new_len = b.ir.val_pool.len().saturating_add(n_ret);
                        if new_len > max_val_pool_per_fn {
                            return Err(format!(
                                "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                                b.ir.func_index
                            ));
                        }
                        let start = u32::try_from(b.ir.val_pool.len())
                            .map_err(|_| "x64: val_pool exceeded u32::MAX")?;
                        let len =
                            u32::try_from(n_ret).map_err(|_| "x64: val range exceeded u32::MAX")?;
                        let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
                        b.ir.val_pool.reserve(n_ret);
                        stack.reserve(n_ret);
                        for &rt in &fty.results {
                            let v = b.ir.push_val(Ty::from_val(rt));
                            b.consts.push(None);
                            b.ir.val_pool.push(v);
                            stack.push(v);
                        }
                        ValRange { start, len }
                    };
                    b.emit_void(Op::CallIndirect {
                        ci_id: ci_id as u32,
                        idx,
                        args,
                        rets,
                    });
                }
            }
            0x12 => {
                // return_call
                let f = imm_idx()? as usize;
                let fty = module.func_type(f).ok_or("return_call func index")?;
                let n = fty.params.len();
                let at = stack.len() - n;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                b.terminate(Term::ReturnCall {
                    func: f as u32,
                    args,
                });
                frames.last_mut().unwrap().unreachable = true;
            }
            0x13 | 0x15 => {
                // return_call_indirect / return_call_ref
                let (ti, tbl) = if op == 0x13 {
                    let Immediate::Pair(ti, tbl) = insn.immediate else {
                        return Err("return_call_indirect immediate".into());
                    };
                    (ti, tbl)
                } else {
                    (imm_idx()?, u32::MAX)
                };
                let &ci_id = module
                    .ci_index
                    .get(&(tbl, ti))
                    .ok_or("return_call_indirect/return_call_ref not registered")?;
                let fty = module
                    .module_types
                    .get(ti as usize)
                    .ok_or("return_call_indirect/return_call_ref type")?;
                let idx = stack.pop().ok_or("return_ci idx")?;
                let n = fty.params.len();
                let at = stack.len() - n;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                b.terminate(Term::ReturnCallIndirect {
                    ci_id: ci_id as u32,
                    idx,
                    args,
                });
                frames.last_mut().unwrap().unreachable = true;
            }
            0x1a => {
                stack.pop().ok_or("drop")?;
            }
            0x1b | 0x1c => {
                let cond = stack.pop().ok_or("select c")?;
                let bv = stack.pop().ok_or("select b")?;
                let av = stack.pop().ok_or("select a")?;
                if let Some(c) = b.as_i32(cond) {
                    stack.push(if c != 0 { av } else { bv });
                } else if b.const_fold && av == bv {
                    stack.push(av);
                } else {
                    let t = b.ir.val_tys[av.0 as usize];
                    let r = b.emit(t, Op::Select { cond, a: av, b: bv });
                    stack.push(r);
                }
            }
            0x20 => {
                let x = imm_idx()? as usize;
                stack.push(locals[x]);
            }
            0x21 => {
                let x = imm_idx()? as usize;
                let v = stack.pop().ok_or("local.set")?;
                set_local(
                    &mut locals,
                    &mut local_undo,
                    active_if_then_depth,
                    &mut total_if_snapshot_entries,
                    x,
                    v,
                )?;
            }
            0x22 => {
                let x = imm_idx()? as usize;
                let v = *stack.last().ok_or("local.tee")?;
                set_local(
                    &mut locals,
                    &mut local_undo,
                    active_if_then_depth,
                    &mut total_if_snapshot_entries,
                    x,
                    v,
                )?;
            }
            0x23 => {
                let x = imm_idx()? as usize;
                let (vt, _) = module.globals[x];
                let v = if let Some(c) = module.global_consts[x] {
                    match c {
                        X64ConstVal::I32(k) => b.const_i32(k),
                        X64ConstVal::I64(k) => b.const_i64(k),
                        X64ConstVal::F32(bits) => b.emit(Ty::F32, Op::ConstF32(bits)),
                        X64ConstVal::F64(bits) => b.emit(Ty::F64, Op::ConstF64(bits)),
                        X64ConstVal::V128(bytes) => {
                            let idx = b.ir.v128_consts.len() as u32;
                            b.ir.v128_consts.push(bytes);
                            b.emit(Ty::V128, Op::ConstV128(idx))
                        }
                        X64ConstVal::RefNull => match module.val_ref_kind(vt) {
                            ValRefKind::GcRef => b.emit(Ty::I64, Op::GcNull),
                            ValRefKind::ExternRef => b.emit(Ty::I64, Op::ExternNull),
                            ValRefKind::None => b.const_i64(0),
                        },
                        X64ConstVal::FuncRef(f) => {
                            if module.target == crate::x64::module::X64Target::StoreCdylib {
                                b.emit(Ty::I64, Op::FuncRef(f))
                            } else {
                                b.const_i64(i64::from(f) + 1)
                            }
                        }
                        X64ConstVal::I31(enc) => b.emit(Ty::I64, Op::GcConstI31(enc)),
                        X64ConstVal::ExternI31(enc) => b.emit(Ty::I64, Op::ExternConstI31(enc)),
                        X64ConstVal::RuntimeGc => {
                            unreachable!("RuntimeGc globals are never folded")
                        }
                    }
                } else {
                    b.emit(Ty::from_val(vt), Op::GlobalGet(x as u32))
                };
                stack.push(v);
            }
            0x24 => {
                let x = imm_idx()?;
                let v = stack.pop().ok_or("global.set")?;
                if module
                    .global_consts
                    .get(x as usize)
                    .and_then(|c| *c)
                    .is_none()
                {
                    b.emit_void(Op::GlobalSet(x, v));
                }
            }
            0x25 => {
                let t = imm_idx()?;
                if !module.mut_extern_tables.contains_key(&t) && !module.dyn_tables.contains_key(&t)
                {
                    return Err(format!("table.get on unsupported table {t}"));
                }
                let idx = stack.pop().ok_or("table.get idx")?;
                let r = b.emit(Ty::I64, Op::TableGet { table: t, idx });
                stack.push(r);
            }
            0x26 => {
                let t = imm_idx()?;
                if !module.mut_extern_tables.contains_key(&t) && !module.dyn_tables.contains_key(&t)
                {
                    return Err(format!("table.set on unsupported table {t}"));
                }
                let val = stack.pop().ok_or("table.set val")?;
                let idx = stack.pop().ok_or("table.set idx")?;
                b.emit_void(Op::TableSet { table: t, idx, val });
            }
            0xd0 => {
                let v = if module.needs_safepoints()
                    && let Immediate::Heap(ht) = insn.immediate
                {
                    match module.heap_ref_family(ht) {
                        GcRefFamily::Any => b.emit(Ty::I64, Op::GcNull),
                        GcRefFamily::Extern => b.emit(Ty::I64, Op::ExternNull),
                        GcRefFamily::Func | GcRefFamily::Exn | GcRefFamily::Cont => b.const_i64(0),
                    }
                } else {
                    b.const_i64(0)
                };
                stack.push(v);
            }
            0xd1 => {
                let v = stack.pop().ok_or("ref.is_null")?;
                let r = b.emit(Ty::I32, Op::I64Eqz(v));
                stack.push(r);
            }
            0xd2 => {
                let f = imm_idx()?;
                let v = if module.target == crate::x64::module::X64Target::StoreCdylib {
                    b.emit(Ty::I64, Op::FuncRef(f))
                } else {
                    b.const_i64(i64::from(f) + 1)
                };
                stack.push(v);
            }
            0xd3 => {
                let bv = stack.pop().ok_or("ref.eq b")?;
                let av = stack.pop().ok_or("ref.eq a")?;
                let r = b.emit(Ty::I32, Op::RefEq(av, bv));
                stack.push(r);
            }
            0xe0 => {
                // cont.new $ct
                let cont_ty = imm_idx()?;
                let func_ref = stack.pop().ok_or("cont.new func_ref")?;
                let r = b.emit(Ty::I64, Op::ContNew { cont_ty, func_ref });
                stack.push(r);
            }
            0xe1 => {
                // cont.bind $src_ty $dst_ty
                let Immediate::Pair(src_ty, dst_ty) = insn.immediate else {
                    return Err("cont.bind immediate".into());
                };
                let ft_a = module
                    .cont_func_type(src_ty)
                    .ok_or("cont.bind src cont type")?;
                let ft_b = module
                    .cont_func_type(dst_ty)
                    .ok_or("cont.bind dst cont type")?;
                let prefix = ft_a
                    .params
                    .len()
                    .checked_sub(ft_b.params.len())
                    .ok_or("cont.bind arity")?;
                let cont = stack.pop().ok_or("cont.bind cont")?;
                let at = stack
                    .len()
                    .checked_sub(prefix)
                    .ok_or("cont.bind args underflow")?;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let r = b.emit(
                    Ty::I64,
                    Op::ContBind {
                        src_ty,
                        dst_ty,
                        cont,
                        args,
                    },
                );
                stack.push(r);
            }
            0xe2 => {
                // suspend $tag
                let tag = imm_idx()?;
                let fti = *module
                    .tags
                    .get(tag as usize)
                    .ok_or("suspend tag out of range")?;
                let tag_ty = module
                    .module_types
                    .get(fti as usize)
                    .ok_or("suspend tag type")?;
                let at = stack
                    .len()
                    .checked_sub(tag_ty.params.len())
                    .ok_or("suspend args underflow")?;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let out_words = u16::try_from(
                    tag_ty
                        .results
                        .iter()
                        .map(|&vt| {
                            if Ty::from_val(vt) == Ty::V128 {
                                2u32
                            } else {
                                1u32
                            }
                        })
                        .sum::<u32>(),
                )
                .map_err(|_| "x64: suspend result payload exceeds u16 word cap")?;
                if try_table_depth > 0
                    && let Some(tf) = frames.iter().rev().find(|f| f.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let catch_vr = b.push_pool(&cargs)?;
                    let status = b.emit(
                        Ty::I32,
                        Op::ContSuspend {
                            tag,
                            args,
                            out_words,
                            has_catch: true,
                        },
                    );
                    let ok_bb = b.new_block(false)?;
                    b.terminate(Term::BranchIf {
                        cond: status,
                        then_bb: catch_bb,
                        then_args: catch_vr,
                        else_bb: ok_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(catch_bb);
                    b.add_pred(ok_bb);
                    b.cur_bb = ok_bb;
                } else {
                    b.emit_void(Op::ContSuspend {
                        tag,
                        args,
                        out_words,
                        has_catch: false,
                    });
                }
                if b.ir.val_tys.len().saturating_add(tag_ty.results.len()) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                let mut w = 1u32;
                for &vt in &tag_ty.results {
                    let ty = Ty::from_val(vt);
                    let ref_kind = module.val_ref_kind(vt);
                    let v = b.emit(
                        ty,
                        Op::ContReadResult {
                            word_off: w,
                            ty,
                            ref_kind,
                        },
                    );
                    stack.push(v);
                    w += if ty == Ty::V128 { 2 } else { 1 };
                }
            }
            0xe3..=0xe5 => {
                // resume / resume_throw / resume_throw_ref
                let Immediate::Resume(ref r) = insn.immediate else {
                    return Err("resume immediate".into());
                };
                let cont_ty = r.ty;
                let ft = module.cont_func_type(cont_ty).ok_or("resume cont type")?;
                let cont = stack.pop().ok_or("resume cont")?;
                let (kind, n_args) = match op {
                    0xe3 => (ContResumeKind::Resume, ft.params.len()),
                    0xe4 => {
                        let exn_tag = r.tag.ok_or("resume_throw tag missing")?;
                        let fti = *module
                            .tags
                            .get(exn_tag as usize)
                            .ok_or("resume_throw tag out of range")?;
                        let tfty = module
                            .module_types
                            .get(fti as usize)
                            .ok_or("resume_throw tag type")?;
                        (ContResumeKind::ResumeThrow { exn_tag }, tfty.params.len())
                    }
                    _ => (ContResumeKind::ResumeThrowRef, 1usize),
                };
                let at = stack
                    .len()
                    .checked_sub(n_args)
                    .ok_or("resume args underflow")?;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);

                let handlers_start = u32::try_from(b.ir.cont_handlers.len())
                    .map_err(|_| "x64: continuation handler table overflow")?;
                let handlers_len = u16::try_from(r.handlers.len())
                    .map_err(|_| "x64: resume handler count exceeds u16 cap")?;
                let words_of = |vts: &[ValType]| -> u32 {
                    vts.iter()
                        .map(|&vt| {
                            if Ty::from_val(vt) == Ty::V128 {
                                2u32
                            } else {
                                1u32
                            }
                        })
                        .sum()
                };
                let mut max_out = words_of(&ft.results);
                for &(htag, label) in &r.handlers {
                    b.ir.cont_handlers.push((htag, label.is_none()));
                    if label.is_some() {
                        let hfti = *module
                            .tags
                            .get(htag as usize)
                            .ok_or("resume handler tag out of range")?;
                        let hfty = module
                            .module_types
                            .get(hfti as usize)
                            .ok_or("resume handler tag type")?;
                        max_out = max_out.max(words_of(&hfty.params).saturating_add(1));
                    }
                }
                let max_out_words = u16::try_from(max_out)
                    .map_err(|_| "x64: resume output payload exceeds u16 word cap")?;

                let catch_edge = if try_table_depth > 0
                    && let Some(tf) = frames.iter().rev().find(|f| f.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let catch_vr = b.push_pool(&cargs)?;
                    Some((catch_bb, catch_vr))
                } else {
                    None
                };

                let status = b.emit(
                    Ty::I32,
                    Op::ContResume {
                        kind,
                        cont_ty,
                        cont,
                        args,
                        handlers_start,
                        handlers_len,
                        max_out_words,
                        has_catch: catch_edge.is_some(),
                    },
                );

                if r.handlers.is_empty() {
                    if let Some((catch_bb, catch_vr)) = catch_edge {
                        let ok_bb = b.new_block(false)?;
                        b.terminate(Term::BranchIf {
                            cond: status,
                            then_bb: catch_bb,
                            then_args: catch_vr,
                            else_bb: ok_bb,
                            else_args: ValRange::EMPTY,
                        });
                        b.add_pred(catch_bb);
                        b.add_pred(ok_bb);
                        b.cur_bb = ok_bb;
                    }
                } else {
                    let resume_bb = b.cur_bb;
                    let ok_bb = b.new_block(false)?;
                    let unreach_bb = b.new_block(false)?;
                    let mut targets = Vec::with_capacity(
                        1 + r.handlers.len() + usize::from(catch_edge.is_some()),
                    );
                    let mut unique_edges = Vec::with_capacity(targets.capacity() + 1);
                    targets.push((ok_bb, ValRange::EMPTY));
                    unique_edges.push((ok_bb, ValRange::EMPTY));
                    b.add_pred(ok_bb);

                    for &(htag, label_opt) in &r.handlers {
                        if let Some(label) = label_opt {
                            let h_bb = b.new_block(false)?;
                            targets.push((h_bb, ValRange::EMPTY));
                            unique_edges.push((h_bb, ValRange::EMPTY));
                            b.add_pred(h_bb);

                            b.cur_bb = h_bb;
                            let hfti = module.tags[htag as usize] as usize;
                            let hparams = &module.module_types[hfti].params;
                            if b.ir.val_tys.len().saturating_add(hparams.len() + 1)
                                > max_ir_vals_per_fn
                            {
                                return Err(format!(
                                    "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                                ));
                            }
                            let mut vals = Vec::with_capacity(hparams.len() + 1);
                            let mut w = 1u32;
                            for &vt in hparams {
                                let ty = Ty::from_val(vt);
                                let ref_kind = module.val_ref_kind(vt);
                                vals.push(b.emit(
                                    ty,
                                    Op::ContReadResult {
                                        word_off: w,
                                        ty,
                                        ref_kind,
                                    },
                                ));
                                w += if ty == Ty::V128 { 2 } else { 1 };
                            }
                            // Trailing remaining continuation handle `(ref $cont_rem)`.
                            vals.push(b.emit(
                                Ty::I64,
                                Op::ContReadResult {
                                    word_off: w,
                                    ty: Ty::I64,
                                    ref_kind: ValRefKind::None,
                                },
                            ));
                            let tfi = frames.len() - 1 - label as usize;
                            let tf = &frames[tfi];
                            if tf.kind == FrameKind::Function {
                                let vr = b.push_pool(&vals)?;
                                b.terminate(Term::Return { vals: vr });
                            } else {
                                for &lx in scan.carried_slice(tf.carried_range) {
                                    vals.push(locals[lx as usize]);
                                }
                                let vr = b.push_pool(&vals)?;
                                let tgt = tf.target_bb;
                                b.terminate(Term::Jump {
                                    target: tgt,
                                    args: vr,
                                });
                                b.add_pred(tgt);
                            }
                        } else {
                            targets.push((unreach_bb, ValRange::EMPTY));
                        }
                    }

                    if let Some((catch_bb, catch_vr)) = catch_edge {
                        targets.push((catch_bb, catch_vr));
                        unique_edges.push((catch_bb, catch_vr));
                        b.add_pred(catch_bb);
                    }

                    unique_edges.push((unreach_bb, ValRange::EMPTY));
                    b.add_pred(unreach_bb);

                    b.cur_bb = unreach_bb;
                    b.emit_void(Op::Trap(TRAP_UNREACHABLE));
                    b.terminate(Term::Unreachable);

                    b.cur_bb = resume_bb;
                    let tid = b.ir.br_tables.len() as u32;
                    b.ir.br_tables.push(BrTableData {
                        targets,
                        default: (unreach_bb, ValRange::EMPTY),
                        unique_edges,
                    });
                    b.terminate(Term::BrTable {
                        idx: status,
                        table_idx: tid,
                    });
                    b.cur_bb = ok_bb;
                }

                if b.ir.val_tys.len().saturating_add(ft.results.len()) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                let mut w = 1u32;
                for &vt in &ft.results {
                    let ty = Ty::from_val(vt);
                    let ref_kind = module.val_ref_kind(vt);
                    let v = b.emit(
                        ty,
                        Op::ContReadResult {
                            word_off: w,
                            ty,
                            ref_kind,
                        },
                    );
                    stack.push(v);
                    w += if ty == Ty::V128 { 2 } else { 1 };
                }
            }
            0xe6 => {
                // switch $cont_ty $tag
                let Immediate::Pair(cont_ty, tag) = insn.immediate else {
                    return Err("switch immediate".into());
                };
                let ft = module.cont_func_type(cont_ty).ok_or("switch cont type")?;
                let peer_ty = match ft.params.last() {
                    Some(ValType::Ref(rt)) => match rt.heap {
                        HeapType::Defined(t) | HeapType::ExactDefined(t) => t.0,
                        _ => return Err("switch peer not cont".into()),
                    },
                    _ => return Err("switch peer missing".into()),
                };
                let peer_ft = module
                    .cont_func_type(peer_ty)
                    .ok_or("switch peer cont type")?;
                let cont = stack.pop().ok_or("switch cont")?;
                let n_args = ft
                    .params
                    .len()
                    .checked_sub(1)
                    .ok_or("switch param underflow")?;
                let at = stack
                    .len()
                    .checked_sub(n_args)
                    .ok_or("switch args underflow")?;
                let args = b.push_pool(&stack[at..])?;
                stack.truncate(at);
                let out_words = u16::try_from(
                    peer_ft
                        .params
                        .iter()
                        .map(|&vt| {
                            if Ty::from_val(vt) == Ty::V128 {
                                2u32
                            } else {
                                1u32
                            }
                        })
                        .sum::<u32>(),
                )
                .map_err(|_| "x64: switch result payload exceeds u16 word cap")?;
                if try_table_depth > 0
                    && let Some(tf) = frames.iter().rev().find(|f| f.kind == FrameKind::TryTable)
                {
                    let catch_bb = tf.try_state.as_ref().unwrap().catch_bb;
                    let tf_carried = scan.carried_slice(tf.carried_range);
                    let mut cargs = Vec::with_capacity(tf_carried.len());
                    for &lx in tf_carried {
                        cargs.push(locals[lx as usize]);
                    }
                    let catch_vr = b.push_pool(&cargs)?;
                    let status = b.emit(
                        Ty::I32,
                        Op::ContSwitch {
                            cont_ty,
                            tag,
                            cont,
                            args,
                            out_words,
                            has_catch: true,
                        },
                    );
                    let ok_bb = b.new_block(false)?;
                    b.terminate(Term::BranchIf {
                        cond: status,
                        then_bb: catch_bb,
                        then_args: catch_vr,
                        else_bb: ok_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(catch_bb);
                    b.add_pred(ok_bb);
                    b.cur_bb = ok_bb;
                } else {
                    b.emit_void(Op::ContSwitch {
                        cont_ty,
                        tag,
                        cont,
                        args,
                        out_words,
                        has_catch: false,
                    });
                }
                if b.ir.val_tys.len().saturating_add(peer_ft.params.len()) > max_ir_vals_per_fn {
                    return Err(format!(
                        "x64: function {func_index} SSA values exceed cap {max_ir_vals_per_fn}"
                    ));
                }
                let mut w = 1u32;
                for &vt in &peer_ft.params {
                    let ty = Ty::from_val(vt);
                    let ref_kind = module.val_ref_kind(vt);
                    let v = b.emit(
                        ty,
                        Op::ContReadResult {
                            word_off: w,
                            ty,
                            ref_kind,
                        },
                    );
                    stack.push(v);
                    w += if ty == Ty::V128 { 2 } else { 1 };
                }
            }
            0xfb00..=0xfb17 | 0xfb1a..=0xfb1e | 0xfb20..=0xfb24 => {
                gc::lower(&mut b, &mut stack, insn, module, imm_idx)?
            }
            0xfb18 | 0xfb19 | 0xfb25 | 0xfb26 => {
                // br_on_cast / br_on_cast_fail / br_on_cast_desc_eq / br_on_cast_desc_eq_fail
                let Immediate::Cast {
                    flags,
                    label,
                    from: _,
                    to,
                } = insn.immediate
                else {
                    return Err("br_on_cast immediate".into());
                };
                let depth = label as usize;
                let fi = frames.len() - 1 - depth;
                let desc = if op >= 0xfb25 {
                    Some(stack.pop().ok_or("br_on_cast_desc_eq desc")?)
                } else {
                    None
                };
                let r = *stack.last().ok_or("br_on_cast ref")?;
                let to_nullable = (flags & 0x02) != 0;
                let heap = GcHeapTarget::from_heap(module, to);
                let cond = if let Some(desc) = desc {
                    b.emit(
                        Ty::I32,
                        Op::RefTestDescEq {
                            val: r,
                            desc,
                            nullable: to_nullable,
                            heap,
                        },
                    )
                } else {
                    b.emit(
                        Ty::I32,
                        Op::RefTest {
                            val: r,
                            nullable: to_nullable,
                            heap,
                        },
                    )
                };
                let cmp_op = if op == 0xfb18 || op == 0xfb25 {
                    CmpOp::Ne
                } else {
                    CmpOp::Eq
                };
                let fall_bb = b.new_block(false)?;
                if frames[fi].kind == FrameKind::Function {
                    let n_res = frames[fi].results_len;
                    let ret_bb = b.new_block(false)?;
                    b.terminate(Term::CmpBranch {
                        kind: CmpBranchKind::I32Imm(cmp_op, 0),
                        a: cond,
                        b: cond,
                        then_bb: ret_bb,
                        then_args: ValRange::EMPTY,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(ret_bb);
                    b.add_pred(fall_bb);
                    b.cur_bb = ret_bb;
                    let vr = b.push_pool(&stack[stack.len() - n_res..])?;
                    b.terminate(Term::Return { vals: vr });
                    b.cur_bb = fall_bb;
                } else {
                    let args_r = build_branch_args(&mut b, &stack, &locals, &frames[fi])?;
                    let target = frames[fi].target_bb;
                    b.terminate(Term::CmpBranch {
                        kind: CmpBranchKind::I32Imm(cmp_op, 0),
                        a: cond,
                        b: cond,
                        then_bb: target,
                        then_args: args_r,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(target);
                    b.add_pred(fall_bb);
                    b.cur_bb = fall_bb;
                }
            }
            0xd4 => {
                // ref.as_non_null: traps with TRAP_INDIRECT_CALL (mapped to NullReference) if 0.
                let r = *stack.last().ok_or("ref.as_non_null")?;
                if b.as_i64(r) == Some(0) {
                    b.emit_void(Op::Trap(TRAP_INDIRECT_CALL));
                    b.terminate(Term::Unreachable);
                    frames.last_mut().unwrap().unreachable = true;
                } else {
                    let trap_bb = b.new_block(false)?;
                    let ok_bb = b.new_block(false)?;
                    b.terminate(Term::CmpBranch {
                        kind: CmpBranchKind::I64Imm(CmpOp::Eq, 0),
                        a: r,
                        b: r,
                        then_bb: trap_bb,
                        then_args: ValRange::EMPTY,
                        else_bb: ok_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(trap_bb);
                    b.add_pred(ok_bb);
                    b.cur_bb = trap_bb;
                    b.emit_void(Op::Trap(TRAP_INDIRECT_CALL));
                    b.terminate(Term::Unreachable);
                    b.cur_bb = ok_bb;
                }
            }
            0xd5 | 0xd6 => {
                // br_on_null / br_on_non_null
                let depth = imm_idx()? as usize;
                let fi = frames.len() - 1 - depth;
                let fall_bb = b.new_block(false)?;
                let (r, cmp_op, taken_ret_vals, taken_branch_args) = if op == 0xd5 {
                    let r = stack.pop().ok_or("br_on_null ref")?;
                    if frames[fi].kind == FrameKind::Function {
                        let n_res = frames[fi].results_len;
                        let rv = stack[stack.len() - n_res..].to_vec();
                        (r, CmpOp::Eq, Some(rv), ValRange::EMPTY)
                    } else {
                        let args_r = build_branch_args(&mut b, &stack, &locals, &frames[fi])?;
                        (r, CmpOp::Eq, None, args_r)
                    }
                } else {
                    let r = *stack.last().ok_or("br_on_non_null ref")?;
                    if frames[fi].kind == FrameKind::Function {
                        let n_res = frames[fi].results_len;
                        let rv = stack[stack.len() - n_res..].to_vec();
                        stack.pop();
                        (r, CmpOp::Ne, Some(rv), ValRange::EMPTY)
                    } else {
                        let args_r = build_branch_args(&mut b, &stack, &locals, &frames[fi])?;
                        stack.pop();
                        (r, CmpOp::Ne, None, args_r)
                    }
                };
                if let Some(ret_vals) = taken_ret_vals {
                    let ret_bb = b.new_block(false)?;
                    b.terminate(Term::CmpBranch {
                        kind: CmpBranchKind::I64Imm(cmp_op, 0),
                        a: r,
                        b: r,
                        then_bb: ret_bb,
                        then_args: ValRange::EMPTY,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(ret_bb);
                    b.add_pred(fall_bb);
                    b.cur_bb = ret_bb;
                    let vr = b.push_pool(&ret_vals)?;
                    b.terminate(Term::Return { vals: vr });
                    b.cur_bb = fall_bb;
                } else {
                    let target = frames[fi].target_bb;
                    b.terminate(Term::CmpBranch {
                        kind: CmpBranchKind::I64Imm(cmp_op, 0),
                        a: r,
                        b: r,
                        then_bb: target,
                        then_args: taken_branch_args,
                        else_bb: fall_bb,
                        else_args: ValRange::EMPTY,
                    });
                    b.add_pred(target);
                    b.add_pred(fall_bb);
                    b.cur_bb = fall_bb;
                }
                if op == 0xd5 {
                    // br_on_null fallthrough keeps the non-null reference on the stack.
                    stack.push(r);
                }
            }
            0x28..=0x40
            | 0xfc08..=0xfc11
            | 0xfd00..=0xfd0b
            | 0xfd54..=0xfd5d
            | 0xfe00..=0xfe03
            | 0xfe10..=0xfe4e => {
                memory::lower(&mut b, &mut stack, insn, module, &mut frames, imm_idx)?
            }
            0x41..=0xc4 | 0xfc00..=0xfc07 | 0xfc13..=0xfc16 => {
                numeric::lower(&mut b, &mut stack, insn)?
            }
            0xfa00..=0xfa13 | 0xfd0c..=0xfd53 | 0xfd5e..=0xfdff => {
                simd::lower(&mut b, &mut stack, insn, imm_idx)?
            }
            _ => {
                return Err(format!(
                    "fn {func_index} pc {pc}: unsupported opcode {op:#x}"
                ));
            }
        }
    }

    let mut ir = b.ir;
    if opt {
        optimize_ir_with_budget_and_scratch(&mut ir, budget, opt_scratch)?;
    }
    if ir.uses_gc {
        ir.recompute_val_ref_kinds(module);
    }
    Ok(ir)
}

use super::{BlockId, CmpOp, FloatBinOp, FloatUnOp, Op, Res, Ty, Val, ValRange, ValRefKind};
use crate::x64::module::{GcCompositeInfo, GcRefFamily, MAX_VAL_POOL_PER_FN, X64Module};

#[derive(Clone, Copy, Debug)]
pub struct Inst {
    pub res: Option<Val>,
    pub op: Op,
}

#[derive(Clone, Copy, Debug)]
pub enum CmpBranchKind {
    I32(CmpOp),
    I32Imm(CmpOp, i32),
    I64(CmpOp),
    I64Imm(CmpOp, i32),
    F32(CmpOp),
    F64(CmpOp),
}

#[derive(Clone, Copy, Debug)]
pub enum Term {
    Jump {
        target: BlockId,
        args: ValRange,
    },
    BranchIf {
        cond: Val,
        then_bb: BlockId,
        then_args: ValRange,
        else_bb: BlockId,
        else_args: ValRange,
    },
    CmpBranch {
        kind: CmpBranchKind,
        a: Val,
        b: Val, // unused for *Imm
        then_bb: BlockId,
        then_args: ValRange,
        else_bb: BlockId,
        else_args: ValRange,
    },
    BrTable {
        idx: Val,
        table_idx: u32,
    },
    Return {
        vals: ValRange,
    },
    ReturnCall {
        func: u32,
        args: ValRange,
    },
    ReturnCallIndirect {
        ci_id: u32,
        idx: Val,
        args: ValRange,
    },
    /// Direct call inside a `try_table`; normal returns populate `ok_bb.params`, Wasm exceptions branch to `catch_bb(catch_args)`.
    CallCatch {
        func: u32,
        args: ValRange,
        ok_bb: BlockId,
        catch_bb: BlockId,
        catch_args: ValRange,
    },
    /// Indirect call inside a `try_table`; normal returns populate `ok_bb.params`, Wasm exceptions branch to `catch_bb(catch_args)`.
    CallIndirectCatch {
        ci_id: u32,
        idx: Val,
        args: ValRange,
        ok_bb: BlockId,
        catch_bb: BlockId,
        catch_args: ValRange,
    },
    /// Unwinds out of the current function with `INTERNAL_EXN_SIGNAL` (`0xff`) for an active Wasm exception.
    ThrowActive,
    Unreachable,
}

impl Term {
    pub fn for_each_use(&self, pool: &[Val], tables: &[BrTableData], mut f: impl FnMut(Val)) {
        fn emit_range(pool: &[Val], r: ValRange, f: &mut impl FnMut(Val)) {
            for &v in &pool[r.start as usize..r.start as usize + r.len as usize] {
                f(v);
            }
        }
        match *self {
            Term::Jump { args, .. } => emit_range(pool, args, &mut f),
            Term::BranchIf {
                cond,
                then_args,
                else_args,
                ..
            } => {
                f(cond);
                emit_range(pool, then_args, &mut f);
                emit_range(pool, else_args, &mut f);
            }
            Term::CmpBranch {
                kind,
                a,
                b,
                then_args,
                else_args,
                ..
            } => {
                f(a);
                if !matches!(
                    kind,
                    CmpBranchKind::I32Imm(_, _) | CmpBranchKind::I64Imm(_, _)
                ) {
                    f(b);
                }
                emit_range(pool, then_args, &mut f);
                emit_range(pool, else_args, &mut f);
            }
            Term::BrTable { idx, table_idx } => {
                f(idx);
                let bt = &tables[table_idx as usize];
                for &(_, args) in &bt.unique_edges {
                    emit_range(pool, args, &mut f);
                }
            }
            Term::Return { vals } => emit_range(pool, vals, &mut f),
            Term::ReturnCall { args, .. } => emit_range(pool, args, &mut f),
            Term::ReturnCallIndirect { idx, args, .. } => {
                f(idx);
                emit_range(pool, args, &mut f);
            }
            Term::CallCatch {
                args, catch_args, ..
            } => {
                emit_range(pool, args, &mut f);
                emit_range(pool, catch_args, &mut f);
            }
            Term::CallIndirectCatch {
                idx,
                args,
                catch_args,
                ..
            } => {
                f(idx);
                emit_range(pool, args, &mut f);
                emit_range(pool, catch_args, &mut f);
            }
            Term::ThrowActive | Term::Unreachable => {}
        }
    }

    pub fn for_each_succ(&self, tables: &[BrTableData], mut f: impl FnMut(BlockId)) {
        match *self {
            Term::Jump { target, .. } => f(target),
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => {
                f(then_bb);
                f(else_bb);
            }
            Term::BrTable { table_idx, .. } => {
                let bt = &tables[table_idx as usize];
                for &(bb, _) in &bt.unique_edges {
                    f(bb);
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                f(ok_bb);
                f(catch_bb);
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }
}

#[derive(Clone)]
pub struct BrTableData {
    /// Raw dispatch entries in table-index order (used only for dispatch codegen).
    pub targets: Vec<(BlockId, ValRange)>,
    pub default: (BlockId, ValRange),
    /// Deduplicated `(target_bb, args)` edges across `targets` + `default` (used by liveness, CFG, and DCE).
    pub unique_edges: Vec<(BlockId, ValRange)>,
}

#[derive(Clone)]
pub struct Block {
    pub params: Vec<Val>,
    pub insts: Vec<Inst>,
    pub term: Term,
    pub is_loop_header: bool,
    pub preds: u32,
}

impl Block {
    pub(super) fn new(is_loop_header: bool) -> Self {
        Self {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::Unreachable,
            is_loop_header,
            preds: 0,
        }
    }
}

/// Bitwise/unsigned-byte combine applied between two `i8x16.eq` results inside `Op::Avx2ByteMask32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ByteMaskCombine {
    None,
    And,
    Or,
    Xor,
    MinU,
    MaxU,
}

/// Elementwise operation inside a widened 256-bit/512-bit `Op::SlpWideChain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideStepOp {
    F32Add,
    F32Sub,
    F32Mul,
    F32Div,
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
    I32Add,
    I32Sub,
    I32Mul,
    I64Add,
    I64Sub,
    VAnd,
    VOr,
    VXor,
    /// Wasm 3.0 relaxed FMA: `+(a * b) + c` / `-(a * b) + c`.
    F32Madd,
    F32Nmadd,
    F64Madd,
    F64Nmadd,
    /// NaN canonicalization `bitselect(x, qnan, x == x)` (`dst = isnan(dst) ? rhs : dst`).
    F32CanonNan,
    F64CanonNan,
}

impl WideStepOp {
    #[inline]
    pub const fn is_commutative(self) -> bool {
        matches!(
            self,
            Self::F32Add
                | Self::F32Mul
                | Self::F64Add
                | Self::F64Mul
                | Self::I32Add
                | Self::I32Mul
                | Self::I64Add
                | Self::VAnd
                | Self::VOr
                | Self::VXor
        )
    }

    #[inline]
    pub const fn supports_mem_rhs(self) -> bool {
        matches!(
            self,
            Self::F32Add
                | Self::F32Sub
                | Self::F32Mul
                | Self::F32Div
                | Self::F64Add
                | Self::F64Sub
                | Self::F64Mul
                | Self::F64Div
                | Self::I32Add
                | Self::I32Sub
                | Self::I32Mul
                | Self::I64Add
                | Self::I64Sub
                | Self::VAnd
                | Self::VOr
                | Self::VXor
        )
    }

    #[inline]
    pub const fn is_fma(self) -> bool {
        matches!(
            self,
            Self::F32Madd | Self::F32Nmadd | Self::F64Madd | Self::F64Nmadd
        )
    }

    #[inline]
    pub const fn is_canon_nan(self) -> bool {
        matches!(self, Self::F32CanonNan | Self::F64CanonNan)
    }
}

/// Single step in a 2-slot (`0` = `SCRATCH_FP1`, `1` = `SCRATCH_FP2`) widened SIMD micro-program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideStep {
    /// Load contiguous `16 * chunks` bytes from `args[1 + load_idx] + offset` into `dst_slot`.
    Load {
        dst_slot: u8,
        load_idx: u8,
        offset: u32,
    },
    /// Broadcast 128-bit `V128` SSA value `args[1 + n_loads + bcast_idx]` across all 128-bit lanes.
    Broadcast { dst_slot: u8, bcast_idx: u8 },
    /// Binary elementwise op `dst_slot = op(lhs_slot, rhs_slot)` (also `CanonNan`: `dst_slot == lhs_slot`).
    Bin {
        op: WideStepOp,
        dst_slot: u8,
        lhs_slot: u8,
        rhs_slot: u8,
    },
    /// Binary elementwise op with contiguous memory RHS: `dst_slot = op(lhs_slot, mem[load_idx + offset])`.
    BinMem {
        op: WideStepOp,
        dst_slot: u8,
        lhs_slot: u8,
        load_idx: u8,
        offset: u32,
    },
    /// Relaxed FMA with memory multiplicand: `acc_slot = ±(a_slot * mem[load_idx + offset]) + acc_slot`.
    TerMem {
        op: WideStepOp,
        acc_slot: u8,
        a_slot: u8,
        load_idx: u8,
        offset: u32,
    },
}

/// Metadata for one `Op::SlpWideChain` stored on `IrFunc::wide_chains`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WideChainDesc {
    /// `2` (`32 B`, `YMM`) or `4` (`64 B`, `ZMM` on `x64-v4`, 2×`YMM` on `x64-v3`).
    pub chunks: u8,
    /// `true` iff original stores executed in descending chunk order (preserved by overlap fallback).
    pub descending: bool,
    /// `true` iff any original store preceded a load (requires runtime overlap guard on non-identical bases).
    pub need_overlap_check: bool,
    /// `true` iff original loads all preceded all stores (`chunks == 2`, `!uses_fma`, non-identical base):
    /// scalar/128-bit backends compute both chunks before storing either to preserve exact overlap semantics.
    pub buffer_all_loads: bool,
    /// `true` iff `steps` contains `F32CanonNan` or `F64CanonNan`.
    pub uses_canon_nan: bool,
    /// Base byte offset of `dst` (lowest chunk; chunks span `dst_off .. dst_off + 16*chunks`).
    pub dst_off: u32,
    /// Number of load address `Val`s in `args[1 .. 1 + n_loads]`.
    pub n_loads: u8,
    /// Number of broadcast `V128` `Val`s in `args[1 + n_loads .. 1 + n_loads + n_bcasts]`.
    pub n_bcasts: u8,
    /// Slot (`0` or `1`) holding the final wide result to store to `[dst + dst_off]`.
    pub result_slot: u8,
    /// Base byte offset of each load stream `0..n_loads` (for runtime overlap checks).
    pub load_offs: Vec<u32>,
    /// Straight-line 2-slot wide micro-program.
    pub steps: Vec<WideStep>,
}

/// Maximum virtual vector registers available inside `OuterSimdLoopDesc` (`0..12`).
/// Reserved control regs are `12` (`v_it`), `13` (`v_active` / `v_ones`), `14..15` (scratch).
pub const MAX_OUTER_SIMD_VREGS: u8 = 12;

/// Single vector micro-op inside an outer-vectorized pure `f32` nested loop (`Op::SimdOuterLoop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OuterSimdStep {
    /// Broadcast `f32` constant `desc.const_f32s[const_idx]` to all lanes of `dst`.
    BcastConst { dst: u8, const_idx: u8 },
    /// Convert current chunk lane indices `[px + 0, ..., px + W - 1]` to `f32` in `dst`.
    CvtPxToF32 { dst: u8, signed: bool },
    /// Copy vector register `src` to `dst`.
    Move { dst: u8, src: u8 },
    /// Exact IEEE-754 elementwise binary `f32` op (`Add`, `Sub`, `Mul`, `Div`; NO FMA).
    F32Bin {
        op: FloatBinOp,
        dst: u8,
        lhs: u8,
        rhs: u8,
    },
    /// Exact IEEE-754 elementwise unary `f32` op (`Neg`, `Abs`, `Sqrt`).
    F32Un { op: FloatUnOp, dst: u8, src: u8 },
    /// Early-exit FP comparison mask update:
    /// - If `break_on_true`: lanes where `lhs <cop> rhs` is TRUE exit (`active &= !(lhs <cop> rhs)`).
    /// - Else: lanes where `lhs <cop> rhs` is FALSE exit (`active &= (lhs <cop> rhs)`).
    ///
    /// If all lanes become inactive, break out of the inner vector loop immediately;
    /// otherwise increment `v_it` by `delta_after` (wrapping `i32`) on all remaining active lanes.
    BreakIf {
        cop: CmpOp,
        break_on_true: bool,
        lhs: u8,
        rhs: u8,
        delta_after: i32,
    },
}

/// Metadata for one `Op::SimdOuterLoop` stored on `IrFunc::outer_simd_loops`.
///
/// Computes the exact wrapping `i32` sum of an inner pure `f32` early-exit counted loop
/// over `px in [start_px, end_px)` (unsigned, `start_px <= end_px`, and when `CvtPxToF32`
/// uses unsigned conversion, `end_px <= i32::MAX` so signed/unsigned lane conversion matches).
/// `args` layout: `[start_px: I32, end_px: I32, f32_arg_0: F32, ..., f32_arg_{n-1}: F32]`.
/// Runtime `f32_arg_k` (`0..n_f32_args`) are pre-broadcast once before the outer loop into vreg `k`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OuterSimdLoopDesc {
    /// Number of runtime `F32` args in `args[2..]` (pre-broadcast into vregs `0..n_f32_args`).
    pub n_f32_args: u8,
    /// Number of virtual vector regs used (`n_f32_args <= n_vregs <= MAX_OUTER_SIMD_VREGS`).
    pub n_vregs: u8,
    /// Compile-time `f32` constants (raw IEEE-754 bits) referenced by `BcastConst`.
    pub const_f32s: Vec<u32>,
    /// Initial per-lane `i32` iteration value added to active lanes before the inner loop.
    pub base_it: i32,
    /// Exact constant number of inner loop trips (`>= 1`).
    pub inner_trips: u32,
    /// One-time outer-loop-invariant const broadcasts run once before the outer chunk loop.
    pub init_steps: Vec<OuterSimdStep>,
    /// Per-chunk pre-inner vector steps (e.g. `px -> cx` and initial inner state).
    pub pre_steps: Vec<OuterSimdStep>,
    /// Inner loop body steps (executed up to `inner_trips` times until all lanes exit).
    pub inner_steps: Vec<OuterSimdStep>,
    /// End-of-iteration parallel copies `(dst_state_vreg, next_vreg)` applied after `inner_steps`.
    pub backedge_copies: Vec<(u8, u8)>,
}

#[derive(Clone)]
pub struct IrFunc {
    pub func_index: usize,
    pub memory64: bool,
    pub uses_gc: bool,
    /// Per-function Store interprocedural context-effect bitmask (`CTX_FLAG_*`):
    /// - bit 0 (`CTX_FLAG_TAIL_SWITCH`): callee can finish in a different Store instance via tail calls.
    /// - bit 1 (`CTX_FLAG_CLOBBERS_MEM_REGS`): callee can transitively execute a cross-module or
    ///   indirect call, clobbering `R13`/`R14` in memoryless modules.
    pub context_switching_funcs: Option<std::sync::Arc<[u8]>>,
    pub params: Vec<Val>,
    pub result_tys: Vec<Ty>,
    pub val_tys: Vec<Ty>,
    /// Parallel to `val_tys` when `uses_gc == true` (empty when `!uses_gc` for zero non-GC overhead).
    pub val_ref_kinds: Vec<ValRefKind>,
    pub blocks: Vec<Block>,
    pub val_pool: Vec<Val>,
    pub v128_consts: Vec<[u8; 16]>,
    pub br_tables: Vec<BrTableData>,
    /// Flat handler table `(local_tag_idx, is_switch)` indexed by `Op::ContResume`.
    pub cont_handlers: Vec<(u32, bool)>,
    pub wide_chains: Vec<WideChainDesc>,
    pub outer_simd_loops: Vec<OuterSimdLoopDesc>,
    pub needs_stack_check: bool,
    /// Extra native stack headroom reserved by a stack-check-retaining caller on behalf of
    /// direct stack-check-elided callees (Step 8a).
    pub elided_callee_stack_bytes: i32,
    /// Early-prune state set by `prune_early_block_params` (`0` = not early-pruned / mutated by
    /// inlining, `1` = CFG compacted & params pruned with changes so Stage 2 still needs one
    /// `optimize_ir` pass, `2` = CFG compacted & params pruned with zero changes).
    pub early_pruned: u8,
}

/// Store interprocedural flag: direct callee can finish in a different Store instance via tail calls.
pub const CTX_FLAG_TAIL_SWITCH: u8 = 1 << 0;
/// Store interprocedural flag: direct callee can transitively run a cross-module or indirect call,
/// overwriting `R13`/`R14` (`mem0_len`/`mem0_base`) without saving/restoring them in memoryless modules.
pub const CTX_FLAG_CLOBBERS_MEM_REGS: u8 = 1 << 1;

impl IrFunc {
    pub fn callee_may_switch_context(&self, f: u32) -> bool {
        self.context_switching_funcs
            .as_deref()
            .and_then(|known| known.get(f as usize))
            .map(|&flags| (flags & CTX_FLAG_TAIL_SWITCH) != 0)
            .unwrap_or(true)
    }

    pub fn callee_may_clobber_mem_regs(&self, f: u32) -> bool {
        self.context_switching_funcs
            .as_deref()
            .and_then(|known| known.get(f as usize))
            .map(|&flags| (flags & CTX_FLAG_CLOBBERS_MEM_REGS) != 0)
            .unwrap_or(true)
    }

    /// Fallibly clones the entire `IrFunc` using `try_reserve_exact` on all owned buffers,
    /// returning `None` on allocation failure so optional incremental cache work can fall back cleanly.
    pub fn try_clone(&self) -> Option<Self> {
        fn try_copy<T: Copy>(src: &[T]) -> Option<Vec<T>> {
            let mut out = Vec::new();
            out.try_reserve_exact(src.len()).ok()?;
            out.extend_from_slice(src);
            Some(out)
        }
        let params = try_copy(&self.params)?;
        let result_tys = try_copy(&self.result_tys)?;
        let val_tys = try_copy(&self.val_tys)?;
        let val_ref_kinds = try_copy(&self.val_ref_kinds)?;
        let val_pool = try_copy(&self.val_pool)?;
        let v128_consts = try_copy(&self.v128_consts)?;
        let cont_handlers = try_copy(&self.cont_handlers)?;

        let mut blocks = Vec::new();
        blocks.try_reserve_exact(self.blocks.len()).ok()?;
        for bb in &self.blocks {
            blocks.push(Block {
                params: try_copy(&bb.params)?,
                insts: try_copy(&bb.insts)?,
                term: bb.term,
                is_loop_header: bb.is_loop_header,
                preds: bb.preds,
            });
        }

        let mut br_tables = Vec::new();
        br_tables.try_reserve_exact(self.br_tables.len()).ok()?;
        for bt in &self.br_tables {
            br_tables.push(BrTableData {
                targets: try_copy(&bt.targets)?,
                default: bt.default,
                unique_edges: try_copy(&bt.unique_edges)?,
            });
        }

        let mut wide_chains = Vec::new();
        wide_chains.try_reserve_exact(self.wide_chains.len()).ok()?;
        for wc in &self.wide_chains {
            wide_chains.push(WideChainDesc {
                chunks: wc.chunks,
                descending: wc.descending,
                need_overlap_check: wc.need_overlap_check,
                buffer_all_loads: wc.buffer_all_loads,
                uses_canon_nan: wc.uses_canon_nan,
                dst_off: wc.dst_off,
                n_loads: wc.n_loads,
                n_bcasts: wc.n_bcasts,
                result_slot: wc.result_slot,
                load_offs: try_copy(&wc.load_offs)?,
                steps: try_copy(&wc.steps)?,
            });
        }

        let mut outer_simd_loops = Vec::new();
        outer_simd_loops
            .try_reserve_exact(self.outer_simd_loops.len())
            .ok()?;
        for ol in &self.outer_simd_loops {
            outer_simd_loops.push(OuterSimdLoopDesc {
                n_f32_args: ol.n_f32_args,
                n_vregs: ol.n_vregs,
                const_f32s: try_copy(&ol.const_f32s)?,
                base_it: ol.base_it,
                inner_trips: ol.inner_trips,
                init_steps: try_copy(&ol.init_steps)?,
                pre_steps: try_copy(&ol.pre_steps)?,
                inner_steps: try_copy(&ol.inner_steps)?,
                backedge_copies: try_copy(&ol.backedge_copies)?,
            });
        }

        Some(Self {
            func_index: self.func_index,
            memory64: self.memory64,
            context_switching_funcs: self.context_switching_funcs.clone(),
            uses_gc: self.uses_gc,
            params,
            result_tys,
            val_tys,
            val_ref_kinds,
            blocks,
            val_pool,
            v128_consts,
            br_tables,
            cont_handlers,
            wide_chains,
            outer_simd_loops,
            needs_stack_check: self.needs_stack_check,
            elided_callee_stack_bytes: self.elided_callee_stack_bytes,
            early_pruned: self.early_pruned,
        })
    }

    #[inline]
    pub fn val_ref_kind(&self, v: Val) -> ValRefKind {
        if !self.uses_gc {
            return ValRefKind::None;
        }
        self.val_ref_kinds
            .get(v.0 as usize)
            .copied()
            .unwrap_or(ValRefKind::None)
    }

    /// Deterministically computes exact `ValRefKind` for every SSA value in `self` from
    /// function signatures, GC/table/global/exception metadata, and CFG edges.
    pub fn recompute_val_ref_kinds(&mut self, module: &X64Module) {
        if !self.uses_gc {
            self.val_ref_kinds.clear();
            return;
        }
        let n_vals = self.val_tys.len();
        let mut rk = vec![ValRefKind::None; n_vals];
        if let Some(fty) = module.func_type(self.func_index) {
            for (&pv, &vt) in self.params.iter().zip(&fty.params) {
                rk[pv.0 as usize] = module.val_ref_kind(vt);
            }
        }
        let table_rk = |tbl: u32| -> ValRefKind {
            if let Some(meta) = module.dyn_tables.get(&tbl) {
                match meta.ref_family {
                    GcRefFamily::Any => ValRefKind::GcRef,
                    GcRefFamily::Extern => ValRefKind::ExternRef,
                    GcRefFamily::Func | GcRefFamily::Exn | GcRefFamily::Cont => ValRefKind::None,
                }
            } else if module.mut_extern_tables.contains_key(&tbl) {
                ValRefKind::ExternRef
            } else {
                ValRefKind::None
            }
        };
        for bb in &self.blocks {
            for inst in &bb.insts {
                match inst.op {
                    Op::GcNull
                    | Op::GcConstI31(_)
                    | Op::RefI31(_)
                    | Op::AnyConvertExtern(_)
                    | Op::StructNew { .. }
                    | Op::StructNewDefault(_)
                    | Op::StructNewDesc { .. }
                    | Op::StructNewDefaultDesc { .. }
                    | Op::RefGetDesc { .. }
                    | Op::ArrayNew { .. }
                    | Op::ArrayNewDefault { .. }
                    | Op::ArrayNewFixed { .. }
                    | Op::ArrayNewData { .. }
                    | Op::ArrayNewElem { .. } => {
                        if let Some(r) = inst.res {
                            rk[r.0 as usize] = ValRefKind::GcRef;
                        }
                    }
                    Op::ExternNull | Op::ExternConstI31(_) | Op::ExternConvertAny(_) => {
                        if let Some(r) = inst.res {
                            rk[r.0 as usize] = ValRefKind::ExternRef;
                        }
                    }
                    Op::RefCast { heap, .. } | Op::RefCastDescEq { heap, .. } => {
                        if let Some(r) = inst.res {
                            rk[r.0 as usize] = heap.ref_kind();
                        }
                    }
                    Op::StructGet { ty, field, .. } => {
                        if let Some(r) = inst.res
                            && let GcCompositeInfo::Struct { ref fields, .. } =
                                module.gc_type(ty).composite
                            && let Some(f) = fields.get(field as usize)
                        {
                            rk[r.0 as usize] = X64Module::storage_ref_kind(f.storage);
                        }
                    }
                    Op::ArrayGet { ty, .. } => {
                        if let Some(r) = inst.res
                            && let GcCompositeInfo::Array { elem, .. } =
                                module.gc_type(ty).composite
                        {
                            rk[r.0 as usize] = X64Module::storage_ref_kind(elem);
                        }
                    }
                    Op::GlobalGet(g) => {
                        if let Some(r) = inst.res
                            && let Some(&(vt, _)) = module.globals.get(g as usize)
                        {
                            rk[r.0 as usize] = module.val_ref_kind(vt);
                        }
                    }
                    Op::TableGet { table, .. } => {
                        if let Some(r) = inst.res {
                            rk[r.0 as usize] = table_rk(table);
                        }
                    }
                    Op::ExnGetPayload { tag, field, .. } => {
                        if let Some(r) = inst.res
                            && let Some(&fti) = module.tags.get(tag as usize)
                            && let Some(&vt) =
                                module.module_types[fti as usize].params.get(field as usize)
                        {
                            rk[r.0 as usize] = module.val_ref_kind(vt);
                        }
                    }
                    Op::Call { func, rets, .. } => {
                        if let Some(fty) = module.func_type(func as usize) {
                            for (&rv, &vt) in self.pool_slice(rets).iter().zip(&fty.results) {
                                rk[rv.0 as usize] = module.val_ref_kind(vt);
                            }
                        }
                    }
                    Op::CallIndirect { ci_id, rets, .. } => {
                        if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                            && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                        {
                            for (&rv, &vt) in self.pool_slice(rets).iter().zip(&fty.results) {
                                rk[rv.0 as usize] = module.val_ref_kind(vt);
                            }
                        }
                    }
                    Op::ContReadResult { ref_kind, .. } => {
                        if let Some(r) = inst.res {
                            rk[r.0 as usize] = ref_kind;
                        }
                    }
                    _ => {}
                }
            }
            match bb.term {
                Term::CallCatch { func, ok_bb, .. } => {
                    if let Some(fty) = module.func_type(func as usize) {
                        for (&pv, &vt) in self.blocks[ok_bb.0 as usize]
                            .params
                            .iter()
                            .zip(&fty.results)
                        {
                            rk[pv.0 as usize] = module.val_ref_kind(vt);
                        }
                    }
                }
                Term::CallIndirectCatch { ci_id, ok_bb, .. } => {
                    if let Some(ci) = module.ci_sigs.get(ci_id as usize)
                        && let Some(fty) = module.module_types.get(ci.type_idx as usize)
                    {
                        for (&pv, &vt) in self.blocks[ok_bb.0 as usize]
                            .params
                            .iter()
                            .zip(&fty.results)
                        {
                            rk[pv.0 as usize] = module.val_ref_kind(vt);
                        }
                    }
                }
                _ => {}
            }
        }
        // Propagate through Copy, Select, CmpSelect, and CFG block-parameter edges to fixpoint.
        let mut changed = true;
        let mut iters = 0usize;
        while changed && iters < 64 {
            changed = false;
            iters += 1;
            let prop_edge = |rk: &mut [ValRefKind],
                             target: BlockId,
                             args: ValRange,
                             pool: &[Val],
                             blocks: &[Block]|
             -> bool {
                let mut ch = false;
                let av = &pool[args.start as usize..args.start as usize + args.len as usize];
                for (&a, &p) in av.iter().zip(&blocks[target.0 as usize].params) {
                    let next = rk[p.0 as usize].merge(rk[a.0 as usize]);
                    if next != rk[p.0 as usize] {
                        rk[p.0 as usize] = next;
                        ch = true;
                    }
                }
                ch
            };
            for bb in &self.blocks {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        let next = match inst.op {
                            Op::Copy(a) => rk[r.0 as usize].merge(rk[a.0 as usize]),
                            Op::Select { a, b, .. } | Op::CmpSelect { tv: a, fv: b, .. } => {
                                rk[r.0 as usize].merge(rk[a.0 as usize].merge(rk[b.0 as usize]))
                            }
                            _ => rk[r.0 as usize],
                        };
                        if next != rk[r.0 as usize] {
                            rk[r.0 as usize] = next;
                            changed = true;
                        }
                    }
                }
                match bb.term {
                    Term::Jump { target, args } => {
                        changed |= prop_edge(&mut rk, target, args, &self.val_pool, &self.blocks);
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
                        changed |=
                            prop_edge(&mut rk, then_bb, then_args, &self.val_pool, &self.blocks);
                        changed |=
                            prop_edge(&mut rk, else_bb, else_args, &self.val_pool, &self.blocks);
                    }
                    Term::BrTable { table_idx, .. } => {
                        let bt = &self.br_tables[table_idx as usize];
                        for &(target, args) in &bt.unique_edges {
                            changed |=
                                prop_edge(&mut rk, target, args, &self.val_pool, &self.blocks);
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
                        changed |=
                            prop_edge(&mut rk, catch_bb, catch_args, &self.val_pool, &self.blocks);
                    }
                    Term::Return { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::ThrowActive
                    | Term::Unreachable => {}
                }
            }
        }
        self.val_ref_kinds = rk;
    }

    pub fn push_val(&mut self, ty: Ty) -> Val {
        let id = self.val_tys.len() as u32;
        self.val_tys.push(ty);
        if self.uses_gc {
            self.val_ref_kinds.push(ValRefKind::None);
        }
        Val(id)
    }

    pub fn push_pool(&mut self, vals: &[Val]) -> Res<ValRange> {
        self.push_pool_with_cap(vals, MAX_VAL_POOL_PER_FN)
    }

    pub fn push_pool_with_cap(
        &mut self,
        vals: &[Val],
        max_val_pool_per_fn: usize,
    ) -> Res<ValRange> {
        let new_len = self.val_pool.len().saturating_add(vals.len());
        if new_len > max_val_pool_per_fn {
            return Err(format!(
                "x64: function {} val_pool ({new_len}) exceeds cap {max_val_pool_per_fn}",
                self.func_index
            ));
        }
        let start =
            u32::try_from(self.val_pool.len()).map_err(|_| "x64: val_pool exceeded u32::MAX")?;
        let len = u32::try_from(vals.len()).map_err(|_| "x64: val range exceeded u32::MAX")?;
        let _ = start.checked_add(len).ok_or("x64: val_pool overflow")?;
        self.val_pool.extend_from_slice(vals);
        Ok(ValRange { start, len })
    }

    #[inline]
    pub fn pool_slice(&self, r: ValRange) -> &[Val] {
        &self.val_pool[r.start as usize..r.start as usize + r.len as usize]
    }
}

//! SSA IR -> x86-64 machine code lowering.
//!
//! Register conventions:
//! - Pinned: `R15 = Ctx*`, `R14 = mem_base`, `R13 = mem_len`, `R12 = pinned_global` (optional).
//! - Scratch (never allocated by regalloc):
//!   - `R11` / `Xmm15`: primary scratch, trap return code (`R11d`), and parallel-move cycle break.
//!   - `R10` / `Xmm14`: secondary scratch and parallel-move memory-to-memory copy temporary.
//! - Unified typed internal Wasm call ABI (`regalloc::layout_args` / `layout_rets`):
//!   - GP args: `Rdi, Rsi, Rdx, Rcx, R8, R9`, overflow on caller stack (8-byte aligned scalars, 16-byte aligned V128).
//!   - FP/V128 args: `Xmm0..Xmm7`, overflow on caller stack.
//!   - Trap return: `R11d` (`0` = ok, `1..22` = trap code).
//!   - GP results: `Rax, Rdx, Rcx, Rsi, Rdi, R8, R9`; FP/V128 results: `Xmm0..Xmm7`;
//!     overflow multi-value results stored into caller-owned stack buffer via `[r15 + OFF_RET_SPILL_PTR]`.

use crate::x64::asm::{Asm, Gp, Label, Xmm};
use crate::x64::ir::{IrFunc, Val, ValRange};
use crate::x64::module::X64Module;
use crate::x64::regalloc::{AllocResult, CALL_GP_ARGS};
use crate::x64::{CtxLayout, RodataConsts};
use gc::{ColdGcAllocStub, GcAllocBatchAction, SharedGcKey};
use std::collections::HashMap;

mod arith;
mod control;
mod driver;
mod gc;
mod mem;
mod moves;
mod simd;
mod wide_mask;

pub(super) use arith::magic_s;
pub(crate) use arith::magic_u;
pub(super) use control::emit_static_dispatch;
pub(super) use driver::lower_ir_to_x64_with_outline;
pub use driver::{TargetIsa, lower_ir_to_x64, lower_ir_to_x64_with_budget};
pub(crate) use mem::bounds_check_covered_by_subsequent_mem_op;
pub use moves::{MoveLoc, emit_parallel_moves};

const SCRATCH_GP1: Gp = Gp::R11;
const SCRATCH_GP2: Gp = Gp::R10;
const SCRATCH_FP1: Xmm = Xmm::Xmm15;
const SCRATCH_FP2: Xmm = Xmm::Xmm14;

/// Intra-block live integer `RFLAGS` state preserved across flag-clean instructions (`mov`, `cmovcc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveFlags {
    IntRR {
        is64: bool,
        a: Val,
        b: Val,
    },
    IntRI {
        is64: bool,
        a: Val,
        imm: i32,
    },
    /// `ZF` is exact for `(val == 0)` from an immediately preceding `add`/`sub`/`and`/`or`/`xor`.
    /// Only valid for equality/inequality checks against zero (`BranchIf`, `Eq 0`, `Ne 0`).
    IntZero {
        is64: bool,
        val: Val,
    },
}

struct Lower<'a> {
    ir: &'a IrFunc,
    alloc: &'a AllocResult,
    /// Effective callee-saved GP list pushed in the prologue (canonical ascending order:
    /// `Rbx, Rbp, R12, R13, R14`), including any hoisted `StoreCdylib` interrupt-pointer GP.
    used_callee_gp: Vec<Gp>,
    /// Effective `sub rsp, frame_size` stack frame size (keeps `rsp` 16-byte aligned).
    frame_size: i32,
    module: &'a X64Module,
    layout: &'a CtxLayout,
    ro: &'a RodataConsts,
    isa: TargetIsa,
    /// Optional per-function transitive trap-capability table (Step 8b, indexed by Wasm `func_index`).
    fn_can_trap: Option<&'a [bool]>,
    asm: Asm,
    bb_labels: Vec<Label>,
    trap_oob: Option<Label>,
    trap_table_oob: Option<Label>,
    trap_ci: Option<Label>,
    trap_div0: Option<Label>,
    trap_int_ovf: Option<Label>,
    trap_unreach: Option<Label>,
    trap_alloc: Option<Label>,
    trap_unaligned: Option<Label>,
    extra_traps: Vec<(Label, u8)>,
    aliased_trap: Vec<bool>,
    trap_interrupt: Option<Label>,
    trap_out_of_fuel: Option<Label>,
    trap_prop: Option<Label>,
    restore_ctx: Option<Label>,
    epilogue_ok: Option<Label>,
    epilogue_trap: Option<Label>,
    /// Current basic block ID and instruction index (`u32::MAX` for terminator) for GC safepoint lookup.
    cur_bb: u32,
    use_wide_mask_regs: bool,
    seed_wide_regs: u16,
    cur_inst: u32,
    /// Deferred cold edge-copy trampolines `(trampoline_label, target_bb, args, pgo_edge_id)` emitted after blocks.
    edge_tramps: Vec<(Label, u32, ValRange, Option<u32>)>,
    /// Interns repeated `(target_bb, args.start, args.len, pgo_edge_id)` edge trampolines (e.g. dense `br_table`).
    edge_tramp_cache: HashMap<(u32, u32, u32, Option<u32>), Label>,
    /// Cold out-of-line 128-bit overlap fallback stubs for `Op::SlpWideChain` (`(slow_lbl, resume_lbl, desc_idx, args)`).
    wide_slow_tramps: Vec<(Label, Label, u32, ValRange)>,
    /// Cold out-of-line `HELPER_GC_COLLECT` slow-path stubs for inline GC bump allocation.
    gc_alloc_stubs: Vec<ColdGcAllocStub>,
    /// Cold out-of-line `HELPER_STORE_FUEL_YIELD` stubs for resumable native fuel checks.
    fuel_yield_stubs: Vec<ColdFuelStub>,
    bump_helpers: HashMap<SharedGcKey, Label>,
    outline_fixed_alloc: bool,
    outline_store_alloc: bool,
    /// Precomputed bump-pointer folding action for the current fixed GC allocation instruction.
    cur_gc_alloc_action: GcAllocBatchAction,
    /// Globally non-null SSA `Val`s (from Wasm non-nullable ref types & non-null defs).
    global_nonnull: Vec<bool>,
    /// Flow-sensitive non-null tracking for GC ref `Val`s in the current basic block.
    known_nonnull: Vec<bool>,
    /// Trail of indices set in `known_nonnull` for O(1)-amortized block-entry reset.
    nonnull_trail: Vec<u32>,
    /// Intra-block tracking of GC objects allocated since the last GC safepoint
    /// (provably still in the Young Nursery, allowing write barriers to be elided).
    known_young: Vec<bool>,
    /// Trail of indices set in `known_young` for O(1)-amortized reset.
    young_trail: Vec<u32>,
    /// SSA `Val`s statically known to be `i31ref` (tagged non-pointer, never needs a write barrier).
    val_is_i31: Vec<bool>,
    /// Intra-block zero-gap cache of the spilled 64-bit GC pointer currently held in `SCRATCH_GP2`.
    sgp2_val: Option<(Val, usize)>,
    /// Lazily populated map of `Val`s defined by non-zero, non-NaN `ConstF32`/`ConstF64` ops
    /// (enables bit-exact SSE2 `min`/`max` lowering for non-strict `<=`/`>=` clamps like `clamp(x, -100.0, 100.0)`).
    fp_nz_consts: Option<Vec<bool>>,
    /// Lazily populated map of SSA `Val`s whose defining x86-64 emission guarantees bits `32..63 == 0`,
    /// allowing redundant `movl %r, %r` zero-extensions on `I32WrapI64`/`I64ExtendI32U` to be elided.
    val_upper32_zero: Option<Vec<bool>>,
    /// Intra-block live integer `RFLAGS` state for redundant `cmp` elision across adjacent
    /// `Op::CmpSelect` / `Term::CmpBranch` instructions.
    live_flags: Option<LiveFlags>,
    /// Intra-block spill-slot register cache (zero-gap non-scratch commits + audited
    /// multi-instruction `SCRATCH_GP1`/`SCRATCH_GP2` value caching).
    spill_cache: SpillRegCache,
    /// Incoming integer arguments still in their ABI registers after the
    /// prologue moves. These aliases expire as soon as body code is emitted.
    entry_call_args: Option<(usize, [Option<Val>; CALL_GP_ARGS.len()])>,
}

struct ColdFuelStub {
    slow_lbl: Label,
    retry_lbl: Label,
    bb: u32,
    cost: u32,
}

#[derive(Clone, Copy, Default)]
struct SpillRegCache {
    /// `(val, any_gp, asm_len_after_store)` valid iff `asm.code.len() == saved_len`.
    zero_gap: Option<(Val, Gp, usize)>,
    /// `[SCRATCH_GP1 (R11), SCRATCH_GP2 (R10)]` currently holding spilled `Val`s with valid width.
    scratch: [Option<Val>; 2],
    /// Whether `gp_read` / `gp_read_preserve_flags` is allowed to record a freshly loaded spill
    /// value into `scratch[0]` / `scratch[1]` during the current instruction (only true for
    /// audited scratch-preserving instructions!).
    populate_scratch: [bool; 2],
    /// Set by `gp_commit` when the current instruction freshly committed a spilled result into a
    /// scratch register (`Some(0)` or `Some(1)`).
    committed_scratch: Option<usize>,
}

impl SpillRegCache {
    #[inline]
    fn scratch_idx(g: Gp) -> Option<usize> {
        if g == SCRATCH_GP1 {
            Some(0)
        } else if g == SCRATCH_GP2 {
            Some(1)
        } else {
            None
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.zero_gap = None;
        self.scratch = [None, None];
        self.populate_scratch = [false, false];
        self.committed_scratch = None;
    }

    #[inline]
    fn clobber_scratch(&mut self, g: Gp) {
        if let Some(si) = Self::scratch_idx(g) {
            self.scratch[si] = None;
        }
    }

    #[inline]
    fn lookup(&self, v: Val, asm_len: usize) -> Option<Gp> {
        if self.scratch[0] == Some(v) {
            return Some(SCRATCH_GP1);
        }
        if self.scratch[1] == Some(v) {
            return Some(SCRATCH_GP2);
        }
        if let Some((sv, reg, saved_len)) = self.zero_gap
            && sv == v
            && saved_len == asm_len
        {
            return Some(reg);
        }
        None
    }
}

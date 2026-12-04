//! Lazy untyped-`u64` 3-address register execution tier with superinstructions,
//! direct register-to-register calls, and basic-block-amortized fuel/cancellation checks.
//!
//! Enabled only when `register-executor` is active and diagnostic/reference single-step
//! modes (`execution-reference`, `performance-counters`, `opcode-coverage`) are off.
//! Admits functions lazily per body with no module-wide instruction cap, so large
//! multi-thousand-function modules execute on the register tier without upfront cost.

mod admission;
mod compile;
mod dispatch;
mod frames;
mod gc;
mod memory;
mod op;
mod scalar;
mod simd;
#[cfg(test)]
mod tests;

use crate::{Module, ValType};
pub(crate) use compile::compile_fast;
pub(crate) use frames::{run, try_invoke_leaf};
use op::RegOp;
use std::ops::Range;

const MAX_FN_INSNS: usize = 262_144;
const MAX_FN_SLOTS: usize = 32_768;
const MAX_BLOCK_OPS: usize = 64;
const MAX_FAST_BLOCKS: usize = 65_536;
const MAX_FAST_STACK_TYPES: usize = 262_144;
const MAX_FAST_STATIC_LABELS: usize = 65_536;
const MAX_FAST_PREFIX_COPIES: usize = 262_144;
const BLOCK_META_NONE: u32 = u32::MAX;
const PAGE_BITS: u32 = 16;

#[derive(Clone, Copy, Debug)]
struct StaticLabel {
    try_table_pc: u32,
    start: u32,
    end: u32,
    /// Operand stack height relative to `frame.base` before `params`.
    height: u16,
    params: u16,
    results: u16,
    loop_: bool,
}

#[derive(Clone, Copy, Debug)]
struct BlockMeta {
    source_pc: u32,
    fuel: u16,
    stack_start: u32,
    stack_len: u16,
    labels_start: u32,
    labels_len: u16,
}

#[derive(Clone, Copy, Debug)]
struct MemGenArg {
    memory: u32,
    offset: u64,
}

#[derive(Clone, Copy, Debug)]
struct BulkMemArg {
    dst_mem: u32,
    src_mem: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct GcAllocArg {
    pub(super) type_idx: u32,
    pub(super) extra: u32,
    pub(super) a: u16,
    pub(super) b: u16,
    pub(super) c: u16,
    pub(super) d: u16,
    pub(super) e: u16,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ThrowSite {
    pub(super) tag_idx: u32,
    pub(super) arg_base: u16,
    pub(super) arg_ref_base: u16,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TryHandler {
    pub(super) start_ip: u32,
    pub(super) end_ip: u32,
    /// `0=catch`, `1=catch_ref`, `2=catch_all`, `3=catch_all_ref`.
    pub(super) kind: u8,
    /// True when this catch targets the enclosing function's return label.
    pub(super) is_return: bool,
    pub(super) dst_reg_base: u16,
    pub(super) dst_ref_base: u16,
    /// Instance tag index, or `u32::MAX` for `catch_all` / `catch_all_ref`.
    pub(super) tag_idx: u32,
    pub(super) target_ip: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AtomicArg {
    pub(super) memory: u32,
    pub(super) offset: u64,
    pub(super) addr: u16,
    pub(super) arg1: u16,
    pub(super) arg2: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastType {
    I32,
    I64,
    F32,
    F64,
    V128,
    Ref,
}

impl FastType {
    #[inline(always)]
    fn from_val(v: ValType) -> Option<Self> {
        Some(match v {
            ValType::I32 => Self::I32,
            ValType::I64 => Self::I64,
            ValType::F32 => Self::F32,
            ValType::F64 => Self::F64,
            ValType::V128 => Self::V128,
            ValType::Ref(_) => Self::Ref,
        })
    }

    #[inline(always)]
    fn slots(self) -> u16 {
        match self {
            Self::V128 => 2,
            Self::Ref => 0,
            _ => 1,
        }
    }

    #[inline(always)]
    fn ref_slots(self) -> u16 {
        u16::from(matches!(self, Self::Ref))
    }
}

#[derive(Clone, Copy, Debug)]
struct SimdMemArg {
    memory: u32,
    offset: u64,
    src_vec: u16,
    lane: u8,
}

#[derive(Clone, Copy, Debug)]
struct CallSite {
    func_idx: u32,
    arg_base: u16,
    arg_slots: u16,
    arg_ref_base: u16,
    arg_ref_slots: u16,
    logical_arg_start: u16,
    meta_at_call: u32,
    meta_after_call: u32,
}

#[derive(Clone, Copy, Debug)]
struct CallIndirectSite {
    type_idx: u32,
    table_idx: u32,
    index_reg: u16,
    arg_base: u16,
    arg_slots: u16,
    arg_ref_base: u16,
    arg_ref_slots: u16,
    logical_arg_start: u16,
    table_is_64: bool,
    meta_at_call: u32,
    meta_after_call: u32,
}

#[derive(Clone, Copy, Debug)]
struct CallRefSite {
    type_idx: u32,
    callee_ref_reg: u16,
    arg_base: u16,
    arg_slots: u16,
    arg_ref_base: u16,
    arg_ref_slots: u16,
    logical_arg_start: u16,
    meta_at_call: u32,
    meta_after_call: u32,
}

/// Lazily compiled untyped-`u64` + parallel `RefValue` register function owned by a `Module`.
#[derive(Debug)]
pub(crate) struct FastFunction {
    ops: Box<[RegOp]>,
    consts: Box<[u64]>,
    v128_consts: Box<[[u64; 2]]>,
    simd_masks: Box<[[u8; 16]]>,
    ref_heaps: Box<[crate::HeapType]>,
    local_ref_heaps: Box<[crate::HeapType]>,
    mem_args: Box<[MemGenArg]>,
    simd_mem_args: Box<[SimdMemArg]>,
    bulk_args: Box<[BulkMemArg]>,
    gc_alloc_args: Box<[GcAllocArg]>,
    throw_sites: Box<[ThrowSite]>,
    try_handlers: Box<[TryHandler]>,
    atomic_args: Box<[AtomicArg]>,
    call_sites: Box<[CallSite]>,
    call_indirect_sites: Box<[CallIndirectSite]>,
    call_ref_sites: Box<[CallRefSite]>,
    table_ranges: Box<[Range<u32>]>,
    table_targets: Box<[u32]>,
    blocks: Box<[BlockMeta]>,
    stack_types: Box<[FastType]>,
    static_labels: Box<[StaticLabel]>,
    local_types: Box<[FastType]>,
    result_types: Box<[FastType]>,
    /// Logical Wasm local count (`params + locals`) for `active_local_slots` resource accounting.
    num_locals: u16,
    /// Number of Wasm function parameters (`<= num_locals`).
    num_params: u16,
    /// Physical `u64` register slots occupied by locals (`sum(ty.slots())`).
    local_reg_slots: u16,
    /// Physical `RefValue` slots occupied by reference locals (`sum(ty.ref_slots())`).
    local_ref_slots: u16,
    slots: u16,
    ref_slots: u16,
    stack_peak: usize,
    max_nesting: usize,
    mem0_is_64: bool,
    fuel_blocks: bool,
    /// True when the entire body is a straight-line, trap-free, scalar leaf (`slots <= 16`,
    /// `ref_slots == 0`, no calls/loops/memory/globals/bails) eligible for zero-frame entry.
    pure_leaf: bool,
}

/// Outcome of running a function on the fast register tier.
pub(crate) enum FastOutcome {
    /// Entry declined before running any instruction (e.g. cold threshold, unsupported body, or tight stack/fuel limit).
    Declined,
    /// Top-level entry frame completed and returned its results onto `stack`.
    Returned,
    /// Execution bailed cleanly at a source PC; `frames` and `stack` are materialized at `frame.pc` (NOT precharged).
    Bailed,
    /// A host call returned a WebAssembly exception; all fast frames are materialized into `frames` for unwinding.
    Exception(crate::ExceptionRef),
}

#[inline(always)]
fn get_or_compile_ref(module: &Module, body: usize) -> Option<&FastFunction> {
    let slot = module.data.register_fast.get(body)?;
    slot.get_or_init(|| compile_fast(module, body)).as_deref()
}

#[derive(Clone, Copy)]
pub(crate) struct ActiveFrame {
    inst_id: usize,
    body: usize,
    func_handle: crate::Func,
    /// Next instruction pointer to resume when callee returns.
    ip: usize,
    /// Offset in `reg_bank` where this frame's scalar slots begin.
    reg_base: usize,
    /// Offset in `ref_bank` where this frame's reference slots begin.
    ref_base: usize,
    /// Relative scalar slot in caller where callee results should be written.
    ret_dst_base: u16,
    /// Relative ref slot in caller where callee reference results should be written.
    ret_ref_dst_base: u16,
    /// Logical operand-stack base of this frame (for `max_stack_height` checks).
    logical_base: usize,
    /// BlockMeta for materialization if a nested callee bails.
    meta_after_call: u32,
    /// Number of active control labels live in this caller frame at the call site.
    labels_len: u16,
    mem0: Option<usize>,
}

#[derive(Clone, Copy)]
enum SlowLoadKind {
    Assign,
    AddU32,
    AddF32,
    AddF64,
}

#[derive(Clone, Copy)]
struct ExecCursors {
    inst: usize,
    body: usize,
    handle: crate::Func,
    reg_base: usize,
    ref_base: usize,
    logical_base: usize,
    mem0: Option<usize>,
    ip: usize,
    block_fuel: u16,
    active_local_slots: usize,
    active_labels: usize,
}

enum InnerExit {
    CrossInstanceCall {
        callee_handle: crate::Func,
        callee_inst: usize,
        callee_body: usize,
        arg_base: u16,
        arg_slots: u16,
        arg_ref_base: u16,
        arg_ref_slots: u16,
        logical_arg_start: u16,
        meta_at_call: u32,
        meta_after_call: u32,
        src_off: u8,
    },
    CrossInstanceTailCall {
        callee_handle: crate::Func,
        callee_inst: usize,
        callee_body: usize,
        arg_base: u16,
        arg_slots: u16,
        arg_ref_base: u16,
        arg_ref_slots: u16,
        src_off: u8,
    },
    HostCall {
        callee_handle: crate::Func,
        arg_base: u16,
        arg_ref_base: u16,
        meta_after_call: u32,
    },
    HostTailCall {
        callee_handle: crate::Func,
        arg_base: u16,
        arg_ref_base: u16,
    },
    SwitchInst,
    ReturnTop {
        base: u16,
        count: u16,
        ref_base: u16,
        ref_count: u16,
    },
    ReturnExceptionValues(Vec<crate::Value>),
    UncaughtException(crate::ExceptionRef),
    Bail {
        meta: u32,
    },
    BailAtCall {
        meta: u32,
    },
    SlowLoad {
        op: u16,
        mem: u32,
        offset: u64,
        raw: u64,
        dst: u16,
        kind: SlowLoadKind,
        src_off: u8,
    },
    SlowStore {
        op: u16,
        mem: u32,
        offset: u64,
        raw: u64,
        val: u64,
        src_off: u8,
    },
    SlowSimdMem {
        op: u16,
        mem: u32,
        offset: u64,
        raw: u64,
        dst: u16,
        in_vec: [u8; 16],
        lane: u8,
        src_off: u8,
    },
    MemSize {
        dst: u16,
        mem: u32,
    },
    MemGrow {
        dst: u16,
        delta: u64,
        mem: u32,
    },
    MemCopy {
        dst_mem: u32,
        src_mem: u32,
        dst: u64,
        src: u64,
        len: u64,
        src_off: u8,
    },
    MemFill {
        mem: u32,
        dst: u64,
        val: u64,
        len: u64,
        src_off: u8,
    },
    MemInit {
        mem: u32,
        seg: u32,
        dst: u64,
        src: u64,
        len: u64,
        src_off: u8,
    },
    DataDrop {
        seg: u32,
    },
    TableInit {
        table: u32,
        seg: u32,
        dst: u64,
        src: u64,
        len: u64,
        src_off: u8,
    },
    ElemDrop {
        seg: u32,
    },
    TableCopy {
        dst_table: u32,
        src_table: u32,
        dst: u64,
        src: u64,
        len: u64,
        src_off: u8,
    },
    TableSize {
        dst: u16,
        table: u32,
    },
    TableGrow {
        dst: u16,
        val: crate::RefValue,
        delta: u64,
        table: u32,
    },
    AtomicSlow {
        op: u8,
        dst: u16,
        arg_idx: u32,
        src_off: u8,
    },
}

/// Checks whether `body` of `module` is admitted and compiled by the lazy fast register tier.
#[cfg(test)]
pub(crate) fn is_admitted(module: &Module, body: usize) -> bool {
    get_or_compile_ref(module, body).is_some()
}

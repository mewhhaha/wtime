//! Single-owner online tiering. All code shares the original ABI 8 instance,
//! helpers, constants, and stable baseline function addresses.

use super::{
    Mode, NativeOutlinePlan, RodataConsts, TargetIsa, TierPatch, ValidatedBacking, X64CompileError,
    X64CompileOptions, baseline, compile_with_pending_layout, link::TierTargets,
};
use crate::x64::asm::{Asm, Cond, Gp, Mem};
use crate::x64::layout::{CtxLayout, align_up_checked};
use crate::x64::module::{CompileBudget, MAX_CTX_BYTES, X64Module};
use crate::x64::regalloc::AllocConfig;
use wtime_types::ValType;

/// Private area at the end of one baseline handle. All offsets are bytes
/// from the handle. The owning thread may access it between calls or in a
/// synchronous host callback with every guest frame suspended. No references
/// may survive reentry, including calls to active allocation helpers.
#[derive(Clone, Copy, Debug)]
pub struct TierSlots {
    /// A zero-initialized u64 set to one on a new threshold crossing.
    pub pending: usize,
    /// Start of the u64 function entry counters, in definition order.
    pub counts: usize,
    /// Start of the function pointers, initially null, in definition order.
    pub targets: usize,
    /// Number of definitions in each array.
    pub len: usize,
}

impl TierSlots {
    /// Minimum entry count for a function to request optimization.
    pub const THRESHOLD: u64 = 4;
}

pub(super) fn reserve_slots(
    module: &X64Module,
    opts: &X64CompileOptions,
    layout: &mut CtxLayout,
    n: usize,
) -> Result<(), X64CompileError> {
    use X64CompileError::AdmissionRejected;
    if opts.target == crate::x64::module::X64Target::StoreCdylib
        || !baseline::eligible(module, opts)
        || n == 0
        || !module.dyn_tables.is_empty()
        || !module.extra_memories.is_empty()
        || module.uses_call_ref
        || layout.imported_global_count != 0
        || module
            .globals
            .iter()
            .any(|(t, _)| !matches!(t, ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64))
    {
        return Err(AdmissionRejected("tiering requires a baseline module with scalar globals, no dynamic tables and at most one memory32".into()));
    }
    let base = layout.total_bytes;
    let end = n
        .checked_mul(16)
        .and_then(|v| base.checked_add(8)?.checked_add(v))
        .and_then(|v| align_up_checked(v, 4096).ok())
        .filter(|&v| v <= MAX_CTX_BYTES && v <= i32::MAX as usize)
        .ok_or_else(|| AdmissionRejected("tier slots exceed context limit".into()))?;
    layout.tier_slots = Some(TierSlots {
        pending: base,
        counts: base + 8,
        targets: base + 8 + n * 8,
        len: n,
    });
    layout.total_bytes = end;
    Ok(())
}

impl CtxLayout {
    // All export, direct, tail and table calls to a baseline address reach
    // this point before the stack frame exists. R11 is scratch on entry.
    pub(crate) fn emit_tier_entry(&self, a: &mut Asm, definition: usize) {
        let Some(slots) = self.tier_slots else { return };
        let slot = |base: usize| Mem::base_disp(Gp::R15, (base + 8 * definition) as i32);
        let count = a.new_label();
        let body = a.new_label();
        a.mov_rm(true, Gp::R11, slot(slots.targets));
        a.test_rr(true, Gp::R11, Gp::R11);
        a.jcc(Cond::E, count);
        a.jmp_reg(Gp::R11);
        a.bind(count);
        a.mov_rm(true, Gp::R11, slot(slots.counts));
        a.add_ri(true, Gp::R11, 1);
        a.mov_mr(true, slot(slots.counts), Gp::R11);
        a.cmp_ri(true, Gp::R11, TierSlots::THRESHOLD as i32);
        a.jcc(Cond::Ne, body);
        a.mov_mi32(true, Mem::base_disp(Gp::R15, slots.pending as i32), 1);
        a.bind(body);
    }
}

/// Retained validation and link metadata for one counting baseline.
/// Each instance has one owner and no shared memory. Synchronous host
/// callbacks can publish targets while execution is suspended. Existing
/// frames keep their code and only subsequent function entries switch.
pub struct TieringPlan {
    pub(super) cache: Option<super::tier_cache::TierCache>,
    pub(super) shared_rodata_len: usize,
    pub(super) validated: ValidatedBacking,
    pub(super) module: X64Module,
    pub(super) layout: CtxLayout,
    pub(super) slots: TierSlots,
    pub(super) targets: TierTargets,
    pub(super) ro: RodataConsts,
    pub(super) opts: X64CompileOptions,
    pub(super) config: AllocConfig,
    pub(super) budget: CompileBudget,
}

impl TieringPlan {
    /// Build a counting baseline and retain the metadata for later batches.
    pub fn start(
        wasm: &[u8],
        isa: TargetIsa,
        jobs: usize,
    ) -> Result<(Vec<u8>, Self), X64CompileError> {
        Self::start_before(wasm, isa, jobs, None)
    }

    /// Like [Self::start], with a cooperative deadline for the initial build.
    /// The deadline does not expire while the guest is running. Promotions
    /// retain the original cumulative code and data limits.
    pub fn start_before(
        wasm: &[u8],
        isa: TargetIsa,
        jobs: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<(Vec<u8>, Self), X64CompileError> {
        let opts = X64CompileOptions {
            deadline,
            isa,
            jobs,
            ..Default::default()
        };
        let mut record = None;
        let (image, _) = compile_with_pending_layout(
            wasm,
            &opts,
            &[],
            &NativeOutlinePlan::default(),
            None,
            None,
            Mode::Tiering(&mut record),
        )?;
        let mut plan =
            record.ok_or_else(|| X64CompileError::Failed("missing tiering layout".into()))?;
        plan.opts.deadline = None;
        plan.budget.clear_deadline();
        Ok((image, plan))
    }

    /// Return the slot layout for this exact baseline.
    pub fn slots(&self) -> TierSlots {
        self.slots
    }

    /// Compile only newly hot definition ordinals. The original compile
    /// budget is cumulative across all batches.
    pub fn promote(&self, selected: &[usize]) -> Result<TierPatch<'_>, String> {
        if selected.is_empty() {
            return Err("empty promotion".into());
        }
        let bodies = baseline::Compiler {
            validated: &self.validated,
            module: &self.module,
            layout: &self.layout,
            ro: &self.ro,
            opts: &self.opts,
            config: self.config,
            budget: &self.budget,
        }
        .promote(selected)?;
        if let Some(cache) = &self.cache {
            cache.save(self, &bodies);
        }
        TierPatch::new(&self.targets, self.module.imports.len(), bodies)
    }
}

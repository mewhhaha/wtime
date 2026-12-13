//! Stage 2 SSA IR optimization pipeline & interprocedural analyses (`#![forbid(unsafe_code)]`).
//!
//! Dependency-ordered passes:
//! 1. `inline_small_helpers`: budgeted bottom-up inlining of non-recursive small helpers (`<= 45` insns).
//! 2. `rebuild_cfg_and_prune`: unreachable-block pruning, single-pred jump-block merging, exact `bb.preds`,
//!    Cooper–Harvey–Kennedy dominator tree, and natural-loop discovery.
//! 3. `compute_module_effects`: transitive interprocedural memory/grow/global/table/trap/termination summaries.
//! 4. `run_licm`: conservative loop-invariant code motion of strictly non-trapping pure ops, safe `GlobalGet`,
//!    and safe `MemSize` into dedicated loop preheaders.
//! 5. `run_dom_gvn_and_bce`: dominator-tree scoped GVN/CSE, `GlobalGet`/`MemSize`/`TableGet`/alias-safe `Load`
//!    CSE, cross-block dominator `checked_max` bounds-check elimination, and wrap-safe addressing-mode folding.
//! 6. `run_stack_and_trap_elision`: strictly coupled 2-phase native-frame stack-check elision (Step 8a)
//!    followed by direct-call trap-check elision (Step 8b).

use super::ir::IrFunc;
use std::collections::{HashMap as StdHashMap, HashSet as StdHashSet};
use std::hash::{BuildHasher, Hasher};

#[derive(Default)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        const K: u64 = 0x517cc1b727220a95;
        while bytes.len() >= 8 {
            let v = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(K);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(K);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

#[derive(Default, Clone, Copy)]
struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

type HashMap<K, V> = StdHashMap<K, V, FxBuildHasher>;
type HashSet<K> = StdHashSet<K, FxBuildHasher>;

#[inline]
fn fx_map<K, V>() -> HashMap<K, V> {
    StdHashMap::with_hasher(FxBuildHasher)
}

#[inline]
fn fx_map_cap<K, V>(cap: usize) -> HashMap<K, V> {
    StdHashMap::with_capacity_and_hasher(cap, FxBuildHasher)
}

#[inline]
fn fx_set<K>() -> HashSet<K> {
    StdHashSet::with_hasher(FxBuildHasher)
}

fn intern_v128_const(ir: &mut IrFunc, bytes: [u8; 16]) -> u32 {
    if let Some(pos) = ir.v128_consts.iter().position(|c| *c == bytes) {
        return pos as u32;
    }
    let idx = ir.v128_consts.len() as u32;
    ir.v128_consts.push(bytes);
    idx
}

type Res<T> = Result<T, String>;

#[derive(Default)]
struct PassResult {
    changed_ir: bool,
    changed_cfg: bool,
}

mod cfg;
mod gvn;
mod inline;
mod interprocedural;
mod loop_control;
mod loop_scalar;
mod loop_vector;
mod loop_versioning;
mod slp;
mod stage2;

pub use cfg::{
    CfgDom, CfgScratch, PruneScratch, prune_block_params, prune_block_params_with_scratch,
    prune_early_block_params, prune_early_block_params_with_scratch, rebuild_cfg_and_prune,
    rebuild_cfg_and_prune_into,
};
pub use gvn::Stage2Scratch;
pub(in crate::x64) use gvn::{PureExpressions, memory64_displacement};
pub use inline::{
    CROSS_MODULE_INLINE_MAX_INSTS, InlineMode, InlineTrack, PreInlineSummary,
    append_post_stage2_direct_callees, assign_pgo_v2_edges, collect_pre_inline_callees,
    devirtualize_direct_indirect_calls_in_func, devirtualize_hot_indirect_calls,
    devirtualize_static_single_target_indirect_calls,
    devirtualize_static_single_target_indirect_calls_in_func, inline_cross_module_leaves_in_func,
    inline_small_helpers, inline_small_helpers_subset, inline_small_helpers_subset_parallel,
    inline_small_helpers_subset_parallel_with_pre,
    inline_small_helpers_subset_parallel_with_pre_and_pgo, inline_small_helpers_with_pgo,
    inline_small_helpers_with_policy, instrument_pgo, is_inlinable_ir,
    is_pure_cross_module_leaf_op, prepare_cross_module_inlines, try_collect_pre_inline_callees,
    try_collect_pre_inline_summary, verify_pure_cross_module_leaf_ir,
};
pub(in crate::x64) use inline::{
    CROSS_MODULE_INLINE_MAX_VALS, inline_verified_leaves, same_module_leaf,
};
pub use interprocedural::{
    ElideOutput, FnElideInput, FnElideInputRef, FnOwnEffects, FnOwnEffectsRef, ModuleEffects,
    call_graph_sccs_from_edges, compute_module_effects, compute_module_effects_from_summaries,
    mark_context_switching_functions, run_stack_and_trap_elision,
    run_stack_and_trap_elision_from_summaries, try_call_graph_sccs_from_edges,
    try_call_graph_sccs_from_pair_lookup, try_call_graph_sccs_from_u32_lookup,
    try_compute_context_switching_flags_from_lookup, try_compute_fn_elide_input,
    try_compute_fn_own_effects, try_compute_module_effects_from_lookup,
    try_compute_module_effects_from_summaries, try_compute_module_effects_subset_from_lookup,
    try_extract_ctx_switch_info, try_run_stack_and_trap_elision_from_lookup,
    try_run_stack_and_trap_elision_from_summaries,
};
pub use loop_scalar::run_licm;
#[cfg(test)]
pub(crate) use loop_scalar::schedule_loop_block_list as schedule_loop_block_list_for_test;
pub(super) use slp::schedule_paired_roots;
pub(super) use stage2::optimize_short_run;
#[cfg(test)]
pub use stage2::{optimize_func_stage2, optimize_func_stage2_with_scratch};
pub use stage2::{
    optimize_func_stage2_with_fuel, optimize_func_stage2_with_options,
    optimize_func_stage2_with_pgo, optimize_func_stage2_with_size,
};

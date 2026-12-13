//! Independent function compilation. A failed selection discards private,
//! unlinked code. Only a complete function can enter the shared linker.

mod cache;
pub(super) use cache::{Reuse, empty_cache, snapshot, snapshot_ref};
mod emit;
mod numeric;
mod store;
use super::ops::{self, Program};

use super::{RodataConsts, ValidatedBacking, X64CompileOptions};
use crate::x64::asm::Asm;
use crate::x64::ir::OptIrScratch;
use crate::x64::lower::lower_ir_to_x64_with_outline;
use crate::x64::module::{CompileBudget, X64FunctionLimits, X64Module};
use crate::x64::regalloc::{AllocConfig, RegallocScratch, allocate_with_config_and_scratch};
use crate::x64::{CtxLayout, opt, verify_alloc_with_config, verify_ir};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub(super) fn eligible(m: &X64Module, opts: &X64CompileOptions) -> bool {
    let store = opts.target == crate::x64::module::X64Target::StoreCdylib;
    // The Store path uses full decoded bodies and SSA throughout. Keep
    // sessions, profiles and special layouts on the optimizing pipeline.
    let supported = if store {
        standard_options(opts)
            && opts.effective_pgo_profile().is_none()
            && opts.inc_cache_dir.is_none()
            && opts.cache_key_salt.is_none()
            && m.extra_memories.is_empty()
            && m.imported_globals.is_empty()
            && !m.uses_call_ref
    } else {
        eligible_options(opts) && !m.memory64
    };
    supported
        && !m.uses_gc
        && !m.uses_exceptions
        && !m.uses_continuations
        && !m.uses_threads
        && !m.memory_shared
}

pub(super) fn eligible_options(opts: &X64CompileOptions) -> bool {
    opts.target != crate::x64::module::X64Target::StoreCdylib && standard_options(opts)
}

fn standard_options(opts: &X64CompileOptions) -> bool {
    !opts.debug_info
        && !opts.consume_fuel
        && !opts.spectre_mitigations
        && opts.pgo_gen_path.is_none()
        && opts.cross_module_inlines.is_empty()
        && opts.fn_limits == X64FunctionLimits::default()
        && !opts.optimize_for_size
        && opts.opt
}

#[derive(Default)]
struct Scratch {
    program: Program,
    lowering: OptIrScratch,
    opt: opt::Stage2Scratch,
    alloc: RegallocScratch,
}

enum Tier {
    Direct,
    Hot,
    Fallback,
}

/// Shared immutable inputs. Code generation always consumes a complete
/// function, even when admission only needed a projection.
pub(super) struct Compiler<'a> {
    pub validated: &'a ValidatedBacking,
    pub module: &'a X64Module,
    pub layout: &'a CtxLayout,
    pub ro: &'a RodataConsts,
    pub opts: &'a X64CompileOptions,
    pub config: AllocConfig,
    pub budget: &'a CompileBudget,
}

impl Compiler<'_> {
    fn prepare_leaves(
        &self,
        candidates: impl IntoIterator<Item = usize>,
        scratch: &mut OptIrScratch,
    ) -> Result<std::collections::BTreeMap<u32, crate::x64::ir::IrFunc>, String> {
        let budget = self.budget;
        let module = self.module;
        let store = self.opts.target == crate::x64::module::X64Target::StoreCdylib;
        // A selected loop can have many local.get/set instructions that
        // disappear in SSA. The same IR size limits apply after lowering.
        let max_leaf = if store {
            store::MAX_HELPER
        } else {
            MAX_LEAF_INSTRUCTIONS
        };
        let mut wrappers = Vec::new();
        let mut leaves = std::collections::BTreeMap::new();
        for i in candidates {
            if self.instruction_count(i) > max_leaf {
                continue;
            }
            budget.check_deadline()?;
            let body = self.body(i)?;
            if body.locals.len() > 64 {
                continue;
            }
            let fi = module.imports.len() + i;
            let ir = crate::x64::ir::lower_body(&body, module, fi, true, Some(budget), scratch)?;
            if opt::same_module_leaf(&ir, store) {
                leaves.insert(fi as u32, ir);
            } else if store
                && ir.val_tys.len() <= opt::CROSS_MODULE_INLINE_MAX_VALS
                && body
                    .instructions
                    .iter()
                    .filter(|op| op.opcode == 0x10)
                    .count()
                    == 1
            {
                wrappers.push((fi as u32, ir));
            }
        }
        // Try one level of wrappers, independent of definition order. Only
        // publish the new leaves after verifying the expanded bodies.
        let mut expanded = Vec::new();
        for (fi, mut ir) in wrappers {
            budget.check_deadline()?;
            if opt::inline_verified_leaves(&mut ir, &leaves, Some(budget))? == 1
                && opt::same_module_leaf(&ir, store)
            {
                expanded.push((fi, ir));
            }
        }
        leaves.extend(expanded);
        Ok(leaves)
    }

    fn instruction_count(&self, index: usize) -> usize {
        match self.validated {
            ValidatedBacking::Projected(p) => p.instruction_counts()[index],
            other => other.decoded().code[index].instructions.len(),
        }
    }

    fn body(
        &self,
        index: usize,
    ) -> Result<std::borrow::Cow<'_, wtime_validate::FunctionBody>, String> {
        use std::borrow::Cow;
        match self.validated {
            ValidatedBacking::Projected(p) => p
                .decode_body(index)
                .map(Cow::Owned)
                .map_err(|e| format!("x64: re-decoding validated body {index}: {e}")),
            other => Ok(Cow::Borrowed(&other.decoded().code[index])),
        }
    }
}

type BodySlot = OnceLock<Result<(Asm, Tier), String>>;

/// Optimization state shared by full baseline builds and smaller batches.
#[derive(Default)]
struct Plan {
    programs: Vec<Mutex<Program>>,
    // Calls can enter direct code without SSA summaries. Conservatively
    // invalidate memory, table and global facts across every call.
    effects: OnceLock<Result<Option<opt::ModuleEffects>, String>>,
    leaves: std::collections::BTreeMap<u32, crate::x64::ir::IrFunc>,
    context_switching_funcs: Option<std::sync::Arc<[u8]>>,
    hot: Vec<bool>,
    optimize_store: bool,
}

const MAX_LEAF_INSTRUCTIONS: usize = 64;

impl Plan {
    fn prepare_optimization(
        &mut self,
        compiler: &Compiler<'_>,
        entries: Option<Vec<bool>>,
    ) -> Result<(), String> {
        let n = compiler.validated.decoded().code.len();
        let budget = compiler.budget;
        let profile = compiler.opts.effective_pgo_profile();
        let mut hot = match entries {
            Some(entries) => entries,
            None => (0..n)
                .map(|i| profile.is_some_and(|p| p.is_hot_func(i)))
                .collect(),
        };
        // A projected validation may only have instructions for selected bodies.
        self.leaves =
            compiler.prepare_leaves((0..n).filter(|&i| hot[i]), &mut OptIrScratch::default())?;
        // Offline profiles also record hot loops with few function entries.
        if let Some(p) = profile {
            for (i, (&(bi, _, _), &count)) in p.edge_counts.iter().enumerate() {
                if i.is_multiple_of(1024) {
                    budget.check_deadline()?;
                }
                if count >= p.hot_threshold
                    && let Some(slot) = hot.get_mut(bi as usize)
                {
                    *slot = true;
                }
            }
        }
        self.hot = hot;
        Ok(())
    }

    fn compile_one(
        &self,
        compiler: &Compiler<'_>,
        i: usize,
        scratch: &mut Scratch,
    ) -> Result<(Asm, Tier), String> {
        let Compiler {
            module,
            layout,
            ro,
            opts,
            config,
            budget,
            ..
        } = *compiler;
        budget.check_deadline()?;
        let bi = i as u32;
        let fi = module.imports.len() + i;
        let optimize_hot = self.hot.get(i).copied().unwrap_or(false);
        let body = if !optimize_hot && let Some(program) = self.programs.get(i) {
            // Each index is scheduled once. Release its compact operations
            // as soon as the worker has produced native code.
            let program = std::mem::take(&mut *program.lock().unwrap());
            let projection = &compiler.validated.decoded().code[i];
            if let Some(asm) = emit::compile(projection, &program, module, layout, ro, fi, budget)?
            {
                return Ok((asm, Tier::Direct));
            }
            compiler.body(i)?
        } else {
            let body = compiler.body(i)?;
            // The direct emitter assumes memory32 and a standalone context.
            // Store modules keep the common checked SSA lowering, including
            // memory64 addressing, host imports and runtime traps.
            if !optimize_hot && opts.target != crate::x64::module::X64Target::StoreCdylib {
                scratch.program.lower_body(&body.instructions);
                if let Some(asm) =
                    emit::compile(&body, &scratch.program, module, layout, ro, fi, budget)?
                {
                    return Ok((asm, Tier::Direct));
                }
            }
            body
        };
        let mut ir = if let Some(leaf) = self.leaves.get(&(fi as u32)) {
            leaf.clone()
        } else {
            let mut ir = crate::x64::ir::lower_body(
                &body,
                module,
                fi,
                true,
                Some(budget),
                &mut scratch.lowering,
            )?;
            if optimize_hot && self.optimize_store {
                let targets = store::inline_targets(
                    &body,
                    &compiler.validated.decoded().code,
                    module.imports.len(),
                );
                let leaves = compiler.prepare_leaves(targets, &mut scratch.lowering)?;
                opt::inline_verified_leaves(&mut ir, &leaves, Some(budget))?;
            } else if optimize_hot {
                opt::inline_verified_leaves(&mut ir, &self.leaves, Some(budget))?;
            }
            ir
        };
        if optimize_hot || self.optimize_store {
            let eff = self
                .effects
                .get_or_init(|| {
                    opt::try_compute_module_effects_from_lookup(
                        compiler.validated.decoded().code.len(),
                        |_| opt::FnOwnEffectsRef {
                            writes_mem: true,
                            grows_mem: true,
                            writes_all_globals: true,
                            written_globals: &[],
                            writes_all_tables: true,
                            written_tables: 0,
                            writes_gc: true,
                            allocs_gc: true,
                            direct_callees: &[],
                        },
                        None,
                        module,
                        Some(budget),
                    )
                })
                .as_ref()
                .map_err(Clone::clone)?
                .as_ref()
                .ok_or("x64: cannot allocate baseline effect summary")?;
            if optimize_hot {
                // Selection is per function. Do not feed edge IDs from a
                // different inlining plan into loop expansion or block placement.
                opt::optimize_func_stage2_with_pgo(
                    &mut ir,
                    module,
                    eff,
                    false,
                    false,
                    false,
                    None,
                    bi,
                    Some(budget),
                    &mut scratch.opt,
                )?;
                if opts.isa.has_avx2 {
                    opt::schedule_paired_roots(&mut ir);
                }
            } else {
                opt::optimize_store_body(&mut ir, module, eff, budget, &mut scratch.opt)?;
            }
        } else {
            opt::prune_early_block_params(&mut ir, Some(budget))?;
        }
        ir.context_switching_funcs = self.context_switching_funcs.clone();
        if opts.verify {
            verify_ir(&ir, module)?;
        }
        let cfg = config.for_function(&ir);
        let alloc = allocate_with_config_and_scratch(&ir, cfg, Some(budget), &mut scratch.alloc)?;
        if opts.verify {
            verify_alloc_with_config(&ir, &alloc, cfg)?;
        }
        let asm = lower_ir_to_x64_with_outline(
            &ir,
            &alloc,
            module,
            layout,
            ro,
            opts.isa,
            None,
            Some(budget),
            None,
            None,
            false,
            false,
        )?;

        Ok((
            asm,
            if optimize_hot {
                Tier::Hot
            } else {
                Tier::Fallback
            },
        ))
    }
}

impl Compiler<'_> {
    fn finish(&self, slots: Vec<BodySlot>) -> Result<Vec<Option<Asm>>, String> {
        let n = slots.len();
        let mut compiled = Vec::with_capacity(n);
        let (mut direct, mut ops, mut hot) = (0, 0, 0);
        for (i, slot) in slots.into_iter().enumerate() {
            // Cancellation can leave holes before the error in module order.
            let Some(result) = slot.into_inner() else {
                continue;
            };
            let (asm, tier) = result?;
            match tier {
                Tier::Direct => {
                    direct += 1;
                    ops += self.instruction_count(i);
                }
                Tier::Hot => hot += 1,
                Tier::Fallback => {}
            }
            compiled.push(Some(asm));
        }
        if compiled.len() != n {
            return Err("x64: missing validated body".into());
        }
        if std::env::var_os("WTIME_AOT_TIMINGS").is_some_and(|v| v == "1") {
            let total: usize = (0..n).map(|i| self.instruction_count(i)).sum();
            eprintln!(
                "wtime-aot x64 baseline: direct={direct}/{n} ops={ops}/{total} hot={hot} fallback={}",
                n - direct - hot
            );
        }
        Ok(compiled)
    }

    pub(super) fn promote(&self, selected: &[usize]) -> Result<Vec<(usize, Asm)>, String> {
        let n = self.validated.decoded().code.len();
        let mut hot = vec![false; n];
        for &i in selected {
            let slot = hot.get_mut(i).ok_or("invalid promotion index")?;
            if std::mem::replace(slot, true) {
                return Err("duplicate promotion index".into());
            }
        }
        let mut plan = Plan::default();
        plan.prepare_optimization(self, Some(hot))?;
        // A scene change can make hundreds of functions hot together.
        // Leave cores for the guest and renderer. Small batches stay serial.
        let workers = super::resolve_jobs(self.opts.jobs)
            .min(4)
            .min(selected.len().div_ceil(32));
        let slots = self.compile_batch(&plan, selected, workers);
        let mut bodies = Vec::with_capacity(selected.len());
        for (&i, slot) in selected.iter().zip(slots) {
            if let Some(result) = slot.into_inner() {
                let (asm, _) = result?;
                bodies.push((i, asm));
            }
        }
        if bodies.len() != selected.len() {
            return Err("x64: missing promoted body".into());
        }
        Ok(bodies)
    }

    pub(super) fn compile(
        &self,
        workers: usize,
        programs: Vec<Program>,
    ) -> Result<Vec<Option<Asm>>, String> {
        let decoded = self.validated.decoded();
        let mut plan = Plan {
            programs: programs.into_iter().map(Mutex::new).collect(),
            ..Plan::default()
        };
        if self.opts.effective_pgo_profile().is_some() {
            plan.prepare_optimization(self, None)?;
        } else if self.opts.target == crate::x64::module::X64Target::StoreCdylib {
            // Keep the optional per-function global-write table within 8 MiB.
            let functions = self.module.imports.len() + decoded.code.len();
            plan.optimize_store =
                functions.saturating_mul(self.module.globals.len().div_ceil(64)) <= 1 << 20;
            if plan.optimize_store {
                plan.hot = store::select_kernels(&decoded.code, self.module, self.budget)?;
            }
        }
        if self.opts.target == crate::x64::module::X64Target::StoreCdylib
            && let ValidatedBacking::Full(full) = self.validated
        {
            plan.context_switching_funcs = store::context_flags(
                &full.decoded().code,
                self.module.imports.len(),
                workers,
                self.budget,
            );
        }
        let selected: Vec<_> = (0..decoded.code.len()).collect();
        self.finish(self.compile_batch(&plan, &selected, workers))
    }

    // Schedule the largest functions first while keeping result slots in the
    // requested order. A promotion batch only needs slots for selected bodies.
    fn compile_batch(&self, plan: &Plan, selected: &[usize], workers: usize) -> Vec<BodySlot> {
        let mut order: Vec<_> = selected
            .iter()
            .enumerate()
            .map(|(slot, &i)| (u32::MAX - self.instruction_count(i) as u32, slot as u32))
            .collect();
        crate::x64::sort::sort_u32_pairs(&mut order);
        let slots: Vec<BodySlot> = (0..order.len()).map(|_| OnceLock::new()).collect();
        let failed = AtomicBool::new(false);
        let next = AtomicUsize::new(0);
        let worker = || {
            let mut scratch = Scratch::default();
            while let Some(&(_, bi)) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                let i = bi as usize;
                let result = plan.compile_one(self, selected[i], &mut scratch);
                if result.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                let _ = slots[i].set(result);
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..workers {
                // The caller drains the queue even when a thread cannot start.
                let _ = std::thread::Builder::new().spawn_scoped(scope, worker);
            }
            worker();
        });
        slots
    }
}

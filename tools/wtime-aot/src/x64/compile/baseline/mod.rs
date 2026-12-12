//! Independent function compilation. A failed selection discards private,
//! unlinked code. Only a complete function can enter the shared linker.

mod emit;
mod numeric;

use super::{RodataConsts, ValidatedBacking, X64CompileOptions};
use crate::x64::asm::Asm;
use crate::x64::ir::{OptIrScratch, lower_wasm_to_ir_with_budget_and_scratch};
use crate::x64::lower::lower_ir_to_x64_with_outline;
use crate::x64::module::{CompileBudget, X64FunctionLimits, X64Module};
use crate::x64::regalloc::{AllocConfig, RegallocScratch, allocate_with_config_and_scratch};
use crate::x64::{CtxLayout, opt, verify_alloc_with_config, verify_ir};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use wtime_validate::DecodedModule;

pub(super) fn eligible(m: &X64Module, opts: &X64CompileOptions) -> bool {
    eligible_options(opts)
        && !m.uses_gc
        && !m.uses_exceptions
        && !m.uses_continuations
        && !m.uses_threads
        && !m.memory64
        && !m.memory_shared
}

pub(super) fn eligible_options(opts: &X64CompileOptions) -> bool {
    opts.target != crate::x64::module::X64Target::StoreCdylib
        && !opts.debug_info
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
            ValidatedBacking::Full(m) => Ok(Cow::Borrowed(&m.decoded().code[index])),
            ValidatedBacking::Incremental(_) => {
                Err("x64: baseline requires validated bodies".into())
            }
        }
    }
}

/// Workers claim the largest remaining body and publish in module order.
struct Plan {
    slots: Vec<OnceLock<Result<(Asm, Tier), String>>>,
    failed: AtomicBool,
    // Calls can enter direct code without SSA summaries. Conservatively
    // invalidate memory, table and global facts across every call.
    effects: OnceLock<Result<Option<opt::ModuleEffects>, String>>,
    leaves: std::collections::BTreeMap<u32, crate::x64::ir::IrFunc>,
    hot_loops: Vec<bool>,
}

impl Plan {
    fn new(n: usize) -> Self {
        Self {
            slots: (0..n).map(|_| OnceLock::new()).collect(),
            failed: AtomicBool::new(false),
            effects: OnceLock::new(),
            leaves: Default::default(),
            hot_loops: Vec::new(),
        }
    }

    fn prepare_profile(
        &mut self,
        decoded: &DecodedModule,
        module: &X64Module,
        opts: &X64CompileOptions,
        budget: &CompileBudget,
    ) -> Result<(), String> {
        let n = decoded.code.len();
        let profile = opts.effective_pgo_profile();
        // Entry counts alone miss long-running loops that call hot helpers.
        // Reuse the profile's threshold for edges, without requiring IR block
        // numbers to survive inlining.
        let mut hot_loops = vec![false; n];
        let mut leaves = std::collections::BTreeMap::new();
        if let Some(p) = profile {
            for (i, (&(bi, _, _), &count)) in p.edge_counts.iter().enumerate() {
                if i.is_multiple_of(1024) {
                    budget.check_deadline()?;
                }
                if count >= p.hot_threshold
                    && let Some(hot) = hot_loops.get_mut(bi as usize)
                {
                    *hot = true;
                }
            }
            // Keep only small, pure, frequently called helpers for inlining.
            // This avoids building or retaining the whole module's call graph.
            let mut scratch = OptIrScratch::default();
            for (i, body) in decoded.code.iter().enumerate() {
                if !p.is_hot_func(i) || body.instructions.len() > 64 || body.locals.len() > 64 {
                    continue;
                }
                let fi = module.imports.len() + i;
                let ir = lower_wasm_to_ir_with_budget_and_scratch(
                    decoded,
                    module,
                    fi,
                    true,
                    Some(budget),
                    &mut scratch,
                )?;
                if opt::verify_pure_cross_module_leaf_ir(&ir).is_ok() {
                    leaves.insert(fi as u32, ir);
                }
            }
        }

        self.hot_loops = hot_loops;
        self.leaves = leaves;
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
        let optimize_hot = opts
            .effective_pgo_profile()
            .is_some_and(|p| self.hot_loops[i] || p.is_hot_func(i));
        let body = compiler.body(i)?;
        if !optimize_hot && let Some(asm) = emit::compile(&body, module, layout, ro, fi, budget)? {
            return Ok((asm, Tier::Direct));
        }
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
            if optimize_hot {
                opt::inline_cross_module_leaves_in_func(&mut ir, &self.leaves, Some(budget))?;
            }
            ir
        };
        if optimize_hot {
            let eff = self
                .effects
                .get_or_init(|| {
                    opt::try_compute_module_effects_from_lookup(
                        self.slots.len(),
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
            // Profile counts choose the tier. Do not feed edge IDs from a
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
            // Fallback bodies still need coherent control flow and SSA,
            // but do not pay for speculative loop expansion or scheduling.
            opt::prune_early_block_params(&mut ir, Some(budget))?;
        }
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

    fn finish(self, compiler: &Compiler<'_>) -> Result<Vec<Option<Asm>>, String> {
        let n = self.slots.len();
        let mut compiled = Vec::with_capacity(n);
        let (mut direct, mut ops, mut hot) = (0, 0, 0);
        for (i, slot) in self.slots.into_iter().enumerate() {
            // Cancellation can leave holes before the error in module order.
            let Some(result) = slot.into_inner() else {
                continue;
            };
            let (asm, tier) = result?;
            match tier {
                Tier::Direct => {
                    direct += 1;
                    ops += compiler.instruction_count(i);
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
            let total: usize = (0..n).map(|i| compiler.instruction_count(i)).sum();
            eprintln!(
                "wtime-aot x64 baseline: direct={direct}/{n} ops={ops}/{total} hot={hot} fallback={}",
                n - direct - hot
            );
        }
        Ok(compiled)
    }
}

impl Compiler<'_> {
    pub(super) fn compile(&self, workers: usize) -> Result<Vec<Option<Asm>>, String> {
        let decoded = self.validated.decoded();
        let mut plan = Plan::new(decoded.code.len());
        if self.opts.effective_pgo_profile().is_some() {
            plan.prepare_profile(decoded, self.module, self.opts, self.budget)?;
        }
        let mut order: Vec<_> = (0..decoded.code.len())
            .map(|i| (u32::MAX - self.instruction_count(i) as u32, i as u32))
            .collect();
        crate::x64::sort::sort_u32_pairs(&mut order);
        let next = AtomicUsize::new(0);
        let worker = || {
            let mut scratch = Scratch::default();
            while let Some(&(_, bi)) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                if plan.failed.load(Ordering::Relaxed) {
                    break;
                }
                let i = bi as usize;
                let result = plan.compile_one(self, i, &mut scratch);
                if result.is_err() {
                    plan.failed.store(true, Ordering::Relaxed);
                }
                let _ = plan.slots[i].set(result);
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..workers {
                // The caller drains the queue even when a thread cannot start.
                let _ = std::thread::Builder::new().spawn_scoped(scope, worker);
            }
            worker();
        });
        plan.finish(self)
    }
}

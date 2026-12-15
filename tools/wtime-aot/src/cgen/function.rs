//! Whole-function emission and its operand stack and control frames.

use super::abi::{
    CRetAbi, MultiRets, c_fn_call_args, c_fn_params, c_ret_ok, c_ret_trap, c_ret_type, c_ty_tag,
    c_type, c_zero,
};
use super::control::emit_c_insn;
use super::mem::{try_emit_coalesced_mem_run, uses_memory_length};
use super::outline::{OUTLINE_MAX_LOCALS, OUTLINE_MIN_INSNS, try_outline_c_function};
use super::{Res, host_range, simd};
use crate::codegen::{
    BitSet, GLOBAL_LINES_PER_INSTRUCTION, MAX_NESTING, MAX_PENDING, MAX_SOURCE_BYTES, Module,
    visit_live,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

/// Selective small helper thresholds for per-shard `static inline` emission.
/// Keeps hot cdylib runtime helpers (e.g. handle checks, array indexing, vec push)
/// inlined everywhere without duplicating hundreds of rarely-called helpers.
const INLINE_TINY_MAX_INSNS: usize = 16;
const INLINE_SMALL_MAX_INSNS: usize = 42;
const INLINE_SMALL_MIN_CALLERS: usize = 4;
const INLINE_HOT_MAX_INSNS: usize = 95;
const INLINE_HOT_MIN_CALLERS: usize = 60;
const INLINE_LOOP_HOT_MAX_INSNS: usize = 55;
const INLINE_LOOP_HOT_MIN_CALLERS: usize = 20;

const MAX_EXPRESSION: usize = 300;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Function,
    Block,
    Loop,
    If,
}

pub(super) struct Frame {
    pub(super) kind: Kind,
    pub(super) label: usize,
    pub(super) results: Vec<ValType>,
    pub(super) height: usize,
    pub(super) unreachable: bool,
    pub(super) result_vars: Vec<String>,
    pub(super) loop_vars: Vec<String>,
    pub(super) if_params: Vec<(String, ValType)>,
    pub(super) has_else: bool,
    pub(super) if_entry_dirty: BitSet,
    pub(super) end_dirty: BitSet,
}

#[derive(Clone, Default)]
pub(super) struct Dep {
    pub(super) locals: Vec<u32>,
    pub(super) globals: bool,
    /// Highest operand-stack slot index (`sv_{ty}_{k}`) referenced by this
    /// expression (or `None` if it references no `sv_*` variable).
    max_slot: Option<usize>,
    pub(super) pending: bool,
    /// Exact constant `u32` value when statically known (for `I32` values).
    pub(super) const_u32: Option<u32>,
    /// Sound unsigned upper bound `<= max_u32` when statically known (for `I32` values).
    pub(super) max_u32: Option<u32>,
}

impl Dep {
    pub(super) fn local(x: u32) -> Dep {
        Dep {
            locals: vec![x],
            globals: false,
            max_slot: None,
            pending: true,
            const_u32: None,
            max_u32: None,
        }
    }
    pub(super) fn global() -> Dep {
        Dep {
            locals: vec![],
            globals: true,
            max_slot: None,
            pending: true,
            const_u32: None,
            max_u32: None,
        }
    }
    fn slot_ref(slot: usize) -> Dep {
        Dep {
            locals: vec![],
            globals: false,
            max_slot: Some(slot),
            pending: false,
            const_u32: None,
            max_u32: None,
        }
    }
    pub(super) fn union(mut self, other: &Dep) -> Dep {
        for x in &other.locals {
            if !self.locals.contains(x) {
                self.locals.push(*x);
            }
        }
        self.globals |= other.globals;
        self.max_slot = match (self.max_slot, other.max_slot) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.pending = true;
        self.const_u32 = None;
        self.max_u32 = None;
        self
    }
}

pub(super) struct OutlinedChunk {
    /// Helper symbol name, e.g. `f275_c0`.
    pub(super) name: String,
    /// Full C parameter signature (without return type), e.g. `Ctx *restrict, uint8_t *restrict, ...`.
    pub(super) params_sig: String,
    pub(super) source: String,
    pub(super) called_funcs: BTreeSet<usize>,
    pub(super) called_cis: BTreeSet<usize>,
    pub(super) insns: usize,
}

pub(super) struct EmittedFn {
    pub(super) index: usize,
    pub(super) source: String,
    pub(super) called_funcs: BTreeSet<usize>,
    pub(super) called_cis: BTreeSet<usize>,
    pub(super) insns: usize,
    pub(super) n_locals: usize,
    pub(super) has_loops: bool,
    pub(super) n_labels: usize,
    /// Optional per-function state header `(filename, contents)` + parallel
    /// outlined helper chunks when this giant function was split across shards.
    pub(super) state_header: Option<(String, String)>,
    pub(super) chunks: Vec<OutlinedChunk>,
}

pub(super) struct OutlineCtx {
    /// Number of pre-seeded enclosing parent frames (`0..outer_count`).
    pub(super) outer_count: usize,
    /// Shared locals written by this chunk (written back to `st->l*` on normal/br exit).
    pub(super) write_shared_locals: Vec<u32>,
    /// Written `reg_globals` (written back to `st->gv*` on normal/br exit).
    pub(super) write_reg_globals: Vec<u32>,
    /// Parent function's return ABI (for packing `st->ret` on `return`).
    pub(super) parent_ret_abi: CRetAbi,
    /// Outer frame indices (`1..outer_count`) actually targeted by branches in this chunk.
    pub(super) outer_exits: BTreeSet<usize>,
    /// Whether this chunk emitted a function `return` (`return 1u;`).
    pub(super) used_return: bool,
    /// Typed branch-result slots needed on `st->br_{k}_{tag}` for outer exits.
    pub(super) outer_br_slots: BTreeMap<(usize, &'static str), &'static str>,
}

pub(super) struct CEmitter {
    pub(super) s: String,
    pub(super) next: usize,
    pub(super) ret_abi: CRetAbi,
    pub(super) stack: Vec<(String, ValType)>,
    pub(super) deps: Vec<Dep>,
    pub(super) frames: Vec<Frame>,
    pub(super) dead: usize,
    pub(super) pending: Vec<usize>,
    pub(super) globals_set: Vec<u32>,
    pub(super) globals_return_store: Vec<u32>,
    pub(super) globals_reloaded: Vec<u32>,
    pub(super) globals_cached: BTreeSet<u32>,
    pub(super) dirty_globals: BitSet,
    pub(super) n_globals: usize,
    pub(super) reg_globals: Vec<u32>,
    pub(super) uses_ml: bool,
    pub(super) called_funcs: BTreeSet<usize>,
    pub(super) called_cis: BTreeSet<usize>,
    /// Reusable scratch variables declared ONCE at function entry to prevent
    /// LLVM SROA / RegAlloc blowup on large functions.
    pub(super) scratch_decls: BTreeMap<String, String>,
    /// Whether shared trap labels are referenced.
    pub(super) used_oob: bool,
    pub(super) used_table_oob: bool,
    pub(super) used_tr_label: bool,
    /// Set when emitting an outlined region chunk instead of a top-level function.
    pub(super) outline: Option<OutlineCtx>,
    /// Straight-line `(const_u32, max_u32)` bounds for `I32` locals, cleared at CFG joins.
    pub(super) local_bounds: BTreeMap<u32, (Option<u32>, Option<u32>)>,
    pub(super) budget: usize,
    pub(super) over: bool,
}

impl CEmitter {
    pub(super) fn line(&mut self, text: &str) {
        if self.over || self.s.len() + text.len() + 8 > self.budget {
            self.over = true;
            return;
        }
        self.s.push_str("  ");
        self.s.push_str(text);
        self.s.push('\n');
    }

    pub(super) fn declare(&mut self, name: &str, c_ty: &str) -> String {
        self.scratch_decls
            .entry(name.to_string())
            .or_insert_with(|| c_ty.to_string());
        name.to_string()
    }

    pub(super) fn slot_var(&mut self, t: ValType, slot: usize) -> Res<String> {
        let name = format!("sv_{}_{slot}", c_ty_tag(t));
        self.declare(&name, c_type(t)?);
        Ok(name)
    }

    pub(super) fn trap_oob_goto(&mut self) -> &'static str {
        self.used_oob = true;
        "goto wt_oob;"
    }

    pub(super) fn trap_table_oob_goto(&mut self) -> &'static str {
        self.used_table_oob = true;
        "goto wt_toob;"
    }

    pub(super) fn trap_code_goto(&mut self, code_expr: &str) -> String {
        self.used_tr_label = true;
        self.declare("wt_tc", "uint8_t");
        format!("{{ wt_tc = (uint8_t)({code_expr}); goto wt_trap; }}")
    }

    pub(super) fn store_globals_return(&mut self) {
        for x in self.globals_return_store.clone() {
            if self.dirty_globals.contains(x) {
                self.line(&format!("ctx->g{x} = gv{x};"));
            }
        }
    }

    pub(super) fn store_globals_all_dirty(&mut self) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x) {
                self.line(&format!("ctx->g{x} = gv{x};"));
            }
        }
    }

    pub(super) fn flush_all_dirty_globals(&mut self) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x) {
                self.line(&format!("ctx->g{x} = gv{x};"));
                self.dirty_globals.remove(x);
            }
        }
    }

    pub(super) fn store_globals_for_call(&mut self, module: &Module, callee: usize) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x)
                && (module.fn_reads[callee].contains(x) || module.fn_writes[callee].contains(x))
            {
                self.line(&format!("ctx->g{x} = gv{x};"));
                self.dirty_globals.remove(x);
            }
        }
        if module.reserve_imports[callee] {
            for g in self.reg_globals.clone() {
                if module.fn_reads[callee].contains(g) || module.fn_writes[callee].contains(g) {
                    self.line(&format!("ctx->g{g} = gv{g};"));
                }
            }
        }
    }

    pub(super) fn load_globals_after_call(&mut self, module: &Module, callee: usize) {
        for x in self.globals_reloaded.clone() {
            if module.fn_net_writes[callee].contains(x) {
                self.line(&format!("gv{x} = ctx->g{x};"));
                self.dirty_globals.remove(x);
            }
        }
    }

    pub(super) fn store_globals_for_ci(&mut self, module: &Module, ci_id: usize) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x)
                && (module.ci_reads[ci_id].contains(x) || module.ci_writes[ci_id].contains(x))
            {
                self.line(&format!("ctx->g{x} = gv{x};"));
                self.dirty_globals.remove(x);
            }
        }
        if module.ci_targets[ci_id]
            .iter()
            .any(|&(_, f)| module.reserve_imports[f])
        {
            for g in self.reg_globals.clone() {
                if module.ci_reads[ci_id].contains(g) || module.ci_writes[ci_id].contains(g) {
                    self.line(&format!("ctx->g{g} = gv{g};"));
                }
            }
        }
    }

    pub(super) fn load_globals_after_ci(&mut self, module: &Module, ci_id: usize) {
        for x in self.globals_reloaded.clone() {
            if module.ci_net_writes[ci_id].contains(x) {
                self.line(&format!("gv{x} = ctx->g{x};"));
                self.dirty_globals.remove(x);
            }
        }
    }

    pub(super) fn refresh_ml(&mut self, module: &Module) {
        if self.uses_ml && module.fixed32.is_none() {
            self.line("ml = ctx->mem.len;");
            self.line("WT_ASSUME_MEM0_MIN(ml);");
        }
    }

    pub(super) fn pop(&mut self) -> Res<(String, ValType)> {
        self.pop_dep().map(|(v, t, _)| (v, t))
    }

    pub(super) fn pop_dep(&mut self) -> Res<(String, ValType, Dep)> {
        let (v, t) = self
            .stack
            .pop()
            .ok_or_else(|| "operand stack underflow".to_string())?;
        let dep = self.deps.pop().unwrap_or_default();
        Ok((v, t, dep))
    }

    /// Evaluates `expr` into reusable slot variable `sv_{t}_{slot}` and pushes it.
    pub(super) fn push(&mut self, t: ValType, expr: &str) -> Res<()> {
        self.push_bounded(t, expr, None, None)
    }

    pub(super) fn push_bounded(
        &mut self,
        t: ValType,
        expr: &str,
        const_u32: Option<u32>,
        max_u32: Option<u32>,
    ) -> Res<()> {
        let slot = self.stack.len();
        // Any pending expression on the stack below `slot` that reads a slot
        // `>= slot` must be materialized before `sv_{t}_{slot}` is overwritten.
        self.materialize(|d| d.max_slot.is_some_and(|s| s >= slot), None)?;
        let v = self.slot_var(t, slot)?;
        if expr != v {
            self.line(&format!("{v} = {expr};"));
        }
        self.stack.push((v, t));
        let mut dep = Dep::slot_ref(slot);
        dep.const_u32 = const_u32;
        dep.max_u32 = max_u32;
        self.deps.push(dep);
        Ok(())
    }

    pub(super) fn push_plain(&mut self, t: ValType, value: String) {
        self.stack.push((value, t));
        self.deps.push(Dep::default());
    }

    pub(super) fn push_plain_i32_const(&mut self, value: String, v: u32) {
        self.stack.push((value, ValType::I32));
        self.deps.push(Dep {
            const_u32: Some(v),
            max_u32: Some(v),
            ..Dep::default()
        });
    }

    pub(super) fn push_slot_existing(&mut self, t: ValType, slot: usize, var: String) {
        self.stack.push((var, t));
        self.deps.push(Dep::slot_ref(slot));
    }

    pub(super) fn push_pure(&mut self, t: ValType, expr: &str, dep: Dep) -> Res<()> {
        if expr.len() > MAX_EXPRESSION {
            return self.push_bounded(t, expr, dep.const_u32, dep.max_u32);
        }
        let at = self.stack.len();
        while self.pending.last().is_some_and(|&k| k >= at) {
            self.pending.pop();
        }
        if self.pending.len() >= MAX_PENDING {
            let deps = &self.deps;
            self.pending.retain(|&k| deps[k].pending);
            let excess = self.pending.len().saturating_sub(MAX_PENDING / 2);
            let oldest: Vec<usize> = self.pending[..excess].to_vec();
            self.materialize(|_| true, Some(&oldest))?;
        }
        self.stack.push((format!("({expr})"), t));
        self.pending.push(at);
        self.deps.push(Dep {
            pending: true,
            ..dep
        });
        Ok(())
    }

    pub(super) fn materialize(
        &mut self,
        reads: impl Fn(&Dep) -> bool,
        only: Option<&[usize]>,
    ) -> Res<()> {
        let len = self.stack.len();
        self.pending.retain(|&k| k < len && self.deps[k].pending);
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        // If we materialize slot `k` (overwriting `sv_{t}_{k}`), any earlier
        // pending slot `j < k` whose expression references a slot `>= k` MUST
        // also be materialized first so its input `sv_{t}_{k}` is not clobbered.
        let mut mark = vec![false; pending.len()];
        let mut min_written = usize::MAX;
        for idx in (0..pending.len()).rev() {
            let k = pending[idx];
            let direct = reads(&self.deps[k]) && only.is_none_or(|only| only.contains(&k));
            let clobbered = min_written != usize::MAX
                && self.deps[k].max_slot.is_some_and(|s| s >= min_written);
            if direct || clobbered {
                mark[idx] = true;
                min_written = min_written.min(k);
            }
        }
        let mut still = Vec::with_capacity(pending.len());
        for (idx, k) in pending.into_iter().enumerate() {
            if !mark[idx] {
                still.push(k);
                continue;
            }
            let (expr, t) = self.stack[k].clone();
            let v = self.slot_var(t, k)?;
            self.line(&format!("{v} = {expr};"));
            self.stack[k].0 = v;
            let (const_u32, max_u32) = (self.deps[k].const_u32, self.deps[k].max_u32);
            let mut slot_dep = Dep::slot_ref(k);
            slot_dep.const_u32 = const_u32;
            slot_dep.max_u32 = max_u32;
            self.deps[k] = slot_dep;
        }
        self.pending = still;
        Ok(())
    }

    pub(super) fn top(&self, n: usize) -> Res<Vec<String>> {
        if self.stack.len() < n {
            return Err("operand stack underflow".into());
        }
        Ok(self.stack[self.stack.len() - n..]
            .iter()
            .map(|(v, _)| v.clone())
            .collect())
    }

    pub(super) fn assign(
        &mut self,
        vars: &[String],
        types: &[ValType],
        values: &[String],
    ) -> Res<()> {
        match vars.len() {
            0 => {}
            1 => {
                if vars[0] != values[0] {
                    self.line(&format!("{} = {};", vars[0], values[0]));
                }
            }
            _ => {
                let mut temps = Vec::with_capacity(vars.len());
                for (k, (&t, val)) in types.iter().zip(values).enumerate() {
                    let tmp = format!("at_{k}_{}", c_ty_tag(t));
                    self.declare(&tmp, c_type(t)?);
                    self.line(&format!("{tmp} = {val};"));
                    temps.push(tmp);
                }
                for (var, tmp) in vars.iter().zip(temps) {
                    self.line(&format!("{var} = {tmp};"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn branch(&mut self, depth: usize) -> Res<()> {
        let at = self
            .frames
            .len()
            .checked_sub(depth + 1)
            .ok_or("branch depth")?;
        if let Some(outer_count) = self.outline.as_ref().map(|o| o.outer_count)
            && at < outer_count
        {
            if at == 0 {
                let values = self.top(self.frames[0].results.len())?;
                let parent_abi = self.outline.as_ref().unwrap().parent_ret_abi.clone();
                if parent_abi != CRetAbi::Void {
                    self.line(&format!("st->ret = {};", c_ret_ok(&parent_abi, &values)));
                }
                self.store_globals_all_dirty();
                self.outline.as_mut().unwrap().used_return = true;
                self.line("return 1u;");
                return Ok(());
            }
            let tys = self.frames[at].results.clone();
            let values = self.top(tys.len())?;
            for (k, (v, &t)) in values.iter().zip(&tys).enumerate() {
                let tag = c_ty_tag(t);
                let cty = c_type(t)?;
                self.outline
                    .as_mut()
                    .unwrap()
                    .outer_br_slots
                    .insert((k, tag), cty);
                self.line(&format!("st->br_{k}_{tag} = {v};"));
            }
            let w_locals = self.outline.as_ref().unwrap().write_shared_locals.clone();
            let w_regs = self.outline.as_ref().unwrap().write_reg_globals.clone();
            for x in w_locals {
                self.line(&format!("st->l{x} = l{x};"));
            }
            for g in w_regs {
                self.line(&format!("st->gv{g} = gv{g};"));
            }
            self.store_globals_all_dirty();
            self.outline.as_mut().unwrap().outer_exits.insert(at);
            self.line(&format!("return {}u;", 2 + at));
            return Ok(());
        }
        let (kind, label) = (self.frames[at].kind, self.frames[at].label);
        match kind {
            Kind::Function => {
                let values = self.top(self.frames[at].results.len())?;
                self.store_globals_return();
                self.line(&format!("return {};", c_ret_ok(&self.ret_abi, &values)));
            }
            Kind::Loop => {
                let vars = self.frames[at].loop_vars.clone();
                let values = self.top(vars.len())?;
                let tys: Vec<ValType> = self.stack[self.stack.len() - vars.len()..]
                    .iter()
                    .map(|(_, t)| *t)
                    .collect();
                self.assign(&vars, &tys, &values)?;
                self.line(&format!("goto L{label}_head;"));
            }
            Kind::Block | Kind::If => {
                let dirty = self.dirty_globals.clone();
                self.frames[at].end_dirty.union_with(&dirty);
                let vars = self.frames[at].result_vars.clone();
                let tys = self.frames[at].results.clone();
                let values = self.top(vars.len())?;
                self.assign(&vars, &tys, &values)?;
                self.line(&format!("goto L{label}_end;"));
            }
        }
        Ok(())
    }

    pub(super) fn set_unreachable(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.unreachable = true;
        }
    }
}

pub(super) fn fn_is_inline_helper(module: &Module, f: usize) -> bool {
    if f < module.imports.len()
        || module.is_squid_cold(f)
        || module.fn_direct_callers[f] == 0
        || module.fn_in_cycle[f]
        || module.start == Some(f as u32)
        || module.exported_funcs.contains(&f)
    {
        return false;
    }
    let insns = module.fn_insns[f];
    let callers = module.fn_direct_callers[f];
    if module.fn_has_loops[f] {
        return insns <= INLINE_LOOP_HOT_MAX_INSNS && callers >= INLINE_LOOP_HOT_MIN_CALLERS;
    }
    insns <= INLINE_TINY_MAX_INSNS
        || (insns <= INLINE_SMALL_MAX_INSNS && callers >= INLINE_SMALL_MIN_CALLERS)
        || (insns <= INLINE_HOT_MAX_INSNS && callers >= INLINE_HOT_MIN_CALLERS)
}

pub(super) fn emit_c_function(
    module: &Module,
    multi: &MultiRets,
    index: usize,
    declared_locals: &[ValType],
    code: &[Instruction],
    is_inline_leaf: bool,
    budget: usize,
) -> Res<EmittedFn> {
    let ty = &module.types[index];
    let fn_abi = multi.lookup(&ty.results);
    let fn_reg_globals = module.fn_reg_globals(index);
    let reg_set: BTreeSet<u32> = fn_reg_globals.iter().copied().collect();
    let n_globals = module.globals.len();
    let n_params = ty.params.len();
    let mut locals = ty.params.clone();
    locals.extend_from_slice(declared_locals);

    if !is_inline_leaf
        && code.len() >= OUTLINE_MIN_INSNS
        && locals.len() <= OUTLINE_MAX_LOCALS
        && let Some(outlined) = try_outline_c_function(module, multi, index, &locals, code, budget)?
    {
        return Ok(outlined);
    }

    let mut uses: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
    let mut callee_touches = BitSet::new(n_globals);
    let mut call_targets: Vec<usize> = Vec::new();
    let mut ci_calls: Vec<usize> = Vec::new();
    let mut sites = 1usize;
    let mut uses_ml = false;
    let is_fixed = module.fixed32.is_some();
    visit_live(code, &module.noreturn_imports, |i| {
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
                let c = *c as usize;
                call_targets.push(c);
                if let Some(r) = module.fn_reads.get(c) {
                    callee_touches.union_with(r);
                }
                if let Some(w) = module.fn_writes.get(c) {
                    callee_touches.union_with(w);
                }
            }
            (0x11, Immediate::Pair(ti, tbl)) => {
                sites += 1;
                if let Some(&ci_id) = module.ci_index.get(&(*tbl, *ti)) {
                    ci_calls.push(ci_id);
                    callee_touches.union_with(&module.ci_reads[ci_id]);
                    callee_touches.union_with(&module.ci_writes[ci_id]);
                }
            }
            (0x12..=0x15, _) => sites += 1,
            (op, _) if !is_fixed && uses_memory_length(op) => {
                uses_ml = true;
            }
            _ => {}
        }
    });

    let mut ranked: Vec<(u32, usize, usize)> =
        uses.into_iter().map(|(x, (r, w))| (x, r, w)).collect();
    ranked.sort_by_key(|&(x, r, w)| (std::cmp::Reverse(r + w), x));
    let allowance = GLOBAL_LINES_PER_INSTRUCTION * code.len() + 64;
    let mut cost = 0;
    let mut cached = reg_set.clone();
    let mut init_cached = Vec::new();
    let mut set = Vec::new();
    let mut return_store = Vec::new();
    let mut globals_reloaded = Vec::new();
    for (x, reads, writes) in ranked {
        let is_set = writes > 0;
        let mutable = module.globals_mutable[x as usize];
        if mutable {
            let mut spill_sites = 0usize;
            let mut reload_sites = 0usize;
            for &c in &call_targets {
                if is_set && (module.fn_reads[c].contains(x) || module.fn_writes[c].contains(x)) {
                    spill_sites += 1;
                }
                if module.fn_net_writes[c].contains(x) {
                    reload_sites += 1;
                }
            }
            for &ci_id in &ci_calls {
                if is_set
                    && (module.ci_reads[ci_id].contains(x) || module.ci_writes[ci_id].contains(x))
                {
                    spill_sites += 1;
                }
                if module.ci_net_writes[ci_id].contains(x) {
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
            if !(module.fn_preserves[index].contains(x) && !callee_touches.contains(x)) {
                return_store.push(x);
            }
        }
        if mutable {
            globals_reloaded.push(x);
        }
    }
    init_cached.sort_unstable();
    set.sort_unstable();
    return_store.sort_unstable();
    globals_reloaded.sort_unstable();

    let mut loop_written_globals: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    if !set.is_empty() {
        let mut open_loops: Vec<(usize, usize)> = Vec::new();
        let mut depth = 0usize;
        for (pc, i) in code.iter().enumerate() {
            match i.opcode {
                0x02 | 0x04 => depth += 1,
                0x03 => {
                    depth += 1;
                    open_loops.push((pc, depth));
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
                        for &(lpc, _) in &open_loops {
                            let v = loop_written_globals.entry(lpc).or_default();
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

    let ml_expr: String = match module.fixed32 {
        Some(bytes) => format!("{bytes}ULL"),
        None => "ml".into(),
    };

    let mut e = CEmitter {
        s: String::with_capacity(code.len() * 36),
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
        globals_set: set,
        globals_return_store: return_store,
        globals_reloaded,
        globals_cached: cached,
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

    let mut pc = 0usize;
    let mut cstore_id = 0usize;
    let mut coalesced_ops = 0usize;
    // With at least one full Wasm page below 4 GiB, a run whose i32
    // address would wrap already traps on its first load. This lets the
    // C emitter use one nonwrapping memory check for the entire run.
    let coalesce_simd_loads = usize::BITS >= 64
        && (1..=u32::MAX as usize).contains(&module.cap32)
        && code
            .iter()
            .filter(|insn| insn.opcode == 0xfd00)
            .take(2)
            .count()
            == 2;
    while pc < code.len() {
        if code[pc].opcode == 0x03 {
            host_range::try_emit(
                module,
                multi,
                &locals,
                &ml_expr,
                &mut e,
                code,
                pc,
                &loop_written_globals,
            )?;
        }
        if coalesce_simd_loads
            && e.frames.last().is_some_and(|f| !f.unreachable)
            && let Some(end) = simd::match_load_run(code, pc, &locals)
        {
            simd::emit_load_run(
                module,
                multi,
                &locals,
                &ml_expr,
                &mut e,
                code,
                pc,
                end,
                &loop_written_globals,
            )?;
            pc = end;
            if e.over {
                return Err(format!(
                    "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                ));
            }
            continue;
        }
        if !module.memory64
            && e.frames.last().is_some_and(|f| !f.unreachable)
            && let Some((next_pc, ops)) =
                try_emit_coalesced_mem_run(&mut e, code, pc, &locals, &ml_expr, &mut cstore_id)?
        {
            coalesced_ops += ops;
            pc = next_pc;
            if e.over {
                return Err(format!(
                    "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                ));
            }
            continue;
        }
        let i = &code[pc];
        emit_c_insn(
            module,
            multi,
            &locals,
            &ml_expr,
            &mut e,
            pc,
            i,
            &loop_written_globals,
        )
        .map_err(|err| format!("function {index} insn {pc} ({:#x}): {err}", i.opcode))?;
        if e.over {
            return Err(format!(
                "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
            ));
        }
        if e.frames.len() > MAX_NESTING {
            return Err(format!(
                "function {index} insn {pc}: blocks nested deeper than {MAX_NESTING}"
            ));
        }
        if e.frames.is_empty() {
            break;
        }
        pc += 1;
    }

    // Assemble function header + single declaration block + body + shared trap labels.
    // For functions with > 64 locals/scratches, emit a tiny pre-prologue entry stub checking
    // remaining thread stack headroom against the conservative frame estimate BEFORE entering
    // a `noinline` body so a large compiler-generated prologue cannot hit the stack guard page.
    let mut out =
        String::with_capacity(e.s.len() + locals.len() * 24 + e.scratch_decls.len() * 24 + 512);
    let ret_ty = c_ret_type(&fn_abi);
    let params = c_fn_params(module, index, true)?;
    let frame_slots = locals.len().saturating_add(e.scratch_decls.len());
    let need_large_stub = frame_slots > 64;
    let frame_est = (frame_slots as u64).saturating_mul(24).saturating_add(8192);
    let cold_attr = if module.is_squid_cold(index) {
        "WT_COLD "
    } else {
        ""
    };
    if need_large_stub {
        let body_name = if is_inline_leaf {
            format!("f{index}_inl_body")
        } else {
            format!("f{index}_body")
        };
        let body_attr = if module.is_squid_cold(index) {
            "WT_COLD"
        } else {
            "__attribute__((noinline))"
        };
        writeln!(out, "static {body_attr} {ret_ty} {body_name}({params}) {{").unwrap();
    } else if is_inline_leaf {
        writeln!(out, "static inline {ret_ty} f{index}_inl({params}) {{").unwrap();
    } else {
        writeln!(out, "{cold_attr}{ret_ty} f{index}({params}) {{").unwrap();
    }
    if !need_large_stub && !module.fn_no_stack_check[index] {
        let st = c_ret_trap(&fn_abi, "TRAP_CALL_STACK");
        writeln!(out, "  uint8_t sp_probe;\n  if (WT_UNLIKELY((uintptr_t)&sp_probe <= ctx->stack_floor)) return {st};").unwrap();
    }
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
    for (i, t) in locals.iter().enumerate().skip(n_params) {
        writeln!(out, "  {} l{i} = {};", c_type(*t)?, c_zero(*t)?).unwrap();
    }
    for &x in &init_cached {
        let t = module.globals[x as usize].0;
        writeln!(out, "  {} gv{x} = ctx->g{x};", c_type(t)?).unwrap();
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
    if need_large_stub {
        let st = c_ret_trap(&fn_abi, "TRAP_CALL_STACK");
        let call_args = c_fn_call_args(module, index);
        if is_inline_leaf {
            writeln!(
                out,
                "static inline {ret_ty} f{index}_inl({params}) {{\n  uint8_t sp_probe;\n  uintptr_t sp = (uintptr_t)&sp_probe;\n  if (WT_UNLIKELY(sp <= ctx->stack_floor || sp - ctx->stack_floor < {frame_est}ULL)) return {st};\n  return f{index}_inl_body({call_args});\n}}\n"
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "{cold_attr}{ret_ty} f{index}({params}) {{\n  uint8_t sp_probe;\n  uintptr_t sp = (uintptr_t)&sp_probe;\n  if (WT_UNLIKELY(sp <= ctx->stack_floor || sp - ctx->stack_floor < {frame_est}ULL)) return {st};\n  return f{index}_body({call_args});\n}}\n"
            )
            .unwrap();
        }
    }

    let effective_insns = code.len().saturating_sub(coalesced_ops * 3);
    Ok(EmittedFn {
        index,
        source: out,
        called_funcs: e.called_funcs,
        called_cis: e.called_cis,
        insns: effective_insns,
        n_locals: locals.len(),
        has_loops: module.fn_has_loops[index],
        n_labels: e.next,
        state_header: None,
        chunks: Vec::new(),
    })
}

/// Collects inline helpers transitively reachable from `roots` in topological
/// callee-before-caller order, plus every non-inline function / non-table CI
/// called by those helpers.
pub(super) fn collect_inline_closure(
    roots: &BTreeSet<usize>,
    inline_helpers: &BTreeMap<usize, EmittedFn>,
    needed_ext_fns: &mut BTreeSet<usize>,
    needed_cis: &mut BTreeSet<usize>,
) -> Vec<usize> {
    fn dfs(
        f: usize,
        inline_helpers: &BTreeMap<usize, EmittedFn>,
        visited: &mut BTreeSet<usize>,
        order: &mut Vec<usize>,
        needed_ext_fns: &mut BTreeSet<usize>,
        needed_cis: &mut BTreeSet<usize>,
    ) {
        if !visited.insert(f) {
            return;
        }
        let Some(ef) = inline_helpers.get(&f) else {
            return;
        };
        needed_cis.extend(ef.called_cis.iter().copied());
        for &callee in &ef.called_funcs {
            if inline_helpers.contains_key(&callee) {
                dfs(
                    callee,
                    inline_helpers,
                    visited,
                    order,
                    needed_ext_fns,
                    needed_cis,
                );
            } else {
                needed_ext_fns.insert(callee);
            }
        }
        order.push(f);
    }
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    for &r in roots {
        if inline_helpers.contains_key(&r) {
            dfs(
                r,
                inline_helpers,
                &mut visited,
                &mut order,
                needed_ext_fns,
                needed_cis,
            );
        } else {
            needed_ext_fns.insert(r);
        }
    }
    order
}

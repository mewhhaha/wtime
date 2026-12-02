//! Rust function emission, pending expressions, and emitter state.

use super::abi::{RetAbi, fn_return_type, ok_return_expr, ret_abi, ret_err_expr, rust_type, zero};
use super::analysis::{BitSet, visit_live};
use super::module::Module;
use super::{
    GLOBAL_LINES_PER_INSTRUCTION, Kind, MAX_LOCALS, MAX_NESTING, MAX_PENDING, MAX_SOURCE_BYTES,
    Res, Target,
};
use std::fmt::Write as _;
use wtime_types::ValType;
use wtime_validate::{DecodedModule, Immediate, Instruction};

/// Non-recursive inlining thresholds.
const INLINE_INSTRUCTIONS: usize = 80;
const INLINE_LEAF_INSTRUCTIONS: usize = 350;
const INLINE_LEAF_MAX_CALLERS: usize = 3;
const INLINE_SINGLE_CALLER_INSTRUCTIONS: usize = 400;

/// Chunked 64-bit flat-region specialization bounds (for non-growing regions
/// guarded by `if mf`).
const FLAT_REGION_MAX_INSTRUCTIONS: usize = 2_000;
const FLAT_LOOP_MIN_MEM_OPS: usize = 2;
const FLAT_BLOCK_MIN_MEM_OPS: usize = 12;

impl Module {
    /// The defined functions: (index, source).
    pub(super) fn functions(
        &self,
        m: &DecodedModule,
        deadline: Option<std::time::Instant>,
    ) -> Res<Vec<(usize, String)>> {
        let base = self.imports.len();
        let mut functions = Vec::new();
        let locals: usize = m.code.iter().map(|body| body.locals.len()).sum();
        if locals > MAX_LOCALS {
            return Err(format!(
                "the module declares {locals} locals, more than {MAX_LOCALS}"
            ));
        }
        let mut total = 0;
        for (k, body) in m.code.iter().enumerate() {
            if let Some(dl) = deadline
                && (k & 63) == 0
                && std::time::Instant::now() >= dl
            {
                return Err("rust codegen function emission: exceeded build time limit".into());
            }
            let index = base + k;
            let mut s = String::new();
            let f = Function::new(self, index, &body.locals)?;
            f.emit(&body.instructions, &mut s, MAX_SOURCE_BYTES - total)
                .map_err(|e| format!("function {index}: {e}"))?;
            total += s.len();
            if total > MAX_SOURCE_BYTES {
                return Err(format!(
                    "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                ));
            }
            functions.push((index, s));
        }
        Ok(functions)
    }
}

/// `line` without the parentheses that enclose a whole value: an assigned
/// or initializing value, an argument, a tuple element or an `if`
/// condition. Operands are parenthesized when they are pushed, which keeps
/// operator precedence right; where an operand stands alone the
/// parentheses are noise, and rustc's `unused_parens` lint spends time on
/// each one. Tuples and `()` keep theirs.
pub(super) fn bare_operands(line: &str) -> String {
    let b = line.as_bytes();
    if !line.is_ascii() || line.trim_start().starts_with("//") {
        return line.to_string();
    }
    // The matching close of each open parenthesis, and whether the group
    // has a comma at its own level.
    let mut close = vec![usize::MAX; b.len()];
    let mut comma = vec![false; b.len()];
    let mut open = Vec::new();
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'(' => open.push(i),
            b')' => {
                let Some(o) = open.pop() else {
                    return line.to_string();
                };
                close[o] = i;
            }
            b',' => {
                if let Some(&o) = open.last() {
                    comma[o] = true;
                }
            }
            // Generated code has no char literals: `'` only starts labels.
            b'"' => return line.to_string(),
            _ => {}
        }
    }
    if !open.is_empty() {
        return line.to_string();
    }
    let mut drop = vec![false; b.len()];
    for o in 0..b.len() {
        let c = close[o];
        if c == usize::MAX || c == o + 1 || comma[o] {
            continue;
        }
        let before = &line[..o];
        let after = &line[c + 1..];
        // An assignment's `=`, not a comparison's.
        let assigned =
            before.ends_with("= ") && !before[..before.len() - 2].ends_with(['=', '!', '<', '>']);
        let condition = before.ends_with("if ")
            && !before[..before.len() - 3]
                .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        let alone_before = assigned || before.ends_with('(') || before.ends_with(", ") || condition;
        let alone_after = after.starts_with(';')
            || after.starts_with(')')
            || after.starts_with(',')
            || after.starts_with(" {");
        // `= (a)` before ` {` would be a block, not a condition.
        if alone_before && alone_after && (condition || !after.starts_with(" {")) {
            drop[o] = true;
            drop[c] = true;
        }
    }
    line.bytes()
        .enumerate()
        .filter(|(i, _)| !drop[*i])
        .map(|(_, c)| c as char)
        .collect()
}

pub(super) struct Frame {
    pub(super) kind: Kind,
    pub(super) label: usize,
    pub(super) results: Vec<ValType>,
    /// Stack height below the frame's params.
    pub(super) height: usize,
    pub(super) unreachable: bool,
    /// Variables that hold the frame's results (block, if) or params (loop).
    pub(super) result_vars: Vec<String>,
    pub(super) loop_vars: Vec<String>,
    /// The params as the if found them, for its else.
    pub(super) if_params: Vec<(String, ValType)>,
    pub(super) has_else: bool,
    /// Conservative dirty-global sets for sound `ctx.g{x}` spill tracking.
    pub(super) if_entry_dirty: BitSet,
    pub(super) end_dirty: BitSet,
}

pub(super) struct Function<'a> {
    pub(super) module: &'a Module,
    index: usize,
    pub(super) locals: Vec<ValType>,
    n_params: usize,
}

pub(super) struct Emitter {
    s: String,
    pub(super) next: usize,
    pub(super) ret_abi: RetAbi,
    /// The operand stack: each value's Rust expression and type. An
    /// expression is a variable, a literal, or a pure expression (no trap,
    /// no side effect) whose reads are in `deps` at the same position.
    pub(super) stack: Vec<(String, ValType)>,
    pub(super) deps: Vec<Dep>,
    pub(super) frames: Vec<Frame>,
    /// Nesting of blocks inside dead code being skipped.
    pub(super) dead: usize,
    /// Stack positions that held pending expressions when pushed, in
    /// increasing order; some may since have been evaluated or popped.
    /// `materialize` visits these instead of the whole stack.
    pending: Vec<usize>,
    /// The globals the function sets (excluding register-passed preserved
    /// globals), which it stores back to `ctx` before calls that read/write
    /// them; `globals_return_store` omits globals proven preserved when no
    /// callee inside this function reads or writes them.
    pub(super) globals_set: Vec<u32>,
    globals_return_store: Vec<u32>,
    globals_reloaded: Vec<u32>,
    /// The globals held in locals (including register-passed preserved globals).
    pub(super) globals_cached: std::collections::BTreeSet<u32>,
    /// Cached `globals_set` entries whose local `gv{x}` may currently differ
    /// from `ctx.g{x}` along some reachable path.
    pub(super) dirty_globals: BitSet,
    pub(super) n_globals: usize,
    /// Preserved globals passed by value into this function.
    pub(super) reg_globals: Vec<u32>,
    /// Whether this function keeps `ml: usize` (the active direct memory length)
    /// and (in chunked 64-bit mode) `mf: bool` (`ctx.outer.is_flat()`).
    pub(super) uses_ml: bool,
    /// Inside an `if mf { ... }` non-growing region of a chunked 64-bit function:
    /// all memory ops emit flat `m64::fl*`/`fs*`/`fcopy_n`/`ffill_n`.
    pub(super) in_flat_region: bool,
    /// The bytes this function's body may take, and whether it went past:
    /// checked as lines are written, so that no module makes the generator
    /// build an oversized string before the total is checked.
    budget: usize,
    over: bool,
}

/// What a pending pure expression reads, and so what must not change before
/// it is evaluated.
#[derive(Clone, Default)]
pub(super) struct Dep {
    pub(super) locals: Vec<u32>,
    pub(super) globals: bool,
    /// Not a variable or a literal: evaluated where it is used.
    pending: bool,
}

impl Dep {
    pub(super) fn local(x: u32) -> Dep {
        Dep {
            locals: vec![x],
            globals: false,
            pending: true,
        }
    }
    pub(super) fn global() -> Dep {
        Dep {
            locals: vec![],
            globals: true,
            pending: true,
        }
    }
    pub(super) fn union(mut self, other: &Dep) -> Dep {
        for x in &other.locals {
            if !self.locals.contains(x) {
                self.locals.push(*x);
            }
        }
        self.globals |= other.globals;
        self.pending = true;
        self
    }
}

/// Expressions longer than this are bound to a variable.
const MAX_EXPRESSION: usize = 300;

impl Emitter {
    /// Stores modified dirty cached globals back to `ctx` before returning,
    /// omitting globals proven preserved whose `ctx` slot was never touched.
    pub(super) fn store_globals_return(&mut self) {
        for x in self.globals_return_store.clone() {
            if self.dirty_globals.contains(x) {
                self.line(&format!("ctx.g{x} = gv{x};"));
            }
        }
    }

    /// Stores only the dirty set cached globals that `callee` transitively
    /// reads or writes, marking them clean once flushed.
    pub(super) fn store_globals_for_call(&mut self, module: &Module, callee: usize) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x)
                && (module.fn_reads[callee].contains(x) || module.fn_writes[callee].contains(x))
            {
                self.line(&format!("ctx.g{x} = gv{x};"));
                self.dirty_globals.remove(x);
            }
        }
        // Host imports that can re-enter `goose.reserve` read preserved globals
        // from `ctx` inside `reserve(...)`.
        if module.reserve_imports[callee] {
            for g in self.reg_globals.clone() {
                if module.fn_reads[callee].contains(g) || module.fn_writes[callee].contains(g) {
                    self.line(&format!("ctx.g{g} = gv{g};"));
                }
            }
        }
    }

    /// Reloads only the cached mutable globals that `callee` may net-modify
    /// (skipping globals `callee` is proven to preserve).
    pub(super) fn load_globals_after_call(&mut self, module: &Module, callee: usize) {
        for x in self.globals_reloaded.clone() {
            if module.fn_net_writes[callee].contains(x) {
                self.line(&format!("gv{x} = ctx.g{x};"));
                self.dirty_globals.remove(x);
            }
        }
    }

    /// Stores dirty cached globals that any target of `ci_id` may read or write.
    pub(super) fn store_globals_for_ci(&mut self, module: &Module, ci_id: usize) {
        for x in self.globals_set.clone() {
            if self.dirty_globals.contains(x)
                && (module.ci_reads[ci_id].contains(x) || module.ci_writes[ci_id].contains(x))
            {
                self.line(&format!("ctx.g{x} = gv{x};"));
                self.dirty_globals.remove(x);
            }
        }
        if module.ci_targets[ci_id]
            .iter()
            .any(|&(_, f)| module.reserve_imports[f])
        {
            for g in self.reg_globals.clone() {
                if module.ci_reads[ci_id].contains(g) || module.ci_writes[ci_id].contains(g) {
                    self.line(&format!("ctx.g{g} = gv{g};"));
                }
            }
        }
    }

    /// Reloads cached globals that any target of `ci_id` may net-modify.
    pub(super) fn load_globals_after_ci(&mut self, module: &Module, ci_id: usize) {
        for x in self.globals_reloaded.clone() {
            if module.ci_net_writes[ci_id].contains(x) {
                self.line(&format!("gv{x} = ctx.g{x};"));
                self.dirty_globals.remove(x);
            }
        }
    }

    pub(super) fn fresh(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}{}", self.next)
    }

    pub(super) fn line(&mut self, text: &str) {
        if self.over || self.s.len() + text.len() + 65 > self.budget {
            self.over = true;
            return;
        }
        // Indentation stops deepening at 16 levels: deeply nested blocks
        // would otherwise make the source grow with the square of the nesting.
        let depth = self.frames.len().min(16);
        for _ in 0..depth {
            self.s.push_str("    ");
        }
        self.s.push_str(text);
        self.s.push('\n');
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

    /// Pushes `expr` of type `t` as a new variable, evaluated here.
    pub(super) fn push(&mut self, t: ValType, expr: &str) -> Res<()> {
        let v = self.fresh("v");
        let ty = rust_type(t)?;
        self.line(&format!("let {v}: {ty} = {expr};"));
        self.stack.push((v, t));
        self.deps.push(Dep::default());
        Ok(())
    }

    /// Pushes a variable or literal.
    pub(super) fn push_plain(&mut self, t: ValType, value: String) {
        self.stack.push((value, t));
        self.deps.push(Dep::default());
    }

    /// Pushes a pure expression reading `dep`, evaluated where it is used.
    pub(super) fn push_pure(&mut self, t: ValType, expr: &str, dep: Dep) -> Res<()> {
        if expr.len() > MAX_EXPRESSION {
            return self.push(t, expr);
        }
        // At most MAX_PENDING pending expressions: past that the oldest are
        // evaluated into variables now (they are pure, so evaluating them
        // early changes nothing), which keeps `materialize` cheap.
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

    /// Evaluates the pending expressions that `reads` into variables, in
    /// stack order.
    pub(super) fn materialize(
        &mut self,
        reads: impl Fn(&Dep) -> bool,
        only: Option<&[usize]>,
    ) -> Res<()> {
        let len = self.stack.len();
        self.pending.retain(|&k| k < len);
        let pending = std::mem::take(&mut self.pending);
        let mut still = Vec::with_capacity(pending.len());
        for k in pending {
            if !self.deps[k].pending {
                continue;
            }
            if !reads(&self.deps[k]) || only.is_some_and(|only| !only.contains(&k)) {
                still.push(k);
                continue;
            }
            {
                let (expr, t) = self.stack[k].clone();
                let v = self.fresh("v");
                self.line(&format!("let {v}: {} = {expr};", rust_type(t)?));
                self.stack[k].0 = v;
                self.deps[k] = Dep::default();
            }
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

    /// Assigns `values` to `vars`, all at once.
    pub(super) fn assign(&mut self, vars: &[String], values: &[String]) {
        match vars.len() {
            0 => {}
            1 => self.line(&format!("{} = {};", vars[0], values[0])),
            _ => {
                self.line(&format!("let t = ({});", values.join(", ")));
                for (k, v) in vars.iter().enumerate() {
                    self.line(&format!("{v} = t.{k};"));
                }
            }
        }
    }

    /// A branch to the frame `depth` levels out, taking its values from
    /// the top of the stack.
    pub(super) fn branch(&mut self, depth: usize) -> Res<()> {
        let at = self
            .frames
            .len()
            .checked_sub(depth + 1)
            .ok_or("branch depth")?;
        let (kind, label) = (self.frames[at].kind, self.frames[at].label);
        match kind {
            Kind::Function => {
                let values = self.top(self.frames[at].results.len())?;
                self.store_globals_return();
                self.line(&format!(
                    "return {};",
                    ok_return_expr(self.ret_abi, &values)
                ));
            }
            Kind::Loop => {
                let vars = self.frames[at].loop_vars.clone();
                let values = self.top(vars.len())?;
                self.assign(&vars, &values);
                self.line(&format!("continue 'L{label};"));
            }
            Kind::Block | Kind::If => {
                let dirty = self.dirty_globals.clone();
                self.frames[at].end_dirty.union_with(&dirty);
                let vars = self.frames[at].result_vars.clone();
                let values = self.top(vars.len())?;
                self.assign(&vars, &values);
                self.line(&format!("break 'L{label};"));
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

impl<'a> Function<'a> {
    fn new(module: &'a Module, index: usize, declared: &[ValType]) -> Res<Function<'a>> {
        let ty = &module.types[index];
        let mut locals = ty.params.clone();
        locals.extend_from_slice(declared);
        Ok(Function {
            module,
            index,
            locals,
            n_params: ty.params.len(),
        })
    }
}

impl Function<'_> {
    fn emit(&self, code: &[Instruction], out: &mut String, budget: usize) -> Res<()> {
        let ty = &self.module.types[self.index];
        let fn_abi = ret_abi(&ty.results);
        let fn_reg_globals = self.module.fn_reg_globals(self.index);
        let reg_set: std::collections::BTreeSet<u32> = fn_reg_globals.iter().copied().collect();
        let n_globals = self.module.globals.len();

        // Collect non-constant, non-register-passed globals used in live code,
        // per-global spill/reload call-site counts (for ROI filtering), and
        // globals touched by any reachable non-noreturn callee.
        let mut uses: std::collections::BTreeMap<u32, (usize, usize)> =
            std::collections::BTreeMap::new();
        let mut callee_touches = BitSet::new(n_globals);
        let mut call_targets: Vec<usize> = Vec::new();
        let mut ci_calls: Vec<usize> = Vec::new();
        let mut sites = 1usize;
        let mut uses_ml = false;
        let is_fixed = if self.module.memory64 {
            self.module.fixed64.is_some()
        } else {
            self.module.fixed32.is_some()
        };
        visit_live(code, &self.module.noreturn_imports, |i| {
            match (i.opcode, &i.immediate) {
                (0x23 | 0x24, Immediate::Index(x))
                    if (*x as usize) < n_globals
                        && self.module.global_consts[*x as usize].is_none()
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
                    if !self
                        .module
                        .noreturn_imports
                        .get(*c as usize)
                        .copied()
                        .unwrap_or(false) =>
                {
                    sites += 1;
                    let c = *c as usize;
                    call_targets.push(c);
                    if let Some(r) = self.module.fn_reads.get(c) {
                        callee_touches.union_with(r);
                    }
                    if let Some(w) = self.module.fn_writes.get(c) {
                        callee_touches.union_with(w);
                    }
                }
                (0x11, Immediate::Pair(ti, tbl)) => {
                    sites += 1;
                    if let Some(&ci_id) = self.module.ci_index.get(&(*tbl, *ti)) {
                        ci_calls.push(ci_id);
                        callee_touches.union_with(&self.module.ci_reads[ci_id]);
                        callee_touches.union_with(&self.module.ci_writes[ci_id]);
                    }
                }
                (0x12..=0x15, _) => sites += 1,
                (
                    0x28..=0x3e | 0x3f | 0x40 | 0xfc0a | 0xfc0b | 0xfd00..=0xfd0b | 0xfd54..=0xfd5d,
                    _,
                ) if !is_fixed => {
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
            let mutable = self.module.globals_mutable[x as usize];
            if mutable {
                let mut spill_sites = 0usize;
                let mut reload_sites = 0usize;
                for &c in &call_targets {
                    if is_set
                        && (self.module.fn_reads[c].contains(x)
                            || self.module.fn_writes[c].contains(x))
                    {
                        spill_sites += 1;
                    }
                    if self.module.fn_net_writes[c].contains(x) {
                        reload_sites += 1;
                    }
                }
                for &ci_id in &ci_calls {
                    if is_set
                        && (self.module.ci_reads[ci_id].contains(x)
                            || self.module.ci_writes[ci_id].contains(x))
                    {
                        spill_sites += 1;
                    }
                    if self.module.ci_net_writes[ci_id].contains(x) {
                        reload_sites += 1;
                    }
                }
                // Skip caching a mutable global when reloads/spills outweigh its uses
                // (e.g., a rarely-read scope marker reloaded after hundreds of calls).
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
                // Skip storing `ctx.g{x} = gv{x}` on return when this function
                // preserves `x` and never lets any call observe or modify `ctx.g{x}`.
                if !(self.module.fn_preserves[self.index].contains(x)
                    && !callee_touches.contains(x))
                {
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

        // Precompute cached set-globals written anywhere inside each `loop` body
        // so loop headers conservatively mark them dirty for backedges.
        let mut loop_written_globals: Vec<Vec<u32>> = vec![Vec::new(); code.len()];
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
                                if !loop_written_globals[lpc].contains(&x) {
                                    loop_written_globals[lpc].push(x);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut e = Emitter {
            s: String::new(),
            next: 0,
            ret_abi: fn_abi,
            stack: vec![],
            deps: vec![],
            frames: vec![],
            dead: 0,
            pending: vec![],
            globals_set: set,
            globals_return_store: return_store,
            globals_reloaded,
            globals_cached: cached,
            dirty_globals: BitSet::new(n_globals),
            n_globals,
            reg_globals: fn_reg_globals.clone(),
            uses_ml,
            in_flat_region: false,
            budget,
            over: false,
        };
        let mut all = vec![
            "ctx: &mut Ctx".to_string(),
            format!("mb: {}", self.module.mb_type()),
        ];
        let mut call_args = vec!["ctx".to_string(), "mb".to_string()];
        for &g in &fn_reg_globals {
            all.push(format!(
                "mut gv{g}: {}",
                rust_type(self.module.globals[g as usize].0)?
            ));
            call_args.push(format!("gv{g}"));
        }
        for (i, t) in ty.params.iter().enumerate() {
            all.push(format!("mut l{i}: {}", rust_type(*t)?));
            call_args.push(format!("l{i}"));
        }
        let is_root = self.module.start == Some(self.index as u32)
            || self.module.entry == Some(self.index as u32)
            || self.module.reserve == Some(self.index as u32)
            || (self.module.target == Target::BlotCdylib
                && self.module.exported_funcs.contains(&self.index));
        let need_stack_check = !self.module.fn_no_stack_check[self.index];
        // Conservative frame-size bound (per-type locals + expression spills + call overhead).
        let local_est: usize = self.locals.iter().fold(0usize, |acc, t| {
            let slot = match t {
                ValType::V128 => 48,
                _ => 24,
            };
            acc.saturating_add(slot)
        });
        let frame_est = local_est
            .saturating_add(code.len().min(262_144).saturating_mul(6))
            .saturating_add(8192);
        // For larger functions (including large leaf functions), check stack headroom
        // inside a tiny wrapper BEFORE calling a `#[inline(never)]` body so LLVM
        // cannot allocate a giant stack frame prologue past the guard page before the
        // check executes.
        let need_large_stub = self.locals.len() > 64 || code.len() > 256;
        let ret_ty = fn_return_type(&ty.results)?;
        if need_large_stub {
            let stack_trap = ret_err_expr(fn_abi, "Trap::CallStackExhausted")?;
            writeln!(
                out,
                "pub fn f{}<M>({}) -> {ret_ty}\nwhere\n    Ctx: Fns<M>,\n{{\n    let frame = std::mem::MaybeUninit::<u8>::uninit();\n    let sp = frame.as_ptr() as usize;\n    if sp <= ctx.stack_floor || sp - ctx.stack_floor < {frame_est}usize {{ return {stack_trap}; }}\n    f{}_body::<M>({})\n}}\n\n#[inline(never)]\nfn f{}_body<M>({}) -> {ret_ty}\nwhere\n    Ctx: Fns<M>,\n{{",
                self.index,
                all.join(", "),
                self.index,
                call_args.join(", "),
                self.index,
                all.join(", "),
            )
            .unwrap();
        } else {
            let inline_always = self.module.fn_inline_always(self.index);
            let should_inline = !self.module.fn_in_cycle[self.index]
                && (code.len() <= INLINE_INSTRUCTIONS
                    || (!self.module.fn_has_calls[self.index]
                        && code.len() <= INLINE_LEAF_INSTRUCTIONS
                        && self.module.fn_callers[self.index] <= INLINE_LEAF_MAX_CALLERS)
                    || (!is_root
                        && self.module.fn_callers[self.index] == 1
                        && code.len() <= INLINE_SINGLE_CALLER_INSTRUCTIONS));
            if inline_always {
                writeln!(out, "#[inline(always)]").unwrap();
            } else if should_inline {
                writeln!(out, "#[inline]").unwrap();
            }
            writeln!(
                out,
                "pub fn f{}<M>({}) -> {ret_ty}\nwhere\n    Ctx: Fns<M>,\n{{",
                self.index,
                all.join(", "),
            )
            .unwrap();
            if need_stack_check {
                let stack_trap = ret_err_expr(fn_abi, "Trap::CallStackExhausted")?;
                writeln!(
                    out,
                    "    let frame = std::mem::MaybeUninit::<u8>::uninit();\n    let sp = frame.as_ptr() as usize;\n    if sp <= ctx.stack_floor || sp - ctx.stack_floor < {frame_est}usize {{ return {stack_trap}; }}"
                )
                .unwrap();
            }
        }
        if uses_ml {
            let oob = ret_err_expr(fn_abi, "Trap::OutOfBounds")?;
            if self.module.memory64 {
                writeln!(out, "    let mut ml: usize = ctx.outer.fast();").unwrap();
                if !self.module.flat64 {
                    writeln!(out, "    let mut mf: bool = ctx.outer.is_flat();").unwrap();
                    writeln!(out, "    if ml > mb.len() {{ return {oob}; }}").unwrap();
                } else if self.module.cap64.is_some() {
                    if self.module.min_bytes > 0 {
                        writeln!(
                            out,
                            "    if ml < MIN_BYTES || ml > CAP64 {{ return {oob}; }}"
                        )
                        .unwrap();
                    } else {
                        writeln!(out, "    if ml > CAP64 {{ return {oob}; }}").unwrap();
                    }
                } else if self.module.min_bytes > 0 {
                    writeln!(
                        out,
                        "    if ml < MIN_BYTES || ml > mb.len() {{ return {oob}; }}"
                    )
                    .unwrap();
                } else {
                    writeln!(out, "    if ml > mb.len() {{ return {oob}; }}").unwrap();
                }
            } else {
                writeln!(out, "    let mut ml: usize = ctx.mem.len;").unwrap();
                let max_expr = if self.module.target == Target::BlotCdylib {
                    "mb.len()"
                } else {
                    "CAP32"
                };
                if self.module.min_bytes > 0 {
                    writeln!(
                        out,
                        "    if ml < MIN_BYTES || ml > {max_expr} {{ return {oob}; }}"
                    )
                    .unwrap();
                } else {
                    writeln!(out, "    if ml > {max_expr} {{ return {oob}; }}").unwrap();
                }
            }
        }
        for (i, t) in self.locals.iter().enumerate().skip(self.n_params) {
            writeln!(out, "    let mut l{i}: {} = {};", rust_type(*t)?, zero(*t)?).unwrap();
        }
        for &x in &init_cached {
            let t = self.module.globals[x as usize].0;
            writeln!(out, "    let mut gv{x}: {} = ctx.g{x};", rust_type(t)?).unwrap();
        }

        // In chunked 64-bit mode, precompute non-growing void blocks/loops to
        // specialize under `if mf { <flat m64> } else { <chunked m64> }`.
        let chunked64 = self.module.memory64 && !self.module.flat64 && uses_ml;
        let mut region_end = vec![0usize; code.len()];
        let mut region_may_grow = vec![false; code.len()];
        let mut region_mem_ops = vec![0usize; code.len()];
        if chunked64 {
            let mut open: Vec<usize> = Vec::new();
            for (pc, i) in code.iter().enumerate() {
                match i.opcode {
                    0x02..=0x04 => open.push(pc),
                    0x0b => {
                        if let Some(start_pc) = open.pop() {
                            region_end[start_pc] = pc;
                        }
                    }
                    0x40 => {
                        for &s in &open {
                            region_may_grow[s] = true;
                        }
                    }
                    0x10 => {
                        if let Immediate::Index(c) = i.immediate {
                            let c = c as usize;
                            if !self
                                .module
                                .noreturn_imports
                                .get(c)
                                .copied()
                                .unwrap_or(false)
                                && self.module.fn_may_grow.get(c).copied().unwrap_or(false)
                            {
                                for &s in &open {
                                    region_may_grow[s] = true;
                                }
                            }
                        }
                    }
                    0x11 => {
                        if let Immediate::Pair(ti, tbl) = i.immediate
                            && self
                                .module
                                .ci_index
                                .get(&(tbl, ti))
                                .is_none_or(|&id| self.module.ci_may_grow[id])
                        {
                            for &s in &open {
                                region_may_grow[s] = true;
                            }
                        }
                    }
                    0x28..=0x3e | 0xfc0a | 0xfc0b | 0xfd00..=0xfd0b | 0xfd54..=0xfd5d => {
                        for &s in &open {
                            region_mem_ops[s] += 1;
                        }
                    }
                    _ => {}
                }
            }
        }

        e.frames.push(Frame {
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
        });
        let mut pc = 0usize;
        while pc < code.len() {
            let i = &code[pc];
            let can_specialize = chunked64
                && !e.in_flat_region
                && !e.frames.last().is_some_and(|f| f.unreachable)
                && matches!(i.opcode, 0x02 | 0x03)
                && matches!(i.immediate, Immediate::Block(-64))
                && region_end[pc] > pc
                && region_end[pc] - pc < FLAT_REGION_MAX_INSTRUCTIONS
                && !region_may_grow[pc]
                && region_mem_ops[pc]
                    >= if i.opcode == 0x03 {
                        FLAT_LOOP_MIN_MEM_OPS
                    } else {
                        FLAT_BLOCK_MIN_MEM_OPS
                    };
            if can_specialize {
                let end_pc = region_end[pc];
                e.materialize(|_| true, None)?;
                let saved_stack = e.stack.clone();
                let saved_deps = e.deps.clone();
                let saved_pending = e.pending.clone();
                let saved_unreach = e.frames.last().unwrap().unreachable;
                let saved_dirty = e.dirty_globals.clone();
                e.line("if mf {");
                e.in_flat_region = true;
                for (sub_pc, sub_i) in code.iter().enumerate().take(end_pc + 1).skip(pc) {
                    self.instruction(&mut e, sub_pc, sub_i, &loop_written_globals)
                        .map_err(|err| {
                            format!("instruction {sub_pc} ({:#x}): {err}", sub_i.opcode)
                        })?;
                    if e.over {
                        return Err(format!(
                            "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                        ));
                    }
                    if e.frames.len() > MAX_NESTING {
                        return Err(format!(
                            "instruction {sub_pc}: blocks nested deeper than {MAX_NESTING}"
                        ));
                    }
                }
                let then_unreach = e.frames.last().unwrap().unreachable;
                let then_dirty = e.dirty_globals.clone();
                e.in_flat_region = false;
                e.stack = saved_stack;
                e.deps = saved_deps;
                e.pending = saved_pending;
                e.dirty_globals = saved_dirty;
                e.frames.last_mut().unwrap().unreachable = saved_unreach;
                e.line("} else {");
                for (sub_pc, sub_i) in code.iter().enumerate().take(end_pc + 1).skip(pc) {
                    self.instruction(&mut e, sub_pc, sub_i, &loop_written_globals)
                        .map_err(|err| {
                            format!("instruction {sub_pc} ({:#x}): {err}", sub_i.opcode)
                        })?;
                    if e.over {
                        return Err(format!(
                            "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                        ));
                    }
                    if e.frames.len() > MAX_NESTING {
                        return Err(format!(
                            "instruction {sub_pc}: blocks nested deeper than {MAX_NESTING}"
                        ));
                    }
                }
                let else_unreach = e.frames.last().unwrap().unreachable;
                e.line("}");
                e.dirty_globals.union_with(&then_dirty);
                e.frames.last_mut().unwrap().unreachable = then_unreach && else_unreach;
                pc = end_pc + 1;
                continue;
            }
            self.instruction(&mut e, pc, i, &loop_written_globals)
                .map_err(|err| format!("instruction {pc} ({:#x}): {err}", i.opcode))?;
            if e.over {
                return Err(format!(
                    "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                ));
            }
            if e.frames.len() > MAX_NESTING {
                return Err(format!(
                    "instruction {pc}: blocks nested deeper than {MAX_NESTING}"
                ));
            }
            if e.frames.is_empty() {
                break;
            }
            pc += 1;
        }
        for line in e.s.lines() {
            writeln!(out, "{}", bare_operands(line)).unwrap();
        }
        out.push_str("}\n\n");
        Ok(())
    }
}

//! Shared module model and whole-module analysis used by both source backends.

use super::abi::{ConstVal, constant, rust_type};
use super::analysis::{
    BitSet, compute_loop_mod_locals, compute_normal_exit_callees,
    function_preserves_global_with_loops, function_writes_only_same_global, tarjan_scc, visit_live,
};
use super::{Res, Target, eval_constant};
use std::collections::{BTreeMap, BTreeSet};
use wtime_types::{FuncType, HeapType, ValType};
use wtime_validate::{DecodedModule, ExternalKind, Immediate, ImportKind, SegmentMode};

/// Functions without calls (or small acyclic subtrees) with at most this many
/// locals, instructions and call depth skip the stack check.
const LEAF_LOCALS: usize = 256;
const LEAF_INSTRUCTIONS: usize = 2_000;
const LEAF_CHAIN_DEPTH: usize = 8;

/// At most this many module-wide preserved globals are passed in registers.
const MAX_REG_GLOBALS: usize = 4;

/// Non-recursive inlining thresholds.
const INLINE_ALWAYS_LEAF_INSTRUCTIONS: usize = 90;
const INLINE_ALWAYS_SMALL_LEAF_INSTRUCTIONS: usize = 160;
const INLINE_ALWAYS_SMALL_LEAF_MAX_CALLERS: usize = 8;

pub(crate) struct Module {
    pub(crate) target: Target,
    /// Every type declared in the module's type section.
    pub(crate) module_types: Vec<FuncType>,
    /// Every function's type, imports first.
    pub(crate) types: Vec<FuncType>,
    pub(crate) imports: Vec<(String, String)>,
    pub(crate) memory64: bool,
    pub(crate) has_memory: bool,
    /// Minimum initial size in bytes of memory 0 (guaranteed lower bound on `ml`).
    pub(crate) min_bytes: usize,
    /// Fixed capacity in bytes for 32-bit memory (`max_pages * 65536`, 0 if no memory).
    pub(crate) cap32: usize,
    /// Fixed capacity in bytes for flat 64-bit memory (`max_pages * 65536`).
    pub(crate) cap64: Option<usize>,
    /// (type, initial expression) of each global.
    pub(crate) globals: Vec<(ValType, String)>,
    /// Whether each global is declared mutable and can actually change value.
    pub(crate) globals_mutable: Vec<bool>,
    /// Effectively constant globals evaluated to compile-time constants.
    pub(crate) global_consts: Vec<Option<ConstVal>>,
    /// Module-wide preserved globals passed by value in registers.
    pub(crate) reg_globals: Vec<u32>,
    /// Static immutable funcref tables (table index -> length).
    pub(crate) static_func_tables: BTreeMap<u32, usize>,
    /// Fixed-size mutable externref tables stored in `Ctx` (table index -> length).
    pub(crate) mut_extern_tables: BTreeMap<u32, usize>,
    /// Distinct `(table_idx, type_idx)` pairs used by live `call_indirect`.
    pub(crate) ci_sigs: Vec<(u32, u32)>,
    pub(crate) ci_index: BTreeMap<(u32, u32), usize>,
    /// For each `ci_id`: `(slot_idx, func_idx)` matching that signature.
    pub(crate) ci_targets: Vec<Vec<(u32, usize)>>,
    pub(crate) ci_reads: Vec<BitSet>,
    pub(crate) ci_writes: Vec<BitSet>,
    pub(crate) ci_net_writes: Vec<BitSet>,
    pub(crate) ci_may_grow: Vec<bool>,
    pub(crate) ci_reg_globals: Vec<Vec<u32>>,
    /// Whether each import never returns (`goose.abort`, `goose.exit`, `proc_exit`).
    pub(crate) noreturn_imports: Vec<bool>,
    /// Whether each import can re-enter guest functions (`goose.reserve` or Blot arena hooks).
    pub(crate) reserve_imports: Vec<bool>,
    /// Transitive non-const global reads per function.
    pub(crate) fn_reads: Vec<BitSet>,
    /// Transitive non-const global writes per function (including temporary writes
    /// later restored before return, so callers know whether `ctx.g{x}` is touched).
    pub(crate) fn_writes: Vec<BitSet>,
    /// Transitive net writes per function (excluding globals the function is
    /// proven to preserve on every normal exit, so callers skip reloading them).
    pub(crate) fn_net_writes: Vec<BitSet>,
    /// Per-function bitset of globals proven preserved on every normal exit.
    pub(crate) fn_preserves: Vec<BitSet>,
    /// Whether each function (transitively) may execute `memory.grow`.
    pub(crate) fn_may_grow: Vec<bool>,
    /// Whether each function skips the native stack check (small acyclic subtree).
    pub(crate) fn_no_stack_check: Vec<bool>,
    /// Whether each function is part of a recursive SCC.
    pub(crate) fn_in_cycle: Vec<bool>,
    /// Whether each function makes any direct or indirect non-noreturn calls.
    pub(crate) fn_has_calls: Vec<bool>,
    /// Whether each function contains any live `loop` instruction.
    pub(crate) fn_has_loops: Vec<bool>,
    /// Call sites targeting each function (direct + indirect weighted).
    pub(crate) fn_callers: Vec<usize>,
    /// Direct `call` sites targeting each function (excluding `call_indirect` tables).
    pub(crate) fn_direct_callers: Vec<usize>,
    /// Instruction count of each defined function (0 for imports).
    pub(crate) fn_insns: Vec<usize>,
    pub(crate) start: Option<u32>,
    pub(crate) entry: Option<u32>,
    pub(crate) reserve: Option<u32>,
    pub(crate) exported_funcs: BTreeSet<usize>,
    pub(crate) exported_globals: Vec<(String, usize, ValType, bool)>,
    pub(crate) memory_exported: bool,
    /// The 64-bit memory is flat (see `generate`).
    pub(crate) flat64: bool,
    /// The bytes of a 32-bit memory whose minimum and maximum are equal.
    pub(crate) fixed32: Option<u64>,
    /// The bytes of a flat 64-bit memory whose minimum and maximum are equal.
    pub(crate) fixed64: Option<u64>,
    /// Binding limits in bytes for read-only extra memories (`squid:host_ro*`).
    pub(crate) host_ro_mems: BTreeMap<u32, u64>,
    pub(crate) host_rw_mems: BTreeMap<u32, u64>,
    /// Per-defined-function cold hint mask from the optional `"squid:cold"` v1 custom section.
    pub(crate) squid_cold_funcs: Vec<bool>,
    /// Static `table 0` length and `(slot, func_idx, is64)` entries eligible for
    /// `blot_aot_call_pure_worker` (`(i32×4)->i32` or `(i64×4)->i64`, defined functions only).
    pub(crate) pure_worker_table_len: u32,
    pub(crate) pure_workers: Vec<(u32, usize, bool)>,
}

impl Module {
    #[inline]
    pub(crate) fn is_squid_cold(&self, f: usize) -> bool {
        f >= self.imports.len()
            && self
                .squid_cold_funcs
                .get(f - self.imports.len())
                .copied()
                .unwrap_or(false)
    }

    pub(crate) fn new(m: &DecodedModule, flat64_req: bool, target: Target) -> Res<Module> {
        let module_types = m.types.clone();
        let mut types = Vec::new();
        let mut imports = Vec::new();
        for import in &m.imports {
            match &import.kind {
                ImportKind::Func(t) | ImportKind::ExactFunc(t) => {
                    types.push(m.types[t.0 as usize].clone());
                    imports.push((import.module.clone(), import.name.clone()));
                }
                _ => {
                    return Err(format!(
                        "import {:?}.{:?} is not a function",
                        import.module, import.name
                    ));
                }
            }
        }
        for t in &m.functions {
            types.push(m.types[t.0 as usize].clone());
        }
        for t in &types {
            for v in t.params.iter().chain(&t.results) {
                rust_type(*v)?;
            }
        }
        use crate::x64::module::{is_host_ro_export_name, is_host_rw_export_name};
        let mut host_ro_mems = BTreeMap::new();
        let mut host_rw_mems = BTreeMap::new();
        if m.exports.iter().any(|e| {
            e.kind == ExternalKind::Memory
                && e.index == 0
                && (is_host_ro_export_name(&e.name) || is_host_rw_export_name(&e.name))
        }) {
            return Err("host view must target extra memory >= 1".into());
        }
        if m.memories.len() > 1 {
            if target != Target::BlotCdylib {
                return Err("more than one memory is not supported".into());
            }
            for (mi, mt) in m.memories.iter().enumerate().skip(1) {
                let has_role = |role: fn(&str) -> bool| {
                    m.exports.iter().any(|e| {
                        e.kind == ExternalKind::Memory && e.index as usize == mi && role(&e.name)
                    })
                };
                let roles = match (
                    has_role(is_host_ro_export_name),
                    has_role(is_host_rw_export_name),
                ) {
                    (true, false) => &mut host_ro_mems,
                    (false, true) => &mut host_rw_mems,
                    (true, true) => {
                        return Err(format!("conflicting host memory roles on memory {mi}"));
                    }
                    _ => return Err("more than one memory is not supported".into()),
                };
                if mt.index_type != wtime_types::IndexType::I32
                    || mt.page_size_log2 != 16
                    || mt.shared
                    || mt.limits.min != 0
                {
                    return Err(format!(
                        "host memory {mi} requires non-shared memory32 with 64 KiB pages and min 0"
                    ));
                }
                let max = mt
                    .limits
                    .max
                    .ok_or_else(|| format!("host memory {mi} requires an explicit max"))?;
                roles.insert(mi as u32, max * 65_536);
            }
            for seg in &m.data {
                if let SegmentMode::Active { index, .. } = &seg.mode
                    && (host_ro_mems.contains_key(index) || host_rw_mems.contains_key(index))
                {
                    return Err(format!(
                        "active data segment cannot initialize host memory {index}"
                    ));
                }
            }
            for body in &m.code {
                for insn in &body.instructions {
                    let written_mem: Option<u32> = match insn.opcode {
                        0x36..=0x3e | 0xfd0b | 0xfe00..=0xfe02 | 0xfe10..=0xfe4e => {
                            match insn.immediate {
                                Immediate::MemArg { memory, .. } => Some(memory),
                                _ => None,
                            }
                        }
                        0xfd58..=0xfd5b => match &insn.immediate {
                            Immediate::MemLane { memory, .. } => Some(*memory),
                            Immediate::Bytes(bs) if bs.len() == 17 => {
                                Some(u32::from_le_bytes(bs[12..16].try_into().unwrap()))
                            }
                            _ => None,
                        },
                        0x40 | 0xfc0b => match insn.immediate {
                            Immediate::Index(mem) => Some(mem),
                            _ => None,
                        },
                        0xfc08 => match insn.immediate {
                            Immediate::Pair(_, dst_mem) => Some(dst_mem),
                            _ => None,
                        },
                        0xfc0a => match insn.immediate {
                            Immediate::Pair(dst_mem, _) => Some(dst_mem),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(mem) = written_mem
                        && host_rw_mems.contains_key(&mem)
                        && matches!(insn.opcode, 0x40 | 0xfc08)
                    {
                        return Err(format!("cannot grow or initialize host memory {mem}"));
                    }
                    if let Some(mem) = written_mem
                        && host_ro_mems.contains_key(&mem)
                    {
                        return Err(format!("read-only host memory {mem} cannot be mutated"));
                    }
                }
            }
        }
        let memory64 = m
            .memories
            .first()
            .is_some_and(|mt| mt.index_type == wtime_types::IndexType::I64);
        if m.memories
            .first()
            .is_some_and(|mt| mt.page_size_log2 != 16 || mt.shared)
        {
            return Err("custom page sizes and shared memories are not supported".into());
        }
        let flat64 = flat64_req && memory64;
        let min_bytes = m
            .memories
            .first()
            .and_then(|mt| mt.limits.min.checked_mul(65536))
            .and_then(|b| usize::try_from(b).ok())
            .unwrap_or(0);
        let cap32 = match m.memories.first() {
            Some(mt) if !memory64 => (mt.limits.max.unwrap_or(1 << 16).min(1 << 16) << 16) as usize,
            _ => 0,
        };
        let cap64 = if flat64 {
            m.memories.first().and_then(|mt| {
                let max_pages = mt.limits.max.unwrap_or(1 << 20).min(1 << 20);
                max_pages
                    .checked_mul(65536)
                    .and_then(|b| usize::try_from(b).ok())
            })
        } else {
            None
        };
        let fixed32 = m
            .memories
            .first()
            .filter(|mt| !memory64 && mt.limits.max == Some(mt.limits.min))
            .map(|mt| mt.limits.min << 16);
        let fixed64 = m
            .memories
            .first()
            .filter(|mt| flat64 && mt.limits.max == Some(mt.limits.min))
            .and_then(|mt| mt.limits.min.checked_mul(65536));

        let n_funcs = types.len();
        let n_imports = imports.len();
        let n_globals = m.globals.len();
        let mut noreturn_imports = vec![false; n_funcs];
        let mut reserve_imports = vec![false; n_funcs];
        for (k, (module, name)) in imports.iter().enumerate() {
            if matches!(
                (module.as_str(), name.as_str()),
                ("goose", "abort") | ("goose", "exit") | ("wasi_snapshot_preview1", "proc_exit")
            ) {
                noreturn_imports[k] = true;
            }
            if matches!(
                (module.as_str(), name.as_str()),
                ("env", "gs_os_read_file") | ("env", "gs_os_arg") | ("env", "gs_os_getenv")
            ) || module == "blot:host/1"
            {
                reserve_imports[k] = true;
            }
        }

        // Exported functions and globals (for root preservation and Blot cdylib).
        let mut exported_funcs = BTreeSet::new();
        let mut exported_globals = Vec::new();
        let mut exported_mut_globals = BTreeSet::new();
        for exp in &m.exports {
            match exp.kind {
                ExternalKind::Func => {
                    exported_funcs.insert(exp.index as usize);
                }
                ExternalKind::Global => {
                    let gi = exp.index as usize;
                    if let Some(g) = m.globals.get(gi) {
                        exported_globals.push((exp.name.clone(), gi, g.ty.value, g.ty.mutable));
                        if g.ty.mutable {
                            exported_mut_globals.insert(gi);
                        }
                    }
                }
                _ => {}
            }
        }

        // Scan live instructions for global writes, table ops, and call_indirect sites.
        let mut global_written = vec![false; n_globals];
        let mut direct_global_reads: Vec<BitSet> =
            (0..m.code.len()).map(|_| BitSet::new(n_globals)).collect();
        let mut direct_global_writes: Vec<BitSet> =
            (0..m.code.len()).map(|_| BitSet::new(n_globals)).collect();
        let mut mutated_tables = BTreeSet::new();
        let mut read_tables = BTreeSet::new();
        let mut ci_set = BTreeSet::new();
        for (fi, body) in m.code.iter().enumerate() {
            visit_live(&body.instructions, &noreturn_imports, |i| {
                match (i.opcode, &i.immediate) {
                    (0x23, Immediate::Index(x)) => {
                        if (*x as usize) < n_globals {
                            direct_global_reads[fi].insert(*x);
                        }
                    }
                    (0x24, Immediate::Index(x)) => {
                        if let Some(w) = global_written.get_mut(*x as usize) {
                            *w = true;
                            direct_global_writes[fi].insert(*x);
                        }
                    }
                    (0x11, Immediate::Pair(ti, tbl)) => {
                        ci_set.insert((*tbl, *ti));
                    }
                    (0x25, Immediate::Index(tbl)) => {
                        read_tables.insert(*tbl);
                    }
                    (0x26, Immediate::Index(tbl)) => {
                        mutated_tables.insert(*tbl);
                    }
                    (0xfc0c, Immediate::Pair(_, tbl))
                    | (0xfc0e, Immediate::Pair(tbl, _))
                    | (0xfc0f | 0xfc11, Immediate::Index(tbl)) => {
                        mutated_tables.insert(*tbl);
                    }
                    _ => {}
                }
            });
        }

        // Evaluate effectively constant globals: unwritten globals AND globals
        // whose every reachable `global.set` writes back their own value.
        // In Blot cdylib mode, exported mutable globals stay mutable in `Ctx`
        // so `Guest::restore` can update them.
        let mut global_consts: Vec<Option<ConstVal>> = vec![None; n_globals];
        for (k, g) in m.globals.iter().enumerate() {
            if target == Target::BlotCdylib && exported_mut_globals.contains(&k) {
                continue;
            }
            let Some(init_val) = eval_constant(&g.init, &global_consts) else {
                continue;
            };
            if !global_written[k] {
                global_consts[k] = Some(init_val);
            } else {
                let only_same = m.code.iter().enumerate().all(|(fi, body)| {
                    if !direct_global_writes[fi].contains(k as u32) {
                        return true;
                    }
                    if !direct_global_reads[fi].contains(k as u32) {
                        return false;
                    }
                    let n_locals = types[n_imports + fi].params.len() + body.locals.len();
                    function_writes_only_same_global(
                        &body.instructions,
                        n_locals,
                        &types,
                        &module_types,
                        &noreturn_imports,
                        k as u32,
                    )
                });
                if only_same {
                    global_consts[k] = Some(init_val);
                }
            }
        }
        let mut globals = Vec::new();
        let mut globals_mutable = Vec::new();
        for (k, g) in m.globals.iter().enumerate() {
            let init =
                constant(&g.init, k, "", &global_consts).map_err(|e| format!("global {k}: {e}"))?;
            globals.push((g.ty.value, init));
            globals_mutable.push(g.ty.mutable && global_consts[k].is_none());
            rust_type(g.ty.value)?;
        }

        // Classify tables and resolve immutable funcref tables from active element segments.
        let mut static_func_tables = BTreeMap::new();
        let mut static_func_slots: BTreeMap<u32, Vec<Option<u32>>> = BTreeMap::new();
        let mut mut_extern_tables = BTreeMap::new();
        for (ti, tbl) in m.tables.iter().enumerate() {
            let ti_u32 = ti as u32;
            let used_by_ci = ci_set.iter().any(|&(t, _)| t == ti_u32);
            let used_by_rw = read_tables.contains(&ti_u32) || mutated_tables.contains(&ti_u32);
            let keep_for_pure_workers = target == Target::BlotCdylib
                && ti_u32 == 0
                && !used_by_rw
                && tbl.index_type == wtime_types::IndexType::I32
                && tbl.element.heap == HeapType::Func;
            if !used_by_ci && !used_by_rw && !keep_for_pure_workers {
                continue;
            }
            if tbl.index_type != wtime_types::IndexType::I32 {
                return Err(format!("table {ti}: 64-bit tables are not supported"));
            }
            match tbl.element.heap {
                HeapType::Func
                    if !mutated_tables.contains(&ti_u32) && !read_tables.contains(&ti_u32) =>
                {
                    let len = usize::try_from(tbl.limits.min)
                        .map_err(|_| format!("table {ti} too large"))?;
                    static_func_tables.insert(ti_u32, len);
                    static_func_slots.insert(ti_u32, vec![None; len]);
                }
                HeapType::Extern | HeapType::NoExtern if !used_by_ci => {
                    if tbl.limits.max != Some(tbl.limits.min) || tbl.limits.min > 4096 {
                        return Err(format!(
                            "table {ti}: only fixed-size externref tables up to 4096 entries are supported"
                        ));
                    }
                    mut_extern_tables.insert(ti_u32, tbl.limits.min as usize);
                }
                _ => return Err(format!("table {ti}: unsupported table type or mutation")),
            }
        }
        for elem in &m.elements {
            if let SegmentMode::Active { index, offset } = &elem.mode
                && let Some(slots) = static_func_slots.get_mut(index)
            {
                let Some(ConstVal::I32(off)) = eval_constant(offset, &global_consts) else {
                    return Err(format!(
                        "element segment for table {index} has non-constant offset"
                    ));
                };
                let off = off as u32 as usize;
                if off
                    .checked_add(elem.init.len())
                    .is_none_or(|end| end > slots.len())
                {
                    // Runtime check in `initialize` will trap with TableOutOfBounds; skip static fill.
                    continue;
                }
                for (k, item) in elem.init.iter().enumerate() {
                    match item.as_slice() {
                        [i, end] if i.opcode == 0xd2 && end.opcode == 0x0b => {
                            if let Immediate::Index(f) = i.immediate {
                                slots[off + k] = Some(f);
                            }
                        }
                        [i, end] if i.opcode == 0xd0 && end.opcode == 0x0b => {
                            slots[off + k] = None;
                        }
                        _ => {
                            return Err(format!(
                                "element segment for table {index} has unsupported item"
                            ));
                        }
                    }
                }
            }
        }
        let mut pure_worker_table_len = 0u32;
        let mut pure_workers: Vec<(u32, usize, bool)> = Vec::new();
        if let Some(slots) = static_func_slots.get(&0) {
            pure_worker_table_len = u32::try_from(slots.len()).unwrap_or(u32::MAX);
            for (slot, func) in slots.iter().enumerate() {
                if let Some(f) = *func {
                    let fi = f as usize;
                    if fi < n_imports {
                        continue;
                    }
                    let Some(ft) = types.get(fi) else {
                        continue;
                    };
                    if ft.params.as_slice() == [ValType::I32; 4]
                        && ft.results.as_slice() == [ValType::I32]
                    {
                        pure_workers.push((slot as u32, fi, false));
                    } else if ft.params.as_slice() == [ValType::I64; 4]
                        && ft.results.as_slice() == [ValType::I64]
                    {
                        pure_workers.push((slot as u32, fi, true));
                    }
                }
            }
        }
        let mut ci_sigs = Vec::new();
        let mut ci_index = BTreeMap::new();
        let mut ci_targets = Vec::new();
        for (tbl, ti) in ci_set {
            let slots = static_func_slots
                .get(&tbl)
                .ok_or_else(|| format!("call_indirect on unsupported table {tbl}"))?;
            let want = module_types
                .get(ti as usize)
                .ok_or_else(|| format!("call_indirect bad type {ti}"))?;
            let id = ci_sigs.len();
            ci_sigs.push((tbl, ti));
            ci_index.insert((tbl, ti), id);
            let mut targets = Vec::new();
            for (slot, func) in slots.iter().enumerate() {
                if let Some(f) = *func
                    && types.get(f as usize) == Some(want)
                {
                    targets.push((slot as u32, f as usize));
                }
            }
            ci_targets.push(targets);
        }

        let export = |name: &str| {
            m.exports
                .iter()
                .find(|e| e.name == name && e.kind == ExternalKind::Func)
                .map(|e| e.index)
        };
        let start = m.start.map(|f| f.0);
        let entry = export("_start");
        let reserve = export("goose.reserve");

        // Build call graph and per-function direct effects.
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); n_funcs];
        let mut fn_reads: Vec<BitSet> = (0..n_funcs).map(|_| BitSet::new(n_globals)).collect();
        let mut fn_writes: Vec<BitSet> = (0..n_funcs).map(|_| BitSet::new(n_globals)).collect();
        let mut fn_may_grow = vec![false; n_funcs];
        let mut fn_has_calls = vec![false; n_funcs];
        let mut fn_has_loops = vec![false; n_funcs];
        let mut fn_callers = vec![0usize; n_funcs];
        let mut fn_direct_callers = vec![0usize; n_funcs];
        let mut fn_insns = vec![0usize; n_funcs];
        for (k, body) in m.code.iter().enumerate() {
            fn_insns[n_imports + k] = body.instructions.len();
        }
        let fixed_mem = fixed32.is_some() || fixed64.is_some();

        for (k, (module, _)) in imports.iter().enumerate() {
            if reserve_imports[k] {
                if module == "blot:host/1" {
                    for hook in [
                        "blot:allocate",
                        "blot:reset",
                        "blot:finish_invocation",
                        "blot:ownership_enter",
                        "blot:ownership_leave",
                    ] {
                        if let Some(h) = export(hook) {
                            let h = h as usize;
                            if !edges[k].contains(&h) {
                                edges[k].push(h);
                            }
                        }
                    }
                } else if let Some(r) = reserve {
                    edges[k].push(r as usize);
                }
            }
        }
        let mut global_use_fns = vec![0usize; n_globals];
        for (k, body) in m.code.iter().enumerate() {
            let f = n_imports + k;
            let mut seen_g = BitSet::new(n_globals);
            visit_live(&body.instructions, &noreturn_imports, |i| {
                match (i.opcode, &i.immediate) {
                    (0x03, _) => {
                        fn_has_loops[f] = true;
                    }
                    (0x10, Immediate::Index(callee)) => {
                        let c = *callee as usize;
                        if c < n_funcs && !noreturn_imports[c] {
                            fn_has_calls[f] = true;
                            fn_callers[c] += 1;
                            fn_direct_callers[c] += 1;
                            if !edges[f].contains(&c) {
                                edges[f].push(c);
                            }
                        }
                    }
                    (0x11, Immediate::Pair(ti, tbl)) => {
                        fn_has_calls[f] = true;
                        if let Some(&ci_id) = ci_index.get(&(*tbl, *ti)) {
                            for &(_, c) in &ci_targets[ci_id] {
                                if c < n_funcs && !noreturn_imports[c] {
                                    fn_callers[c] += 2;
                                    if !edges[f].contains(&c) {
                                        edges[f].push(c);
                                    }
                                }
                            }
                        }
                    }
                    (0x23, Immediate::Index(x))
                        if (*x as usize) < n_globals && global_consts[*x as usize].is_none() =>
                    {
                        fn_reads[f].insert(*x);
                        seen_g.insert(*x);
                    }
                    (0x24, Immediate::Index(x))
                        if (*x as usize) < n_globals && global_consts[*x as usize].is_none() =>
                    {
                        fn_writes[f].insert(*x);
                        seen_g.insert(*x);
                    }
                    (0x40, _) if !fixed_mem => {
                        fn_may_grow[f] = true;
                    }
                    _ => {}
                }
            });
            for (g, count) in global_use_fns.iter_mut().enumerate() {
                if seen_g.contains(g as u32) {
                    *count += 1;
                }
            }
        }

        // Fixed-point propagation of transitive reads, writes and memory growth.
        let sccs = tarjan_scc(&edges);
        let mut changed = true;
        while changed {
            changed = false;
            for scc in &sccs {
                for &u in scc {
                    for &v in &edges[u] {
                        let v_reads = fn_reads[v].clone();
                        let v_writes = fn_writes[v].clone();
                        if fn_reads[u].union_with(&v_reads) {
                            changed = true;
                        }
                        if fn_writes[u].union_with(&v_writes) {
                            changed = true;
                        }
                        if fn_may_grow[v] && !fn_may_grow[u] {
                            fn_may_grow[u] = true;
                            changed = true;
                        }
                    }
                }
            }
        }

        // Detect recursive SCCs and small acyclic subtrees that skip stack checks.
        let mut fn_in_cycle = vec![false; n_funcs];
        let mut fn_no_stack_check = vec![false; n_funcs];
        let mut chain_locals = vec![0usize; n_funcs];
        let mut chain_insns = vec![0usize; n_funcs];
        let mut chain_depth = vec![0usize; n_funcs];
        for scc in &sccs {
            let cyclic = scc.len() > 1 || (scc.len() == 1 && edges[scc[0]].contains(&scc[0]));
            if cyclic {
                for &u in scc {
                    fn_in_cycle[u] = true;
                }
                continue;
            }
            let u = scc[0];
            if u < n_imports {
                let mut ok = true;
                let mut max_l = 0usize;
                let mut max_i = 0usize;
                let mut max_d = 0usize;
                for &v in &edges[u] {
                    if !fn_no_stack_check[v] {
                        ok = false;
                        break;
                    }
                    max_l = max_l.max(chain_locals[v]);
                    max_i = max_i.max(chain_insns[v]);
                    max_d = max_d.max(chain_depth[v]);
                }
                if ok {
                    fn_no_stack_check[u] = true;
                    chain_locals[u] = max_l;
                    chain_insns[u] = max_i;
                    chain_depth[u] = max_d;
                }
                continue;
            }
            let body = &m.code[u - n_imports];
            let own_locals = types[u].params.len() + body.locals.len();
            let own_insns = body.instructions.len();
            let mut ok = true;
            let mut max_l = 0usize;
            let mut max_i = 0usize;
            let mut max_d = 0usize;
            for &v in &edges[u] {
                if !fn_no_stack_check[v] {
                    ok = false;
                    break;
                }
                max_l = max_l.max(chain_locals[v]);
                max_i = max_i.max(chain_insns[v]);
                max_d = max_d.max(chain_depth[v]);
            }
            let total_l = own_locals.saturating_add(max_l);
            let total_i = own_insns.saturating_add(max_i);
            let total_d = 1usize.saturating_add(max_d);
            let leaf_locals_cap = if target == Target::BlotCdylib {
                64
            } else {
                LEAF_LOCALS
            };
            if ok
                && total_l <= leaf_locals_cap
                && total_i <= LEAF_INSTRUCTIONS
                && total_d <= LEAF_CHAIN_DEPTH
            {
                fn_no_stack_check[u] = true;
                chain_locals[u] = total_l;
                chain_insns[u] = total_i;
                chain_depth[u] = total_d;
            }
        }

        // Greatest fixed-point preservation analysis for every non-const mutable
        // global `g`: finds both module-wide preserved globals (promoted to
        // by-value register arguments, like `g0` and `g3`) AND per-function
        // preserved globals (like `g1` in non-allocating functions, so callers
        // skip reloading `ctx.g1` after calling them).
        let mut fn_preserves: Vec<BitSet> = (0..n_funcs).map(|_| BitSet::new(n_globals)).collect();
        let mut fn_net_writes = fn_writes.clone();
        let mut candidates: Vec<(usize, u32)> = (0..n_globals)
            .filter(|&k| global_consts[k].is_none() && global_use_fns[k] > 0)
            .map(|k| (global_use_fns[k], k as u32))
            .collect();
        candidates.sort_by_key(|&(n, k)| (std::cmp::Reverse(n), k));
        let mut reg_globals = Vec::new();
        let mut loop_mod_cache: Vec<Option<BTreeMap<usize, Vec<u32>>>> = vec![None; m.code.len()];
        let mut normal_exit_cache: Vec<Option<Vec<usize>>> = vec![None; m.code.len()];
        for (_, g) in candidates {
            let mut preserves = vec![true; n_funcs];
            // Only functions whose transitive call subgraph writes `g` can fail
            // to preserve `g`. Iterate in bottom-up SCC order so acyclic call
            // chains converge in a single pass.
            let writers: Vec<usize> = sccs
                .iter()
                .flat_map(|scc| scc.iter().copied())
                .filter(|&f| fn_writes[f].contains(g))
                .collect();
            let mut p_changed = true;
            while p_changed {
                p_changed = false;
                for &f in &writers {
                    if !preserves[f] {
                        continue;
                    }
                    if f < n_imports {
                        if edges[f].iter().any(|&v| !preserves[v]) {
                            preserves[f] = false;
                            p_changed = true;
                        }
                        continue;
                    }
                    let fi = f - n_imports;
                    let writes_here = direct_global_writes[fi].contains(g);
                    let callees_ok = edges[f].iter().all(|&v| preserves[v]);
                    if !writes_here && callees_ok {
                        continue;
                    }
                    // A function that writes `g` without ever reading `g` cannot
                    // save-and-restore `g`'s entry value; conservatively mark
                    // non-preserving in O(1) without running full dataflow.
                    if writes_here && !direct_global_reads[fi].contains(g) {
                        preserves[f] = false;
                        p_changed = true;
                        continue;
                    }
                    let body = &m.code[fi];
                    if !writes_here {
                        let exit_callees = normal_exit_cache[fi].get_or_insert_with(|| {
                            compute_normal_exit_callees(
                                &body.instructions,
                                n_funcs,
                                &ci_index,
                                &ci_targets,
                                &noreturn_imports,
                            )
                        });
                        if exit_callees.iter().any(|&v| !preserves[v]) {
                            preserves[f] = false;
                            p_changed = true;
                        }
                        continue;
                    }
                    let loop_mods = loop_mod_cache[fi]
                        .get_or_insert_with(|| compute_loop_mod_locals(&body.instructions));
                    let n_locals = types[f].params.len() + body.locals.len();
                    if !function_preserves_global_with_loops(
                        &body.instructions,
                        n_locals,
                        &types,
                        &module_types,
                        &ci_index,
                        &ci_targets,
                        &noreturn_imports,
                        &preserves,
                        loop_mods,
                        g,
                    ) {
                        preserves[f] = false;
                        p_changed = true;
                    }
                }
            }
            let all_preserve = preserves.iter().all(|&p| p);
            for f in 0..n_funcs {
                if preserves[f] {
                    fn_preserves[f].insert(g);
                    fn_net_writes[f].remove(g);
                }
            }
            if all_preserve
                && reg_globals.len() < MAX_REG_GLOBALS
                && !(target == Target::BlotCdylib && exported_mut_globals.contains(&(g as usize)))
            {
                reg_globals.push(g);
            }
        }
        reg_globals.sort_unstable();

        // Precompute per-call_indirect-signature aggregate effects.
        let n_ci = ci_sigs.len();
        let mut ci_reads = vec![BitSet::new(n_globals); n_ci];
        let mut ci_writes = vec![BitSet::new(n_globals); n_ci];
        let mut ci_net_writes = vec![BitSet::new(n_globals); n_ci];
        let mut ci_may_grow = vec![false; n_ci];
        let mut ci_reg_globals = vec![Vec::new(); n_ci];
        for ci_id in 0..n_ci {
            for &(_, f) in &ci_targets[ci_id] {
                ci_reads[ci_id].union_with(&fn_reads[f]);
                ci_writes[ci_id].union_with(&fn_writes[f]);
                ci_net_writes[ci_id].union_with(&fn_net_writes[f]);
                ci_may_grow[ci_id] |= fn_may_grow[f];
            }
            ci_reg_globals[ci_id] = reg_globals
                .iter()
                .copied()
                .filter(|&g| ci_reads[ci_id].contains(g) || ci_writes[ci_id].contains(g))
                .collect();
        }

        let squid_cold_funcs = crate::x64::module::parse_squid_cold_funcs(m, n_imports);

        Ok(Module {
            target,
            module_types,
            types,
            imports,
            memory64,
            has_memory: !m.memories.is_empty(),
            min_bytes,
            cap32,
            cap64,
            globals,
            globals_mutable,
            global_consts,
            reg_globals,
            static_func_tables,
            mut_extern_tables,
            ci_sigs,
            ci_index,
            ci_targets,
            ci_reads,
            ci_writes,
            ci_net_writes,
            ci_may_grow,
            ci_reg_globals,
            noreturn_imports,
            reserve_imports,
            fn_reads,
            fn_writes,
            fn_net_writes,
            fn_preserves,
            fn_may_grow,
            fn_no_stack_check,
            fn_in_cycle,
            fn_has_calls,
            fn_has_loops,
            fn_callers,
            fn_direct_callers,
            fn_insns,
            start,
            entry,
            reserve,
            exported_funcs,
            exported_globals,
            // The host uses the memory exported as `memory`, as wtime-goose does.
            memory_exported: m
                .exports
                .iter()
                .any(|e| e.kind == ExternalKind::Memory && e.name == "memory"),
            flat64,
            fixed32,
            fixed64,
            host_ro_mems,
            host_rw_mems,
            squid_cold_funcs,
            pure_worker_table_len,
            pure_workers,
        })
    }

    /// Whether defined function `f` is a tiny non-recursive leaf that should
    /// always inline (including through its `Fns<Marker>` trait bridge).
    /// Excludes functions with net global writes (such as bump allocators).
    pub(crate) fn fn_inline_always(&self, f: usize) -> bool {
        let is_root = self.start == Some(f as u32)
            || self.entry == Some(f as u32)
            || self.reserve == Some(f as u32)
            || (self.target == Target::BlotCdylib && self.exported_funcs.contains(&f));
        f >= self.imports.len()
            && !is_root
            && !self.fn_in_cycle[f]
            && !self.fn_has_calls[f]
            && self.fn_net_writes[f].is_empty()
            && (self.fn_insns[f] <= INLINE_ALWAYS_LEAF_INSTRUCTIONS
                || (!self.fn_has_loops[f]
                    && self.fn_insns[f] <= INLINE_ALWAYS_SMALL_LEAF_INSTRUCTIONS
                    && self.fn_callers[f] <= INLINE_ALWAYS_SMALL_LEAF_MAX_CALLERS))
    }

    /// Preserved register-passed globals needed by defined function `f`.
    pub(crate) fn fn_reg_globals(&self, f: usize) -> Vec<u32> {
        if f < self.imports.len() {
            return Vec::new();
        }
        self.reg_globals
            .iter()
            .copied()
            .filter(|&g| self.fn_reads[f].contains(g) || self.fn_writes[f].contains(g))
            .collect()
    }
}

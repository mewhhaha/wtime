//! C project generation, inline helper placement, and source sharding.

use super::abi::{
    MultiRets, c_ci_params, c_fn_params, c_import_params, c_ret_trap, c_ret_type, c_type,
    ci_uses_table,
};
use super::function::{
    EmittedFn, OutlinedChunk, collect_inline_closure, emit_c_function, fn_is_inline_helper,
};
use super::runtime::{WTIME_AOT_RT_H, emit_rt_exports_c};
use super::{COpt, Res};
use crate::codegen::{MAX_LOCALS, MAX_SOURCE_BYTES, Module, Target, validate_module};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// Giant function thresholds for dedicated sharding, outlining, and adaptive opt-level.
const BIG_FN_INSNS: usize = 2_000;
const HUGE_FN_O1_INSNS: usize = 3_500;

/// Threshold for debug-Wasm literal-table init functions (thousands of locals, 0 loops).
const DEBUG_INIT_MIN_LOCALS: usize = 2_000;

/// Target source bytes per normal / chunk C shard.
const TARGET_SHARD_BYTES: usize = 180_000;
const TARGET_CHUNK_SHARD_BYTES: usize = 220_000;
const MAX_NORMAL_SHARDS: usize = 48;

pub(super) struct GeneratedC {
    pub(super) rt_h: String,
    pub(super) types_h: String,
    pub(super) extra_headers: Vec<(String, String)>,
    /// `(filename, c_source, opt_flag, optional_extra_header_index)`
    pub(super) shards: Vec<(String, String, &'static str, Option<usize>)>,
}

pub(super) fn generate_c_sources(
    wasm: &[u8],
    opt: COpt,
    guard_pages: bool,
    spectre_mitigations: bool,
    timings: bool,
    deadline: Option<Instant>,
) -> Res<GeneratedC> {
    let check_dl = |phase: &str| -> Res<()> {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err(format!("{phase}: exceeded build time limit"));
        }
        Ok(())
    };
    check_dl("cgen validate")?;
    let t0 = Instant::now();
    let validated = validate_module(wasm)?;
    let t_val = t0.elapsed();
    check_dl("cgen module analysis")?;
    let m = validated.decoded();
    let t1 = Instant::now();
    let module = Module::new(m, false, Target::Cdylib)?;
    let t_mod = t1.elapsed();
    check_dl("cgen function emission")?;

    let locals_total: usize = m.code.iter().map(|b| b.locals.len()).sum();
    if locals_total > MAX_LOCALS {
        return Err(format!(
            "the module declares {locals_total} locals, more than {MAX_LOCALS}"
        ));
    }

    let t2 = Instant::now();
    let mut multi = MultiRets::new();
    for ty in &module.types {
        multi.abi_for(&ty.results);
    }
    for &(_, ti) in &module.ci_sigs {
        multi.abi_for(&module.module_types[ti as usize].results);
    }

    // Emit all defined functions in parallel across threads, cooperatively polling `deadline`.
    let base = module.imports.len();
    let n_defs = m.code.len();
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(n_defs.max(1));
    let mut results: Vec<Option<Res<EmittedFn>>> = (0..n_defs).map(|_| None).collect();
    let chunk_size = n_defs.div_ceil(n_threads).max(1);
    let used_bytes = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (chunk_idx, slice) in results.chunks_mut(chunk_size).enumerate() {
            let start = chunk_idx * chunk_size;
            let module_ref = &module;
            let multi_ref = &multi;
            let used_ref = &used_bytes;
            handles.push(scope.spawn(move || {
                for (offset, slot) in slice.iter_mut().enumerate() {
                    if let Some(dl) = deadline
                        && (offset & 63) == 0
                        && Instant::now() >= dl
                    {
                        *slot = Some(Err(
                            "cgen function emission: exceeded build time limit".into()
                        ));
                        break;
                    }
                    let used = used_ref.load(Ordering::Acquire);
                    if used >= MAX_SOURCE_BYTES {
                        *slot = Some(Err(format!(
                            "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                        )));
                        break;
                    }
                    let k = start + offset;
                    let idx = base + k;
                    let body = &m.code[k];
                    let inl = fn_is_inline_helper(module_ref, idx);
                    let res = emit_c_function(
                        module_ref,
                        multi_ref,
                        idx,
                        &body.locals,
                        &body.instructions,
                        inl,
                        MAX_SOURCE_BYTES - used,
                    );
                    if let Ok(ref ef) = res {
                        let fn_bytes = ef.source.len()
                            + ef.chunks.iter().map(|c| c.source.len()).sum::<usize>()
                            + ef.state_header.as_ref().map_or(0, |(_, h)| h.len());
                        let prev = used_ref.fetch_add(fn_bytes, Ordering::AcqRel);
                        if prev.saturating_add(fn_bytes) > MAX_SOURCE_BYTES {
                            *slot = Some(Err(format!(
                                "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
                            )));
                            break;
                        }
                    }
                    *slot = Some(res);
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });

    let mut emitted = Vec::with_capacity(n_defs);
    let mut total_bytes = 0usize;
    for slot in results {
        let ef = match slot {
            Some(r) => r?,
            None => {
                return Err(
                    "cgen function emission: exceeded build time limit or source budget".into(),
                );
            }
        };
        let fn_bytes = ef.source.len()
            + ef.chunks.iter().map(|c| c.source.len()).sum::<usize>()
            + ef.state_header.as_ref().map_or(0, |(_, h)| h.len());
        total_bytes = total_bytes.saturating_add(fn_bytes);
        if total_bytes > MAX_SOURCE_BYTES {
            return Err(format!(
                "the generated source exceeds {MAX_SOURCE_BYTES} bytes"
            ));
        }
        emitted.push(ef);
    }
    check_dl("cgen header/wrapper generation")?;

    // Build `types.h` (Ctx, ActiveCall, multi-value return structs, and
    // `static inline` table-based `call_indirect` dispatchers for per-callsite
    // indirect-branch prediction).
    let mut types_h = String::new();
    types_h.push_str("#ifndef WT_TYPES_H\n#define WT_TYPES_H\n#include \"wtime_aot_rt.h\"\n\n");
    writeln!(types_h, "#define WT_CAP32 {}ULL", module.cap32).unwrap();
    writeln!(types_h, "#define WT_MIN_BYTES {}ULL\n", module.min_bytes).unwrap();
    for (id, tys) in multi.list.iter().enumerate() {
        types_h.push_str("typedef struct { ");
        for (k, &t) in tys.iter().enumerate() {
            write!(types_h, "{} r{k}; ", c_type(t)?).unwrap();
        }
        writeln!(types_h, "uint8_t trap; }} R_m{id};").unwrap();
    }
    types_h.push_str("\ntypedef struct Ctx {\n  uintptr_t stack_floor;\n  Mem32Meta mem;\n");
    for &ro_m in module.host_ro_mems.keys() {
        writeln!(types_h, "  const uint8_t *ro_ptr_{ro_m};").unwrap();
        writeln!(types_h, "  size_t ro_len_{ro_m};").unwrap();
    }
    for &m in module.host_rw_mems.keys() {
        writeln!(
            types_h,
            "  uint8_t *rw_ptr_{m}; size_t rw_len_{m}; uint8_t rw_bound_{m};"
        )
        .unwrap();
    }
    for (k, (t, _)) in module.globals.iter().enumerate() {
        if module.global_consts[k].is_none() {
            writeln!(types_h, "  {} g{k};", c_type(*t)?).unwrap();
        }
    }
    for (&tbl, &len) in &module.mut_extern_tables {
        writeln!(types_h, "  uint64_t t{tbl}[{len}];").unwrap();
    }
    types_h.push_str("  void *host_user_ctx;\n  WtimeHostFn host_fn;\n  uint8_t in_call;\n  wt_fp_mode host_fp_mode;\n} Ctx;\n\n");
    types_h.push_str("typedef struct { Ctx *ctx; uint8_t *mem; } ActiveCall;\n\n");

    for ci_id in 0..module.ci_sigs.len() {
        if !ci_uses_table(&module, ci_id) {
            continue;
        }
        let (tbl, ti) = module.ci_sigs[ci_id];
        let ty = &module.module_types[ti as usize];
        let abi = multi.lookup(&ty.results);
        let ret_ty = c_ret_type(&abi);
        let targets = &module.ci_targets[ci_id];
        let tlen = module.static_func_tables[&tbl];
        let min_slot = targets[0].0 as usize;
        let span = (targets.last().unwrap().0 as usize) - min_slot + 1;
        let oob = c_ret_trap(&abi, "TRAP_TABLE_OOB");
        let bad = c_ret_trap(&abi, "TRAP_INDIRECT_CALL");
        let mut fn_ptys = vec!["Ctx *restrict".to_string(), "uint8_t *restrict".to_string()];
        for &g in &module.ci_reg_globals[ci_id] {
            fn_ptys.push(c_type(module.globals[g as usize].0)?.to_string());
        }
        for t in &ty.params {
            fn_ptys.push(c_type(*t)?.to_string());
        }
        let mut call_args = vec!["ctx".to_string(), "mb".to_string()];
        for &g in &module.ci_reg_globals[ci_id] {
            call_args.push(format!("gv{g}"));
        }
        for i in 0..ty.params.len() {
            call_args.push(format!("p{i}"));
        }
        writeln!(
            types_h,
            "typedef {ret_ty} (*Ci{ci_id}Fn)({});",
            fn_ptys.join(", ")
        )
        .unwrap();
        writeln!(
            types_h,
            "extern const Ci{ci_id}Fn WT_CI{ci_id}_TBL[{span}];"
        )
        .unwrap();
        writeln!(
            types_h,
            "static inline {ret_ty} wt_ci{ci_id}({}) {{\n  uint32_t u = (uint32_t)idx;\n  if (WT_UNLIKELY(u >= {tlen}u)) return {oob};\n  if (WT_UNLIKELY(u < {min_slot}u || u - {min_slot}u >= {span}u)) return {bad};\n  WT_SPEC_BARRIER();\n#ifdef WT_SPECTRE_MITIGATIONS\n  const volatile Ci{ci_id}Fn *table = WT_CI{ci_id}_TBL;\n#else\n  const Ci{ci_id}Fn *table = WT_CI{ci_id}_TBL;\n#endif\n  Ci{ci_id}Fn fn = table[u - {min_slot}u];\n  if (WT_UNLIKELY(!fn)) return {bad};\n  WT_SPEC_BARRIER();\n  return fn({});\n}}\n",
            c_ci_params(&module, ci_id, true)?,
            call_args.join(", ")
        )
        .unwrap();
    }
    types_h.push_str("#endif\n");

    // Separate inline helpers (kept in a map for per-shard topological emission)
    // from dedicated big/outlined functions and normal sharded functions.
    // Partition normal functions into loop-containing (`-O2`) and loop-free (`-O1`
    // in `auto` mode) pools so cold loop-free code compiles ~2.5x faster while
    // every loop stays at full `-O2`.
    let mut inline_helpers: BTreeMap<usize, EmittedFn> = BTreeMap::new();
    let mut big_fns: Vec<EmittedFn> = Vec::new();
    let mut hot_normal_fns: Vec<EmittedFn> = Vec::new();
    let mut cold_normal_fns: Vec<EmittedFn> = Vec::new();
    for ef in emitted {
        if fn_is_inline_helper(&module, ef.index) {
            inline_helpers.insert(ef.index, ef);
        } else if ef.insns >= BIG_FN_INSNS
            || ef.state_header.is_some()
            || (ef.n_locals > DEBUG_INIT_MIN_LOCALS && !ef.has_loops && ef.n_labels <= 16)
        {
            big_fns.push(ef);
        } else if module.is_squid_cold(ef.index) {
            cold_normal_fns.push(ef);
        } else if ef.has_loops || ef.insns >= 600 || module.fn_direct_callers[ef.index] >= 20 {
            hot_normal_fns.push(ef);
        } else {
            cold_normal_fns.push(ef);
        }
    }

    let bucket_pool = |mut pool: Vec<EmittedFn>| -> Vec<Vec<EmittedFn>> {
        if pool.is_empty() {
            return Vec::new();
        }
        let bytes: usize = pool.iter().map(|f| f.source.len()).sum();
        let n = (bytes / TARGET_SHARD_BYTES + 1).clamp(1, MAX_NORMAL_SHARDS);
        let mut buckets: Vec<Vec<EmittedFn>> = (0..n).map(|_| Vec::new()).collect();
        let mut load = vec![0usize; n];
        pool.sort_by_key(|f| (std::cmp::Reverse(f.source.len()), f.index));
        for ef in pool {
            let best = (0..n).min_by_key(|&b| load[b]).unwrap();
            load[best] += ef.source.len();
            buckets[best].push(ef);
        }
        for b in &mut buckets {
            b.sort_by_key(|f| f.index);
        }
        buckets.into_iter().filter(|b| !b.is_empty()).collect()
    };
    let hot_buckets = bucket_pool(hot_normal_fns);
    let cold_buckets = bucket_pool(cold_normal_fns);

    let opt_for_fn =
        |insns: usize, n_locals: usize, has_loops: bool, n_labels: usize| -> &'static str {
            match opt {
                COpt::O2 => "-O2",
                COpt::O1 => "-O1",
                COpt::O0 => "-O0",
                COpt::Auto => {
                    if n_locals > DEBUG_INIT_MIN_LOCALS && !has_loops && n_labels <= 16 {
                        "-O0"
                    } else if insns >= HUGE_FN_O1_INSNS {
                        "-O1"
                    } else {
                        "-O2"
                    }
                }
            }
        };

    let mut extra_headers: Vec<(String, String)> = Vec::new();
    let mut shards: Vec<(String, String, &'static str, Option<usize>)> = Vec::new();
    big_fns.sort_by_key(|f| (std::cmp::Reverse(f.source.len()), f.index));
    let mut outlined_count = 0usize;
    for ef in big_fns {
        if let Some((hdr_name, hdr_src)) = ef.state_header.clone() {
            let hdr_idx = extra_headers.len();
            extra_headers.push((hdr_name.clone(), hdr_src));
            outlined_count += ef.chunks.len();
            let mut chunk_decls = String::new();
            for ch in &ef.chunks {
                writeln!(
                    chunk_decls,
                    "extern uint32_t {}({});",
                    ch.name, ch.params_sig
                )
                .unwrap();
            }
            // Pack consecutive small chunks of the same function into ~160KB shards
            // so we avoid spawning hundreds of tiny clang processes while keeping
            // every individual function small (~1.3-2.4k insns) and parallelized.
            let mut group: Vec<&OutlinedChunk> = Vec::new();
            let mut group_bytes = 0usize;
            let mut group_idx = 0usize;
            let mut flush_group = |group: &mut Vec<&OutlinedChunk>,
                                   group_bytes: &mut usize,
                                   group_idx: &mut usize|
             -> Res<()> {
                if group.is_empty() {
                    return Ok(());
                }
                let max_insns = group.iter().map(|c| c.insns).max().unwrap_or(0);
                let ch_flag = opt_for_fn(max_insns, 0, true, 100);
                let ch_src =
                    assemble_chunk_group_shard(&module, &multi, group, &hdr_name, &inline_helpers)?;
                shards.push((
                    format!("f{}_g{}.c", ef.index, *group_idx),
                    ch_src,
                    ch_flag,
                    Some(hdr_idx),
                ));
                *group_idx += 1;
                group.clear();
                *group_bytes = 0;
                Ok(())
            };
            for ch in &ef.chunks {
                if !group.is_empty() && group_bytes + ch.source.len() > TARGET_CHUNK_SHARD_BYTES {
                    flush_group(&mut group, &mut group_bytes, &mut group_idx)?;
                }
                group_bytes += ch.source.len();
                group.push(ch);
            }
            flush_group(&mut group, &mut group_bytes, &mut group_idx)?;

            let p_flag = opt_for_fn(ef.insns, 0, true, 100);
            let p_src = assemble_shard(
                &module,
                &multi,
                &[ef],
                &inline_helpers,
                Some((&hdr_name, &chunk_decls)),
            )?;
            shards.push((
                format!("big_{}.c", shards.len()),
                p_src,
                p_flag,
                Some(hdr_idx),
            ));
        } else {
            let flag = opt_for_fn(ef.insns, ef.n_locals, ef.has_loops, ef.n_labels);
            let src = assemble_shard(&module, &multi, &[ef], &inline_helpers, None)?;
            shards.push((format!("big_{}.c", shards.len()), src, flag, None));
        }
    }
    let normal_flag = match opt {
        COpt::Auto | COpt::O2 => "-O2",
        COpt::O1 => "-O1",
        COpt::O0 => "-O0",
    };
    for (k, bucket) in hot_buckets.into_iter().enumerate() {
        let src = assemble_shard(&module, &multi, &bucket, &inline_helpers, None)?;
        shards.push((format!("sh{k}.c"), src, normal_flag, None));
    }
    for (k, bucket) in cold_buckets.into_iter().enumerate() {
        let src = assemble_shard(&module, &multi, &bucket, &inline_helpers, None)?;
        shards.push((format!("sc{k}.c"), src, normal_flag, None));
    }

    let exports_src = emit_rt_exports_c(&module, &multi, m, &inline_helpers)?;
    shards.push(("rt_exports.c".into(), exports_src, normal_flag, None));

    if timings {
        eprintln!(
            "wtime-aot[c]: validate={:.0}ms analyze={:.0}ms emit={:.0}ms ({} fns, {} inline, {} outlined chunks, {} shards)",
            t_val.as_secs_f64() * 1000.0,
            t_mod.as_secs_f64() * 1000.0,
            t2.elapsed().as_secs_f64() * 1000.0,
            n_defs,
            inline_helpers.len(),
            outlined_count,
            shards.len()
        );
    }

    let mem0_min_bytes = m
        .memories
        .first()
        .map_or(0u64, |mt| mt.limits.min.saturating_mul(65_536));
    let use_guard_pages =
        guard_pages && !module.memory64 && !spectre_mitigations && !m.memories.is_empty();
    let mut rt_h = String::with_capacity(WTIME_AOT_RT_H.len() + 128);
    if spectre_mitigations {
        rt_h.push_str("#define WT_SPECTRE_MITIGATIONS 1\n");
    }
    if use_guard_pages {
        rt_h.push_str("#define WT_GUARD_PAGES 1\n");
    }
    writeln!(rt_h, "#define WT_MEM0_MIN_BYTES {mem0_min_bytes}ULL").unwrap();
    rt_h.push_str(WTIME_AOT_RT_H);
    Ok(GeneratedC {
        rt_h,
        types_h,
        extra_headers,
        shards,
    })
}

fn assemble_chunk_group_shard(
    module: &Module,
    multi: &MultiRets,
    chunks: &[&OutlinedChunk],
    state_hdr: &str,
    inline_helpers: &BTreeMap<usize, EmittedFn>,
) -> Res<String> {
    let mut root_calls: BTreeSet<usize> = BTreeSet::new();
    let mut needed_cis: BTreeSet<usize> = BTreeSet::new();
    for ch in chunks {
        root_calls.extend(ch.called_funcs.iter().copied());
        needed_cis.extend(ch.called_cis.iter().copied());
    }
    let mut needed_ext_fns: BTreeSet<usize> = BTreeSet::new();
    let inl_order = collect_inline_closure(
        &root_calls,
        inline_helpers,
        &mut needed_ext_fns,
        &mut needed_cis,
    );

    let body_len = chunks.iter().map(|c| c.source.len()).sum::<usize>()
        + inl_order
            .iter()
            .map(|idx| inline_helpers[idx].source.len())
            .sum::<usize>();
    let mut s = String::with_capacity(body_len + 4096);
    writeln!(s, "#include \"types.h\"\n#include \"{state_hdr}\"\n").unwrap();
    for f in needed_ext_fns {
        if f < module.imports.len() {
            let ret = c_ret_type(&multi.lookup(&module.types[f].results));
            writeln!(
                s,
                "extern {ret} wt_import{f}({});",
                c_import_params(module, f, false)?
            )
            .unwrap();
        } else {
            let ret = c_ret_type(&multi.lookup(&module.types[f].results));
            let cold = if module.is_squid_cold(f) {
                "WT_COLD "
            } else {
                ""
            };
            writeln!(
                s,
                "extern {cold}{ret} f{f}({});",
                c_fn_params(module, f, false)?
            )
            .unwrap();
        }
    }
    for ci_id in needed_cis {
        if ci_uses_table(module, ci_id) {
            continue;
        }
        let (_, ti) = module.ci_sigs[ci_id];
        let ret = c_ret_type(&multi.lookup(&module.module_types[ti as usize].results));
        writeln!(
            s,
            "extern {ret} wt_ci{ci_id}({});",
            c_ci_params(module, ci_id, false)?
        )
        .unwrap();
    }
    for ch in chunks {
        writeln!(s, "uint32_t {}({});", ch.name, ch.params_sig).unwrap();
    }
    s.push('\n');
    for idx in inl_order {
        s.push_str(&inline_helpers[&idx].source);
    }
    for ch in chunks {
        s.push_str(&ch.source);
    }
    Ok(s)
}

fn assemble_shard(
    module: &Module,
    multi: &MultiRets,
    fns: &[EmittedFn],
    inline_helpers: &BTreeMap<usize, EmittedFn>,
    extra_hdr: Option<(&str, &str)>,
) -> Res<String> {
    let defined: BTreeSet<usize> = fns.iter().map(|f| f.index).collect();
    let mut root_calls: BTreeSet<usize> = BTreeSet::new();
    let mut needed_cis: BTreeSet<usize> = BTreeSet::new();
    for f in fns {
        root_calls.extend(f.called_funcs.iter().copied());
        needed_cis.extend(f.called_cis.iter().copied());
    }
    let mut needed_ext_fns: BTreeSet<usize> = BTreeSet::new();
    let inl_order = collect_inline_closure(
        &root_calls,
        inline_helpers,
        &mut needed_ext_fns,
        &mut needed_cis,
    );

    let body_len: usize = fns.iter().map(|f| f.source.len()).sum::<usize>()
        + inl_order
            .iter()
            .map(|idx| inline_helpers[idx].source.len())
            .sum::<usize>();
    let mut s = String::with_capacity(body_len + 4096);
    s.push_str("#include \"types.h\"\n");
    if let Some((hdr_name, chunk_decls)) = extra_hdr {
        writeln!(s, "#include \"{hdr_name}\"\n{chunk_decls}").unwrap();
    } else {
        s.push('\n');
    }
    for f in needed_ext_fns {
        if f < module.imports.len() {
            let ret = c_ret_type(&multi.lookup(&module.types[f].results));
            writeln!(
                s,
                "extern {ret} wt_import{f}({});",
                c_import_params(module, f, false)?
            )
            .unwrap();
        } else if !defined.contains(&f) {
            let ret = c_ret_type(&multi.lookup(&module.types[f].results));
            let cold = if module.is_squid_cold(f) {
                "WT_COLD "
            } else {
                ""
            };
            writeln!(
                s,
                "extern {cold}{ret} f{f}({});",
                c_fn_params(module, f, false)?
            )
            .unwrap();
        }
    }
    for ci_id in needed_cis {
        if ci_uses_table(module, ci_id) {
            continue;
        }
        let (_, ti) = module.ci_sigs[ci_id];
        let ret = c_ret_type(&multi.lookup(&module.module_types[ti as usize].results));
        writeln!(
            s,
            "extern {ret} wt_ci{ci_id}({});",
            c_ci_params(module, ci_id, false)?
        )
        .unwrap();
    }
    for f in fns {
        let ret = c_ret_type(&multi.lookup(&module.types[f.index].results));
        let cold = if module.is_squid_cold(f.index) {
            "WT_COLD "
        } else {
            ""
        };
        writeln!(
            s,
            "{cold}{ret} f{}({});",
            f.index,
            c_fn_params(module, f.index, false)?
        )
        .unwrap();
    }
    s.push('\n');
    for idx in inl_order {
        s.push_str(&inline_helpers[&idx].source);
    }
    for f in fns {
        s.push_str(&f.source);
    }
    Ok(s)
}

/// Emits the C99 project into `out` (for inspection or external builds).
#[allow(dead_code)]
pub fn generate_c(wasm: &[u8], out: &Path, opt: COpt) -> Res<()> {
    generate_c_with_deadline(wasm, out, opt, false, false, None)
}

/// Emits the C99 project into `out` while cooperatively polling `deadline`.
pub fn generate_c_with_deadline(
    wasm: &[u8],
    out: &Path,
    opt: COpt,
    guard_pages: bool,
    spectre_mitigations: bool,
    deadline: Option<Instant>,
) -> Res<()> {
    let timings = std::env::var_os("WTIME_AOT_TIMINGS").is_some();
    let generated = generate_c_sources(
        wasm,
        opt,
        guard_pages,
        spectre_mitigations,
        timings,
        deadline,
    )?;
    if let Some(dl) = deadline
        && Instant::now() >= dl
    {
        return Err("cgen write: exceeded build time limit".into());
    }
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    fs::write(out.join("wtime_aot_rt.h"), &generated.rt_h)
        .map_err(|e| format!("wtime_aot_rt.h: {e}"))?;
    fs::write(out.join("types.h"), &generated.types_h).map_err(|e| format!("types.h: {e}"))?;
    for (name, src) in &generated.extra_headers {
        fs::write(out.join(name), src).map_err(|e| format!("{name}: {e}"))?;
    }
    for (name, src, _, _) in &generated.shards {
        fs::write(out.join(name), src).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

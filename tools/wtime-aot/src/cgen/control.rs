//! Instruction dispatch, structured branches, and call emission.

use super::abi::{
    CRetAbi, MultiRets, c_const_val, c_i32_lit, c_i64_lit, c_ret_ok, c_ret_trap, c_ret_type,
    c_ty_tag, c_type, c_unpack_u32,
};
use super::arith::emit_c_numeric;
use super::function::{CEmitter, Dep, Frame, Kind, fn_is_inline_helper};
use super::mem::{emit_c_load, emit_c_store, memory_operands};
use super::{Res, simd};
use crate::codegen::{BitSet, COPY_INLINE, Module};
use std::collections::BTreeMap;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

pub(super) fn block_type(
    module: &Module,
    immediate: &Immediate,
) -> Res<(Vec<ValType>, Vec<ValType>)> {
    Ok(match immediate {
        Immediate::Block(-64) => (vec![], vec![]),
        Immediate::Block(-1) => (vec![], vec![ValType::I32]),
        Immediate::Block(-2) => (vec![], vec![ValType::I64]),
        Immediate::Block(-3) => (vec![], vec![ValType::F32]),
        Immediate::Block(-4) => (vec![], vec![ValType::F64]),
        Immediate::Block(-5) => (vec![], vec![ValType::V128]),
        Immediate::Block(-16) => (vec![], vec![ValType::FUNCREF]),
        Immediate::Block(-17) => (vec![], vec![ValType::EXTERNREF]),
        Immediate::BlockType(t) => (vec![], vec![*t]),
        Immediate::Block(n) if *n >= 0 => {
            let t = module
                .module_types
                .get(*n as usize)
                .ok_or("block type index out of range")?;
            (t.params.clone(), t.results.clone())
        }
        _ => return Err("unsupported block type".into()),
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_c_insn(
    module: &Module,
    multi: &MultiRets,
    locals: &[ValType],
    ml: &str,
    e: &mut CEmitter,
    pc: usize,
    i: &Instruction,
    loop_written_globals: &BTreeMap<usize, Vec<u32>>,
) -> Res<()> {
    let op = i.opcode;
    if e.frames.last().is_some_and(|f| f.unreachable) {
        match op {
            0x02..=0x04 => {
                e.dead += 1;
                return Ok(());
            }
            0x06..=0x0a | 0x18 | 0x19 | 0x1f => {
                return Err(format!("unsupported instruction {op:#x}"));
            }
            0x05 if e.dead > 0 => return Ok(()),
            0x0b if e.dead > 0 => {
                e.dead -= 1;
                return Ok(());
            }
            0x05 | 0x0b => {}
            _ => return Ok(()),
        }
    }
    let index = || match i.immediate {
        Immediate::Index(x) => Ok(x),
        _ => Err("expected an index".to_string()),
    };

    match op {
        0x00 => {
            if e.outline.is_some() {
                e.line("return (0x100u | TRAP_UNREACHABLE);");
            } else {
                let err = c_ret_trap(&e.ret_abi, "TRAP_UNREACHABLE");
                e.line(&format!("return {err};"));
            }
            e.set_unreachable();
        }
        0x01 => {}
        0x02 | 0x03 => {
            if op == 0x03 {
                e.local_bounds.clear();
            }
            e.materialize(|_| true, None)?;
            let (params, results) = block_type(module, &i.immediate)?;
            e.next += 1;
            let label = e.next;
            let height = e.stack.len() - params.len();
            let fdepth = e.frames.len();
            let mut result_vars = Vec::with_capacity(results.len());
            for (k, &t) in results.iter().enumerate() {
                result_vars.push(e.slot_var(t, height + k)?);
            }
            let mut loop_vars = Vec::new();
            if op == 0x03 {
                if let Some(wg) = loop_written_globals.get(&pc) {
                    for &x in wg {
                        e.dirty_globals.insert(x);
                    }
                }
                let values = e.top(params.len())?;
                let n = e.stack.len();
                for (k, (v, &t)) in values.iter().zip(&params).enumerate() {
                    let lv = format!("lp_{fdepth}_{k}_{}", c_ty_tag(t));
                    e.declare(&lv, c_type(t)?);
                    if v != &lv {
                        e.line(&format!("{lv} = {v};"));
                    }
                    e.stack[n - params.len() + k].0 = lv.clone();
                    e.deps[n - params.len() + k] = Dep::default();
                    loop_vars.push(lv);
                }
                e.line(&format!("L{label}_head:;"));
            }
            e.frames.push(Frame {
                kind: if op == 0x03 { Kind::Loop } else { Kind::Block },
                label,
                results,
                height,
                unreachable: false,
                result_vars,
                loop_vars,
                if_params: vec![],
                has_else: false,
                if_entry_dirty: BitSet::default(),
                end_dirty: BitSet::new(e.n_globals),
            });
        }
        0x04 => {
            let (params, results) = block_type(module, &i.immediate)?;
            let (c, _) = e.pop()?;
            e.materialize(|_| true, None)?;
            e.next += 1;
            let label = e.next;
            let height = e.stack.len() - params.len();
            let fdepth = e.frames.len();
            let mut result_vars = Vec::with_capacity(results.len());
            for (k, &t) in results.iter().enumerate() {
                result_vars.push(e.slot_var(t, height + k)?);
            }
            let mut if_params = Vec::with_capacity(params.len());
            let items = e.stack[height..].to_vec();
            for (k, (v, t)) in items.into_iter().enumerate() {
                let pv = format!("fp_{fdepth}_{k}_{}", c_ty_tag(t));
                e.declare(&pv, c_type(t)?);
                if v != pv {
                    e.line(&format!("{pv} = {v};"));
                }
                if_params.push((pv, t));
            }
            e.line(&format!("if (!({c})) goto L{label}_else;"));
            e.frames.push(Frame {
                kind: Kind::If,
                label,
                results,
                height,
                unreachable: false,
                result_vars,
                loop_vars: vec![],
                if_params,
                has_else: false,
                if_entry_dirty: e.dirty_globals.clone(),
                end_dirty: BitSet::new(e.n_globals),
            });
        }
        0x05 => {
            e.local_bounds.clear();
            let frame = e.frames.last().ok_or("else without if")?;
            let (label, reachable) = (frame.label, !frame.unreachable);
            if reachable {
                let vars = frame.result_vars.clone();
                let tys = frame.results.clone();
                let values = e.top(vars.len())?;
                e.assign(&vars, &tys, &values)?;
            }
            let cur_dirty = e.dirty_globals.clone();
            let frame = e.frames.last_mut().ok_or("else without if")?;
            if reachable {
                frame.end_dirty.union_with(&cur_dirty);
            }
            frame.has_else = true;
            frame.unreachable = false;
            let (height, params, restored_dirty) = (
                frame.height,
                frame.if_params.clone(),
                frame.if_entry_dirty.clone(),
            );
            e.dirty_globals = restored_dirty;
            e.stack.truncate(height);
            e.deps.truncate(height);
            for (v, t) in params {
                e.push_plain(t, v);
            }
            e.dead = 0;
            if reachable {
                e.line(&format!("goto L{label}_end;"));
            }
            e.line(&format!("L{label}_else:;"));
        }
        0x0b => {
            e.local_bounds.clear();
            let frame = e.frames.last().ok_or("end without block")?;
            let (kind, label, reachable) = (frame.kind, frame.label, !frame.unreachable);
            if reachable {
                match kind {
                    Kind::Function => {
                        let values = e.top(frame.results.len())?;
                        e.store_globals_return();
                        e.line(&format!("return {};", c_ret_ok(&e.ret_abi, &values)));
                    }
                    Kind::Block | Kind::If | Kind::Loop => {
                        let vars = frame.result_vars.clone();
                        let tys = frame.results.clone();
                        let values = e.top(vars.len())?;
                        e.assign(&vars, &tys, &values)?;
                    }
                }
            }
            let mut frame = e.frames.pop().ok_or("end without block")?;
            if kind == Kind::Function {
                return Ok(());
            }
            if kind == Kind::If && !frame.has_else {
                if reachable {
                    e.line(&format!("goto L{label}_end;"));
                }
                e.line(&format!("L{label}_else:;"));
                let values: Vec<String> = frame.if_params.iter().map(|(v, _)| v.clone()).collect();
                e.assign(&frame.result_vars, &frame.results, &values)?;
            }
            match kind {
                Kind::Block => {
                    if reachable {
                        frame.end_dirty.union_with(&e.dirty_globals);
                    }
                    e.dirty_globals = frame.end_dirty;
                }
                Kind::If => {
                    if reachable {
                        frame.end_dirty.union_with(&e.dirty_globals);
                    }
                    if !frame.has_else {
                        frame.end_dirty.union_with(&frame.if_entry_dirty);
                    }
                    e.dirty_globals = frame.end_dirty;
                }
                Kind::Loop | Kind::Function => {}
            }
            if kind != Kind::Loop {
                e.line(&format!("L{label}_end:;"));
            }
            e.stack.truncate(frame.height);
            e.deps.truncate(frame.height);
            for (k, (v, &t)) in frame.result_vars.iter().zip(&frame.results).enumerate() {
                e.push_slot_existing(t, frame.height + k, v.clone());
            }
        }
        0x0c => {
            e.branch(index()? as usize)?;
            e.set_unreachable();
        }
        0x0d => {
            let (c, _) = e.pop()?;
            e.line(&format!("if ({c}) {{"));
            e.branch(index()? as usize)?;
            e.line("}");
        }
        0x0e => {
            let Immediate::BrTable(ref targets, default) = i.immediate else {
                return Err("br_table immediate".into());
            };
            let (idx, _) = e.pop()?;
            e.materialize(|_| true, None)?;
            if !targets.is_empty() {
                // Use an explicit jump table with a fenced lookup in hardened builds.
                e.line("#ifdef WT_SPECTRE_MITIGATIONS");
                e.line("{");
                e.line(&format!("uint32_t wt_idx = (uint32_t)({idx});"));
                e.line("static void *const volatile wt_targets[] = {");
                for k in 0..targets.len() {
                    e.line(&format!("&&wt_bt{pc}_{k},"));
                }
                e.line("};");
                e.line(&format!("if (wt_idx < {}u) {{", targets.len()));
                e.line("WT_SPEC_BARRIER();");
                e.line("goto *wt_targets[wt_idx];");
                e.line("}");
                e.line(&format!("goto wt_bt{pc}_default;"));
                e.line("#else");
            }
            e.line(&format!("switch ((uint32_t)({idx})) {{"));
            if !targets.is_empty() {
                e.line("#endif");
            }
            for (k, &d) in targets.iter().enumerate() {
                e.line("#ifdef WT_SPECTRE_MITIGATIONS");
                e.line(&format!("wt_bt{pc}_{k}: {{"));
                e.line("#else");
                e.line(&format!("case {k}u: {{"));
                e.line("#endif");
                e.branch(d as usize)?;
                e.line("}");
            }
            if !targets.is_empty() {
                e.line("#ifdef WT_SPECTRE_MITIGATIONS");
                e.line(&format!("wt_bt{pc}_default: {{"));
                e.line("#else");
            }
            e.line("default: {");
            if !targets.is_empty() {
                e.line("#endif");
            }
            e.branch(default as usize)?;
            e.line("}");
            e.line("}");
            e.set_unreachable();
        }
        0x0f => {
            let depth = e.frames.len() - 1;
            e.branch(depth)?;
            e.set_unreachable();
        }
        0x10 => {
            let f = index()? as usize;
            let ty = module.types.get(f).ok_or("call index")?;
            let n = ty.params.len();
            if e.stack.len() < n {
                return Err("operand stack underflow".into());
            }
            let at = e.stack.len() - n;
            let args: Vec<String> = e.stack.drain(at..).map(|(v, _)| v).collect();
            e.deps.truncate(at);
            if !module.fn_net_writes[f].is_empty() {
                e.materialize(|d| d.globals, None)?;
            }
            e.store_globals_for_call(module, f);
            let mut all = vec!["ctx".to_string(), "mb".to_string()];
            if f >= module.imports.len() {
                for g in module.fn_reg_globals(f) {
                    all.push(format!("gv{g}"));
                }
            }
            all.extend(args);
            let callee_abi = multi.lookup(&ty.results);
            let raw = if f < module.imports.len() {
                e.called_funcs.insert(f);
                format!("wt_import{f}({})", all.join(", "))
            } else if fn_is_inline_helper(module, f) {
                e.called_funcs.insert(f);
                format!("f{f}_inl({})", all.join(", "))
            } else {
                e.called_funcs.insert(f);
                format!("f{f}({})", all.join(", "))
            };
            emit_c_call_results(e, &ty.results, &callee_abi, &raw)?;
            if module.fn_may_grow[f] {
                e.refresh_ml(module);
            }
            e.load_globals_after_call(module, f);
        }
        0x11 => {
            let Immediate::Pair(ti, tbl) = i.immediate else {
                return Err("call_indirect immediate".into());
            };
            let &ci_id = module
                .ci_index
                .get(&(tbl, ti))
                .ok_or("call_indirect not registered")?;
            let ty = module
                .module_types
                .get(ti as usize)
                .ok_or("call_indirect type")?;
            let (idx, _) = e.pop()?;
            let n = ty.params.len();
            if e.stack.len() < n {
                return Err("operand stack underflow".into());
            }
            let at = e.stack.len() - n;
            let args: Vec<String> = e.stack.drain(at..).map(|(v, _)| v).collect();
            e.deps.truncate(at);
            if !module.ci_net_writes[ci_id].is_empty() {
                e.materialize(|d| d.globals, None)?;
            }
            e.store_globals_for_ci(module, ci_id);
            let mut all = vec!["ctx".to_string(), "mb".to_string()];
            for &g in &module.ci_reg_globals[ci_id] {
                all.push(format!("gv{g}"));
            }
            all.push(idx);
            all.extend(args);
            e.called_cis.insert(ci_id);
            let callee_abi = multi.lookup(&ty.results);
            let raw = format!("wt_ci{ci_id}({})", all.join(", "));
            emit_c_call_results(e, &ty.results, &callee_abi, &raw)?;
            if module.ci_may_grow[ci_id] {
                e.refresh_ml(module);
            }
            e.load_globals_after_ci(module, ci_id);
        }
        0x1a => {
            e.pop()?;
        }
        0x1b | 0x1c => {
            let (c, _, dc) = e.pop_dep()?;
            let (b, _, db) = e.pop_dep()?;
            let (a, t, da) = e.pop_dep()?;
            let max_u32 = da.max_u32.zip(db.max_u32).map(|(x, y)| x.max(y));
            let mut dep = da.union(&db).union(&dc);
            if t == ValType::I32 {
                dep.max_u32 = max_u32;
            }
            e.push_pure(t, &format!("({c}) ? ({a}) : ({b})"), dep)?;
        }
        0x20 => {
            let x = index()? as usize;
            let t = *locals.get(x).ok_or("local index")?;
            let mut dep = Dep::local(x as u32);
            if t == ValType::I32
                && let Some(&(c, m)) = e.local_bounds.get(&(x as u32))
            {
                dep.const_u32 = c;
                dep.max_u32 = m;
            }
            e.push_pure(t, &format!("l{x}"), dep)?;
        }
        0x21 => {
            let x = index()?;
            let (v, t, dep) = e.pop_dep()?;
            e.materialize(|d| d.locals.contains(&x), None)?;
            e.line(&format!("l{x} = {v};"));
            if t == ValType::I32 && (dep.const_u32.is_some() || dep.max_u32.is_some()) {
                e.local_bounds.insert(x, (dep.const_u32, dep.max_u32));
            } else {
                e.local_bounds.remove(&x);
            }
        }
        0x22 => {
            let x = index()?;
            let (v, t, dep) = e.pop_dep()?;
            let (c, m) = if t == ValType::I32 {
                (dep.const_u32, dep.max_u32)
            } else {
                (None, None)
            };
            e.push_bounded(t, &v, c, m)?;
            e.materialize(|d| d.locals.contains(&x), None)?;
            let v = e.top(1)?.remove(0);
            e.line(&format!("l{x} = {v};"));
            if c.is_some() || m.is_some() {
                e.local_bounds.insert(x, (c, m));
            } else {
                e.local_bounds.remove(&x);
            }
        }
        0x23 => {
            let x = index()? as usize;
            let (t, _) = module.globals.get(x).ok_or("global index")?;
            if let Some(c) = module.global_consts[x] {
                e.push_plain(*t, c_const_val(c));
            } else {
                let place = if e.globals_cached.contains(&(x as u32)) {
                    format!("gv{x}")
                } else {
                    format!("ctx->g{x}")
                };
                e.push_pure(*t, &place, Dep::global())?;
            }
        }
        0x24 => {
            let x = index()?;
            let (v, _) = e.pop()?;
            if module
                .global_consts
                .get(x as usize)
                .and_then(|c| *c)
                .is_some()
            {
                // Proven constant global.
            } else {
                e.materialize(|d| d.globals, None)?;
                if e.globals_cached.contains(&x) {
                    e.line(&format!("gv{x} = {v};"));
                    if e.globals_set.binary_search(&x).is_ok() {
                        e.dirty_globals.insert(x);
                    }
                } else {
                    e.line(&format!("ctx->g{x} = {v};"));
                }
            }
        }
        0x25 => {
            let t = index()?;
            let Some(&len) = module.mut_extern_tables.get(&t) else {
                return Err(format!("table.get on unsupported table {t}"));
            };
            let (idx, _) = e.pop()?;
            e.declare("tu0", "uint32_t");
            let go = e.trap_table_oob_goto();
            e.line(&format!("tu0 = (uint32_t)({idx});"));
            e.line(&format!("if (WT_UNLIKELY(tu0 >= {len}u)) {go}"));
            e.line("WT_SPEC_BARRIER();");
            e.push(ValType::EXTERNREF, &format!("ctx->t{t}[tu0]"))?;
        }
        0x26 => {
            let t = index()?;
            let Some(&len) = module.mut_extern_tables.get(&t) else {
                return Err(format!("table.set on unsupported table {t}"));
            };
            let (val, _) = e.pop()?;
            let (idx, _) = e.pop()?;
            e.declare("tu0", "uint32_t");
            let go = e.trap_table_oob_goto();
            e.line(&format!("tu0 = (uint32_t)({idx});"));
            e.line(&format!("if (WT_UNLIKELY(tu0 >= {len}u)) {go}"));
            e.line("WT_SPEC_BARRIER();");
            e.line(&format!("ctx->t{t}[tu0] = {val};"));
        }
        0xd0 => {
            e.push_plain(ValType::EXTERNREF, "0ULL".into());
        }
        0xd1 => {
            let (v, _, dv) = e.pop_dep()?;
            e.push_pure(ValType::I32, &format!("(int32_t)(({v}) == 0ULL)"), dv)?;
        }
        0x28..=0x35 => emit_c_load(module, e, ml, i)?,
        0x36..=0x3e => emit_c_store(module, e, ml, i)?,
        0x3f => {
            let mem = match i.immediate {
                Immediate::Index(m) => m,
                Immediate::None => 0,
                _ => return Err("memory.size immediate".into()),
            };
            if mem == 0 {
                if module.memory64 {
                    e.push(ValType::I64, "(int64_t)(ml >> 16)")?;
                } else if let Some(bytes) = module.fixed32 {
                    e.push_plain(ValType::I32, c_i32_lit((bytes >> 16) as i32));
                } else {
                    e.push(ValType::I32, "(int32_t)(ml >> 16)")?;
                }
            } else if module.host_ro_mems.contains_key(&mem)
                || module.host_rw_mems.contains_key(&mem)
            {
                let (_, len) = memory_operands(module, mem, ml);
                e.push(ValType::I32, &format!("(int32_t)({len} >> 16)"))?;
            } else {
                return Err(format!("memory.size on unsupported memory {mem}"));
            }
        }
        0x40 => {
            let (n, _) = e.pop()?;
            if module.memory64 {
                e.push(
                    ValType::I64,
                    &format!("wt_mem_grow(mb, &ctx->mem, (uint64_t)({n}))"),
                )?;
                e.refresh_ml(module);
            } else if let Some(bytes) = module.fixed32 {
                e.push(
                    ValType::I32,
                    &format!("(({n}) == 0 ? {} : -1)", bytes >> 16),
                )?;
            } else {
                e.push(
                    ValType::I32,
                    &format!("(int32_t)wt_mem_grow(mb, &ctx->mem, (uint64_t)(uint32_t)({n}))"),
                )?;
                e.refresh_ml(module);
            }
        }
        0x41 => {
            let Immediate::I32(v) = i.immediate else {
                return Err("i32.const".into());
            };
            e.push_plain_i32_const(c_i32_lit(v), v as u32);
        }
        0x42 => {
            let Immediate::I64(v) = i.immediate else {
                return Err("i64.const".into());
            };
            e.push_plain(ValType::I64, c_i64_lit(v));
        }
        0x43 => {
            let Immediate::F32(v) = i.immediate else {
                return Err("f32.const".into());
            };
            e.push_plain(ValType::F32, format!("wt_f32_bits({v:#x}u)"));
        }
        0x44 => {
            let Immediate::F64(v) = i.immediate else {
                return Err("f64.const".into());
            };
            e.push_plain(ValType::F64, format!("wt_f64_bits({v:#x}ULL)"));
        }
        0xfc0a => {
            let (dst_mem, src_mem) = match i.immediate {
                Immediate::Pair(d, s) => (d, s),
                Immediate::None => (0, 0),
                _ => return Err("memory.copy immediate".into()),
            };
            let (n, _) = e.pop()?;
            let (src, _) = e.pop()?;
            let (dst, _) = e.pop()?;
            let go = e.trap_oob_goto();
            if dst_mem == 0 && src_mem == 0 {
                if module.memory64 {
                    e.line(&format!("if (WT_UNLIKELY(wt_mcopy64(mb, {ml}, (uint64_t)({dst}), (uint64_t)({src}), (uint64_t)({n})))) {go}"));
                } else {
                    let trimmed = n.trim_matches(['(', ')']);
                    if let Ok(k) = trimmed.parse::<usize>()
                        && (1..=COPY_INLINE).contains(&k)
                    {
                        e.declare("tu0", "uint32_t");
                        e.declare("tu1", "uint32_t");
                        e.line(&format!(
                            "tu0 = (uint32_t)({dst}); tu1 = (uint32_t)({src});"
                        ));
                        e.line(&format!("if (WT_UNLIKELY((uint64_t)tu0 + {k}ULL > (uint64_t)({ml}) || (uint64_t)tu1 + {k}ULL > (uint64_t)({ml}))) {go}"));
                        e.line("WT_SPEC_BARRIER();");
                        e.line(&format!("memmove(mb + tu0, mb + tu1, {k}u);"));
                    } else {
                        e.line(&format!("if (WT_UNLIKELY(wt_mcopy(mb, {ml}, (uint32_t)({dst}), (uint32_t)({src}), (uint32_t)({n})))) {go}"));
                    }
                }
            } else {
                let (db, dl) = memory_operands(module, dst_mem, ml);
                let (sb, sl) = memory_operands(module, src_mem, ml);
                let dst_type = if dst_mem == 0 && module.memory64 {
                    "uint64_t"
                } else {
                    "uint32_t"
                };
                let src_type = if src_mem == 0 && module.memory64 {
                    "uint64_t"
                } else {
                    "uint32_t"
                };
                let copy = if dst_mem == src_mem {
                    "memmove"
                } else {
                    "memcpy"
                };
                e.line(&format!("{{ uint64_t d = ({dst_type})({dst}), s = ({src_type})({src}); uint32_t count = (uint32_t)({n});"));
                e.line(&format!("if (WT_UNLIKELY(d > {dl} || count > {dl} - d || s > {sl} || count > {sl} - s)) {go}"));
                e.line("WT_SPEC_BARRIER();");
                e.line(&format!("if (count) {copy}({db} + d, {sb} + s, count); }}"));
            }
        }
        0xfc0b => {
            let (n, _) = e.pop()?;
            let (val, _) = e.pop()?;
            let (dst, _) = e.pop()?;
            let go = e.trap_oob_goto();
            if let Immediate::Index(mem) = i.immediate
                && mem != 0
            {
                let (base, len) = memory_operands(module, mem, ml);
                e.line(&format!("if (WT_UNLIKELY(wt_mfill({base}, {len}, (uint32_t)({dst}), (uint8_t)({val}), (uint32_t)({n})))) {go}"));
            } else if module.memory64 {
                e.line(&format!("if (WT_UNLIKELY(wt_mfill64(mb, {ml}, (uint64_t)({dst}), (uint8_t)({val}), (uint64_t)({n})))) {go}"));
            } else {
                let trimmed = n.trim_matches(['(', ')']);
                if let Ok(k) = trimmed.parse::<usize>()
                    && (1..=COPY_INLINE).contains(&k)
                {
                    e.declare("tu0", "uint32_t");
                    e.line(&format!("tu0 = (uint32_t)({dst});"));
                    e.line(&format!(
                        "if (WT_UNLIKELY((uint64_t)tu0 + {k}ULL > (uint64_t)({ml}))) {go}"
                    ));
                    e.line("WT_SPEC_BARRIER();");
                    e.line(&format!("memset(mb + tu0, (uint8_t)({val}), {k}u);"));
                } else {
                    e.line(&format!("if (WT_UNLIKELY(wt_mfill(mb, {ml}, (uint32_t)({dst}), (uint8_t)({val}), (uint32_t)({n})))) {go}"));
                }
            }
        }
        0xfd00..=0xfdff => simd::emit(module, e, ml, i)?,
        _ => emit_c_numeric(e, op)?,
    }
    Ok(())
}

fn emit_c_call_results(e: &mut CEmitter, results: &[ValType], abi: &CRetAbi, raw: &str) -> Res<()> {
    match abi {
        CRetAbi::Void => {
            e.declare("ctr", "uint8_t");
            let go = e.trap_code_goto("ctr");
            e.line(&format!("ctr = {raw};"));
            e.line(&format!("if (WT_UNLIKELY(ctr)) {go}"));
        }
        CRetAbi::I32
        | CRetAbi::I64
        | CRetAbi::F32
        | CRetAbi::F64
        | CRetAbi::U64
        | CRetAbi::V128 => {
            let rty = c_ret_type(abi);
            let r = format!("cr_{rty}");
            e.declare(&r, &rty);
            let go = e.trap_code_goto(&format!("{r}.trap"));
            e.line(&format!("{r} = {raw};"));
            e.line(&format!("if (WT_UNLIKELY({r}.trap)) {go}"));
            e.push(results[0], &format!("{r}.v"))?;
        }
        CRetAbi::Pair32(a, b) => {
            e.declare("cr_R_u64", "R_u64");
            let go = e.trap_code_goto("cr_R_u64.trap");
            e.line(&format!("cr_R_u64 = {raw};"));
            e.line(&format!("if (WT_UNLIKELY(cr_R_u64.trap)) {go}"));
            e.push(*a, &c_unpack_u32(*a, "cr_R_u64.v"))?;
            e.push(*b, &c_unpack_u32(*b, "cr_R_u64.v >> 32"))?;
        }
        CRetAbi::Multi(id) => {
            let rty = format!("R_m{id}");
            let r = format!("cr_m{id}");
            e.declare(&r, &rty);
            let go = e.trap_code_goto(&format!("{r}.trap"));
            e.line(&format!("{r} = {raw};"));
            e.line(&format!("if (WT_UNLIKELY({r}.trap)) {go}"));
            for (k, &t) in results.iter().enumerate() {
                e.push(t, &format!("{r}.r{k}"))?;
            }
        }
    }
    Ok(())
}

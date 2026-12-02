//! Structured control flow, calls, and instruction dispatch.

use super::abi::{
    RetAbi, ok_return_expr, ret_abi, ret_err_expr, rust_type, try_suffix, unpack_u32_lane, zero,
};
use super::analysis::BitSet;
use super::arith::numeric;
use super::function::{Dep, Emitter, Frame, Function};
use super::{COPY_INLINE, Kind, Res, Target};
use wtime_types::{FuncType, ValType};
use wtime_validate::{Immediate, Instruction};

impl Function<'_> {
    fn block_type(&self, immediate: &Immediate) -> Res<(Vec<ValType>, Vec<ValType>)> {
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
                let t = self.module_type(*n as usize)?;
                (t.params.clone(), t.results.clone())
            }
            _ => return Err("unsupported block type".into()),
        })
    }

    fn module_type(&self, n: usize) -> Res<&FuncType> {
        self.module
            .module_types
            .get(n)
            .ok_or_else(|| "block type index out of range".into())
    }

    pub(super) fn instruction(
        &self,
        e: &mut Emitter,
        pc: usize,
        i: &Instruction,
        loop_written_globals: &[Vec<u32>],
    ) -> Res<()> {
        let op = i.opcode;
        // Dead code after an unconditional branch: skipped to its else or end.
        if e.frames.last().is_some_and(|f| f.unreachable) {
            match op {
                0x02..=0x04 => {
                    e.dead += 1;
                    return Ok(());
                }
                // Exception handling opens and closes blocks of its own: it
                // is refused here as it is in live code, so that skipping
                // cannot misread where the dead code ends.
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
        let suf = try_suffix(e.ret_abi)?;
        match op {
            0x00 => {
                let err = ret_err_expr(e.ret_abi, "Trap::Unreachable")?;
                e.line(&format!("return {err};"));
                e.set_unreachable();
            }
            0x01 => {}
            0x02 | 0x03 => {
                // Pending expressions are evaluated before the block: one
                // read after it would see the block's assignments, and a
                // variable bound inside it would end with it.
                e.materialize(|_| true, None)?;
                let (params, results) = self.block_type(&i.immediate)?;
                e.next += 1;
                let label = e.next;
                let mut result_vars = vec![];
                for t in &results {
                    let v = e.fresh("r");
                    e.line(&format!("let mut {v}: {} = {};", rust_type(*t)?, zero(*t)?));
                    result_vars.push(v);
                }
                let mut loop_vars = vec![];
                if op == 0x03 {
                    for &x in &loop_written_globals[pc] {
                        e.dirty_globals.insert(x);
                    }
                    let values = e.top(params.len())?;
                    let n = e.stack.len();
                    for (k, (v, t)) in values.iter().zip(&params).enumerate() {
                        let lv = e.fresh("p");
                        e.line(&format!("let mut {lv}: {} = {v};", rust_type(*t)?));
                        e.stack[n - params.len() + k].0 = lv.clone();
                        loop_vars.push(lv);
                    }
                }
                let height = e.stack.len() - params.len();
                e.line(&format!(
                    "'L{label}: {}",
                    if op == 0x03 { "loop {" } else { "{" }
                ));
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
                let (params, results) = self.block_type(&i.immediate)?;
                let (c, _) = e.pop()?;
                e.materialize(|_| true, None)?;
                e.next += 1;
                let label = e.next;
                let mut result_vars = vec![];
                for t in &results {
                    let v = e.fresh("r");
                    e.line(&format!("let mut {v}: {} = {};", rust_type(*t)?, zero(*t)?));
                    result_vars.push(v);
                }
                let height = e.stack.len() - params.len();
                let if_params = e.stack[height..].to_vec();
                e.line(&format!("'L{label}: {{ if {c} != 0 {{"));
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
                let frame = e.frames.last().ok_or("else without if")?;
                if !frame.unreachable {
                    let vars = frame.result_vars.clone();
                    let values = e.top(vars.len())?;
                    e.assign(&vars, &values);
                }
                let cur_dirty = e.dirty_globals.clone();
                let frame = e.frames.last_mut().ok_or("else without if")?;
                if !frame.unreachable {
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
                e.line("} else {");
            }
            0x0b => {
                let frame = e.frames.last().ok_or("end without block")?;
                let (kind, label, reachable) = (frame.kind, frame.label, !frame.unreachable);
                if reachable {
                    match kind {
                        Kind::Function => {
                            let values = e.top(frame.results.len())?;
                            e.store_globals_return();
                            e.line(&format!("return {};", ok_return_expr(e.ret_abi, &values)));
                        }
                        Kind::Block | Kind::If | Kind::Loop => {
                            let vars = frame.result_vars.clone();
                            let values = e.top(vars.len())?;
                            e.assign(&vars, &values);
                            if kind == Kind::Loop {
                                e.line(&format!("break 'L{label};"));
                            }
                        }
                    }
                }
                let mut frame = e.frames.pop().ok_or("end without block")?;
                if kind == Kind::Function {
                    return Ok(());
                }
                if kind == Kind::If && !frame.has_else {
                    // The implicit else passes the params through as results.
                    e.line("} else {");
                    let values: Vec<String> =
                        frame.if_params.iter().map(|(v, _)| v.clone()).collect();
                    e.assign(&frame.result_vars, &values);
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
                e.line(if kind == Kind::If { "} }" } else { "}" });
                e.stack.truncate(frame.height);
                e.deps.truncate(frame.height);
                for (v, t) in frame.result_vars.iter().zip(&frame.results) {
                    e.push_plain(*t, v.clone());
                }
            }
            0x0c => {
                e.branch(index()? as usize)?;
                e.set_unreachable();
            }
            0x0d => {
                let (c, _) = e.pop()?;
                e.line(&format!("if {c} != 0 {{"));
                e.branch(index()? as usize)?;
                e.line("}");
            }
            0x0e => {
                let Immediate::BrTable(ref targets, default) = i.immediate else {
                    return Err("br_table immediate".into());
                };
                let (idx, _) = e.pop()?;
                e.materialize(|_| true, None)?;
                e.line(&format!("match {idx} as u32 {{"));
                for (k, &d) in targets.iter().enumerate() {
                    e.line(&format!("{k} => {{"));
                    e.branch(d as usize)?;
                    e.line("}");
                }
                e.line("_ => {");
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
                let ty = self.module.types.get(f).ok_or("call index")?;
                let n = ty.params.len();
                if e.stack.len() < n {
                    return Err("operand stack underflow".into());
                }
                let at = e.stack.len() - n;
                let args: Vec<String> = e.stack.drain(at..).map(|(v, _)| v).collect();
                e.deps.truncate(at);
                if self.module.noreturn_imports[f] {
                    // Cold, never-returning host import (`goose.abort`, `goose.exit`):
                    // returns `Trap` directly, so no globals need storing or reloading.
                    let mut all = vec!["mb".to_string()];
                    all.extend(args);
                    let err =
                        ret_err_expr(e.ret_abi, &format!("ctx.import{f}({})", all.join(", ")))?;
                    e.line(&format!("return {err};"));
                    e.set_unreachable();
                } else {
                    // Materialize pending expressions reading globals only if callee net-writes globals.
                    if !self.module.fn_net_writes[f].is_empty() {
                        e.materialize(|d| d.globals, None)?;
                    }
                    e.store_globals_for_call(self.module, f);
                    let mut all = vec!["mb".to_string()];
                    for g in self.module.fn_reg_globals(f) {
                        all.push(format!("gv{g}"));
                    }
                    all.extend(args);
                    if f < self.module.imports.len() {
                        let call = format!("t!(ctx.import{f}({}){suf})", all.join(", "));
                        match ty.results.as_slice() {
                            [] => e.line(&format!("{call};")),
                            [t] => e.push(*t, &call)?,
                            ts => {
                                let vars: Vec<String> = ts.iter().map(|_| e.fresh("v")).collect();
                                e.line(&format!("let ({}) = {call};", vars.join(", ")));
                                for (v, t) in vars.into_iter().zip(ts) {
                                    e.push_plain(*t, v);
                                }
                            }
                        }
                    } else {
                        let raw = format!("ctx.f{f}({})", all.join(", "));
                        self.emit_wasm_call_results(e, &ty.results, &raw, &suf)?;
                    }
                    if self.module.fn_may_grow[f] {
                        e.refresh_ml(self.module)?;
                    }
                    e.load_globals_after_call(self.module, f);
                }
            }
            0x11 => {
                let Immediate::Pair(ti, tbl) = i.immediate else {
                    return Err("call_indirect immediate".into());
                };
                let &ci_id = self
                    .module
                    .ci_index
                    .get(&(tbl, ti))
                    .ok_or("call_indirect not registered")?;
                let ty = self
                    .module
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
                if !self.module.ci_net_writes[ci_id].is_empty() {
                    e.materialize(|d| d.globals, None)?;
                }
                e.store_globals_for_ci(self.module, ci_id);
                let mut all = vec!["mb".to_string()];
                for &g in &self.module.ci_reg_globals[ci_id] {
                    all.push(format!("gv{g}"));
                }
                all.push(idx);
                all.extend(args);
                let raw = format!("ctx.ci{ci_id}({})", all.join(", "));
                self.emit_wasm_call_results(e, &ty.results, &raw, &suf)?;
                if self.module.ci_may_grow[ci_id] {
                    e.refresh_ml(self.module)?;
                }
                e.load_globals_after_ci(self.module, ci_id);
            }
            0x1a => {
                e.pop()?;
            }
            0x1b | 0x1c => {
                let (c, _, dc) = e.pop_dep()?;
                let (b, _, db) = e.pop_dep()?;
                let (a, t, da) = e.pop_dep()?;
                e.push_pure(
                    t,
                    &format!("if {c} != 0 {{ {a} }} else {{ {b} }}"),
                    da.union(&db).union(&dc),
                )?;
            }
            0x20 => {
                let x = index()? as usize;
                let t = *self.locals.get(x).ok_or("local index")?;
                e.push_pure(t, &format!("l{x}"), Dep::local(x as u32))?;
            }
            0x21 => {
                let x = index()?;
                let (v, _) = e.pop()?;
                e.materialize(|d| d.locals.contains(&x), None)?;
                e.line(&format!("l{x} = {v};"));
            }
            0x22 => {
                let x = index()?;
                // The value stays on the stack: bound once, then copied.
                let (v, t) = e.pop()?;
                e.push(t, &v)?;
                e.materialize(|d| d.locals.contains(&x), None)?;
                let v = e.top(1)?.remove(0);
                e.line(&format!("l{x} = {v};"));
            }
            0x23 => {
                let x = index()? as usize;
                let (t, _) = self.module.globals.get(x).ok_or("global index")?;
                if let Some(c) = self.module.global_consts[x] {
                    e.push_plain(*t, c.rust_literal());
                } else {
                    let place = if e.globals_cached.contains(&(x as u32)) {
                        format!("gv{x}")
                    } else {
                        format!("ctx.g{x}")
                    };
                    e.push_pure(*t, &place, Dep::global())?;
                }
            }
            0x24 => {
                let x = index()?;
                let (v, _) = e.pop()?;
                if self
                    .module
                    .global_consts
                    .get(x as usize)
                    .and_then(|c| *c)
                    .is_some()
                {
                    // Proven constant-init global: every write stores the same constant.
                } else {
                    e.materialize(|d| d.globals, None)?;
                    if e.globals_cached.contains(&x) {
                        e.line(&format!("gv{x} = {v};"));
                        if e.globals_set.binary_search(&x).is_ok() {
                            e.dirty_globals.insert(x);
                        }
                    } else {
                        e.line(&format!("ctx.g{x} = {v};"));
                    }
                }
            }
            0x25 => {
                let t = index()?;
                if !self.module.mut_extern_tables.contains_key(&t) {
                    return Err(format!("table.get on unsupported table {t}"));
                }
                let (idx, _) = e.pop()?;
                e.push(
                    ValType::EXTERNREF,
                    &format!("t!(ctx.t{t}.get({idx} as u32 as usize).copied().ok_or(Trap::TableOutOfBounds){suf})"),
                )?;
            }
            0x26 => {
                let t = index()?;
                if !self.module.mut_extern_tables.contains_key(&t) {
                    return Err(format!("table.set on unsupported table {t}"));
                }
                let (val, _) = e.pop()?;
                let (idx, _) = e.pop()?;
                e.line(&format!("*t!(ctx.t{t}.get_mut({idx} as u32 as usize).ok_or(Trap::TableOutOfBounds){suf}) = {val};"));
            }
            0xd0 => {
                e.push_plain(ValType::EXTERNREF, "0u64".into());
            }
            0xd1 => {
                let (v, _, dv) = e.pop_dep()?;
                e.push_pure(ValType::I32, &format!("({v} == 0u64) as i32"), dv)?;
            }
            0x28..=0x35 | 0xfd00 => self.load(e, i)?,
            0x36..=0x3e | 0xfd0b => self.store(e, i)?,
            0xfd01..=0xfd0a | 0xfd54..=0xfd5d if self.module.target == Target::BlotCdylib => {
                self.simd_memory(e, i)?
            }
            0x3f => {
                let mem = index()?;
                if mem != 0 {
                    e.push(ValType::I32, &format!("(ctx.view{mem}.len() >> 16) as i32"))?;
                } else if !self.module.memory64 {
                    if let Some(bytes) = self.module.fixed32 {
                        e.push_plain(ValType::I32, format!("({}i32)", bytes >> 16));
                    } else {
                        e.push(ValType::I32, "(ml >> 16) as i32")?;
                    }
                } else if let Some(bytes) = self.module.fixed64 {
                    e.push_plain(ValType::I64, format!("({}i64)", bytes >> 16));
                } else if self.module.flat64 {
                    e.push(ValType::I64, "(ml >> 16) as i64")?;
                } else {
                    e.push(ValType::I64, "(ctx.outer.len() >> 16) as i64")?;
                }
            }
            0x40 => {
                let (n, _) = e.pop()?;
                if !self.module.memory64 {
                    if let Some(bytes) = self.module.fixed32 {
                        e.push(
                            ValType::I32,
                            &format!("if ({n}) == 0 {{ {}i32 }} else {{ -1i32 }}", bytes >> 16),
                        )?;
                    } else {
                        let delta = self.address(&n);
                        e.push(ValType::I32, &format!("ctx.mem.grow({delta}) as i32"))?;
                        e.refresh_ml(self.module)?;
                    }
                } else if let Some(bytes) = self.module.fixed64 {
                    e.push(
                        ValType::I64,
                        &format!("if ({n}) == 0 {{ {}i64 }} else {{ -1i64 }}", bytes >> 16),
                    )?;
                } else {
                    let delta = self.address(&n);
                    e.push(ValType::I64, &format!("ctx.outer.grow({delta})"))?;
                    e.refresh_ml(self.module)?;
                }
            }
            0x41 => {
                let Immediate::I32(v) = i.immediate else {
                    return Err("i32.const".into());
                };
                e.push_plain(ValType::I32, format!("({v}i32)"));
            }
            0x42 => {
                let Immediate::I64(v) = i.immediate else {
                    return Err("i64.const".into());
                };
                e.push_plain(ValType::I64, format!("({v}i64)"));
            }
            0x43 => {
                let Immediate::F32(v) = i.immediate else {
                    return Err("f32.const".into());
                };
                e.push_plain(ValType::F32, format!("f32::from_bits({v:#x})"));
            }
            0x44 => {
                let Immediate::F64(v) = i.immediate else {
                    return Err("f64.const".into());
                };
                e.push_plain(ValType::F64, format!("f64::from_bits({v:#x})"));
            }
            0xfc0a => {
                let (n, _) = e.pop()?;
                let (src, _) = e.pop()?;
                let (dst, _) = e.pop()?;
                if self.module.target == Target::BlotCdylib {
                    let Immediate::Pair(dst_mem, src_mem) = i.immediate else {
                        return Err("memory.copy immediate".into());
                    };
                    let dest = self.blot_memory(dst_mem);
                    let source = self.blot_memory(src_mem);
                    e.line(&format!("t!({dest}.copy_from({dst} as u32, {source}, {src} as u32, {n} as u32){suf});"));
                    return Ok(());
                }
                let literal = n.trim_matches(['(', ')']);
                let constant = literal
                    .strip_suffix("i32")
                    .or(literal.strip_suffix("i64"))
                    .and_then(|k| k.parse::<usize>().ok());
                let ml = self.ml();
                match constant {
                    Some(k @ 1..=COPY_INLINE) if !self.module.memory64 => {
                        e.line(&format!("t!(m32::copy_n::<CAP32, {k}>(mb, {ml}, {dst} as u32, {src} as u32){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) if self.module.cap64.is_some() => {
                        e.line(&format!("t!(m64f::copy_n::<CAP64, {k}>(mb, {ml}, {dst} as u64, {src} as u64){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) if self.module.flat64 || e.in_flat_region => {
                        e.line(&format!("t!(m64::fcopy_n::<{k}>(mb, {ml}, {dst} as u64, {src} as u64){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) => {
                        e.line(&format!("t!(m64::copy_n::<{k}>(mb, {ml}, &mut ctx.outer, {dst} as u64, {src} as u64){suf});"))
                    }
                    _ if !self.module.memory64 => {
                        e.line(&format!("t!(m32::copy::<CAP32>(mb, {ml}, {dst} as u32, {src} as u32, {n} as u32){suf});"));
                    }
                    _ => {
                        let (dst, src, n) = (self.address(&dst), self.address(&src), self.address(&n));
                        e.line(&format!("t!(copy_parts(mb, &mut ctx.outer, {dst}, {src}, {n}){suf});"));
                    }
                }
            }
            0xfc0b => {
                let (n, _) = e.pop()?;
                let (value, _) = e.pop()?;
                let (dst, _) = e.pop()?;
                if self.module.target == Target::BlotCdylib {
                    let dest = self.blot_memory(index()?);
                    e.line(&format!(
                        "t!({dest}.fill({dst} as u32, {value} as u8, {n} as u32){suf});"
                    ));
                    return Ok(());
                }
                let literal = n.trim_matches(['(', ')']);
                let constant = literal
                    .strip_suffix("i32")
                    .or(literal.strip_suffix("i64"))
                    .and_then(|k| k.parse::<usize>().ok());
                let ml = self.ml();
                match constant {
                    Some(k @ 1..=COPY_INLINE) if !self.module.memory64 => {
                        e.line(&format!("t!(m32::fill_n::<CAP32, {k}>(mb, {ml}, {dst} as u32, {value} as u8){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) if self.module.cap64.is_some() => {
                        e.line(&format!("t!(m64f::fill_n::<CAP64, {k}>(mb, {ml}, {dst} as u64, {value} as u8){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) if self.module.flat64 || e.in_flat_region => {
                        e.line(&format!("t!(m64::ffill_n::<{k}>(mb, {ml}, {dst} as u64, {value} as u8){suf});"))
                    }
                    Some(k @ 1..=COPY_INLINE) => {
                        e.line(&format!("t!(m64::fill_n::<{k}>(mb, {ml}, &mut ctx.outer, {dst} as u64, {value} as u8){suf});"))
                    }
                    _ if !self.module.memory64 => {
                        e.line(&format!("t!(m32::fill::<CAP32>(mb, {ml}, {dst} as u32, {value} as u8, {n} as u32){suf});"));
                    }
                    _ => {
                        let (dst, n) = (self.address(&dst), self.address(&n));
                        e.line(&format!("t!(fill_parts(mb, &mut ctx.outer, {dst}, {value} as u8, {n}){suf});"));
                    }
                }
            }
            0xfd0c => {
                let Immediate::Bytes(ref b) = i.immediate else {
                    return Err("v128.const".into());
                };
                let bytes: [u8; 16] = b.as_ref().try_into().map_err(|_| "v128.const")?;
                e.push_plain(ValType::V128, format!("{}u128", u128::from_le_bytes(bytes)));
            }
            // i8x16, i16x8 and i32x4.splat: the low lane bits times a
            // multiplier with a 1 at the start of every lane.
            0xfd0f..=0xfd11 => {
                let (a, _) = e.pop()?;
                let (lane, ones) = match op {
                    0xfd0f => ("u8", 0x0101_0101_0101_0101_0101_0101_0101_0101u128),
                    0xfd10 => ("u16", 0x0001_0001_0001_0001_0001_0001_0001_0001u128),
                    _ => ("u32", 0x0000_0001_0000_0001_0000_0001_0000_0001u128),
                };
                e.push(
                    ValType::V128,
                    &format!("(({a} as {lane} as u128).wrapping_mul({ones}u128))"),
                )?;
            }
            0xfd12 => {
                let (a, _) = e.pop()?;
                e.push(
                    ValType::V128,
                    &format!("(({a} as u64 as u128) | (({a} as u64 as u128) << 64))"),
                )?;
            }
            0xfd16 => {
                let lane = index()?;
                let (v, _) = e.pop()?;
                e.push(ValType::I32, &format!("({v} >> {}) as u8 as i32", lane * 8))?;
            }
            0xfd1d => {
                let lane = index()?;
                let (v, _) = e.pop()?;
                e.push(
                    ValType::I64,
                    &format!("({v} >> {}) as u64 as i64", 64 * lane),
                )?;
            }
            0xfd1e => {
                let lane = index()?;
                let (x, _) = e.pop()?;
                let (v, _) = e.pop()?;
                let shift = 64 * lane;
                e.push(
                    ValType::V128,
                    &format!("({v} & !(0xffff_ffff_ffff_ffffu128 << {shift})) | (({x} as u64 as u128) << {shift})"),
                )?;
            }
            _ => match numeric(op) {
                Some((arity, out, template)) => {
                    let b = if arity == 2 { Some(e.pop_dep()?) } else { None };
                    let (a, _, da) = e.pop_dep()?;
                    let mut expr = template.replace("{a}", &a);
                    let mut dep = da;
                    if let Some((b, _, db)) = b {
                        expr = expr.replace("{b}", &b);
                        dep = dep.union(&db);
                    }
                    if template.contains("t!(") {
                        // Traps: evaluated here, in order.
                        let expr = expr.replace("{try}", &suf);
                        e.push(out, &expr)?;
                    } else {
                        e.push_pure(out, &expr, dep)?;
                    }
                }
                None => return Err(format!("unsupported instruction {op:#x}")),
            },
        }
        Ok(())
    }

    fn emit_wasm_call_results(
        &self,
        e: &mut Emitter,
        results: &[ValType],
        raw: &str,
        suf: &str,
    ) -> Res<()> {
        match ret_abi(results) {
            RetAbi::Void => {
                e.line(&format!("tv!({raw}{suf});"));
            }
            RetAbi::Scalar(t) => {
                e.push(t, &format!("tc!({raw}{suf})"))?;
            }
            RetAbi::Pair32(a, b) => {
                let p = e.fresh("v");
                e.line(&format!("let {p}: u64 = tc!({raw}{suf});"));
                let v0 = e.fresh("v");
                let v1 = e.fresh("v");
                e.line(&format!(
                    "let {v0}: {} = {};",
                    rust_type(a)?,
                    unpack_u32_lane(a, &format!("{p} as u32"))
                ));
                e.line(&format!(
                    "let {v1}: {} = {};",
                    rust_type(b)?,
                    unpack_u32_lane(b, &format!("({p} >> 32) as u32"))
                ));
                e.push_plain(a, v0);
                e.push_plain(b, v1);
            }
            RetAbi::Result => {
                let call = format!("t!({raw}{suf})");
                match results {
                    [] => e.line(&format!("{call};")),
                    [t] => e.push(*t, &call)?,
                    ts => {
                        let vars: Vec<String> = ts.iter().map(|_| e.fresh("v")).collect();
                        e.line(&format!("let ({}) = {call};", vars.join(", ")));
                        for (v, t) in vars.into_iter().zip(ts) {
                            e.push_plain(*t, v);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

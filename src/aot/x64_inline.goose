namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_heap;
import aot.x64_sparse;
import aot.x64_lanes;
import aot.x64_tidy;
import aot.x64_fold;
import aot.x64_range;
import aot.x64_crc32;
import aot.x64_vreg;
import aot.x64_counts;

// Wasm-level small-function inliner for standalone x86-64 AOT.
// Runs on a cloned decoded module before interprocedural analysis (can_throw,
// uses_r13/r14, DCE, fast-ABI prep) so all downstream analyses see the exact
// post-inlining IR and dead single-caller callees are eliminated automatically.

fn inline_simple_val_bt(vt: wtype::ValType) -> i64, bool {
    match vt.kind {
        I32 => { return -1, true; },
        I64 => { return -2, true; },
        F32 => { return -3, true; },
        F64 => { return -4, true; },
        V128 => { return -5, true; },
        _ => { return 0, false; },
    }
}

fn inline_zero_insn(vt: wtype::ValType) -> wdec::Instruction {
    match vt.kind {
        I32 => { return wdec::Instruction { opcode: 0x41, imm_kind: wdec::IMM_I32, a: 0, .. }; },
        I64 => { return wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: 0, .. }; },
        F32 => { return wdec::Instruction { opcode: 0x43, imm_kind: wdec::IMM_F32, a: 0, .. }; },
        F64 => { return wdec::Instruction { opcode: 0x44, imm_kind: wdec::IMM_F64, u64_val: 0, .. }; },
        _ => { return wdec::Instruction { opcode: 0xFD0C, imm_kind: wdec::IMM_BYTES16, u64_val: 0, u64_val2: 0, .. }; },
    }
}

struct InlineCalleeInfo {
    eligible: bool = false,
    need_wrap: bool = false,
    insns_len: i64 = 0,
    hot_insns: i64 = 0,
    calls: i64 = 0,
    hot_calls: i64 = 0, // calls executed in PGO (or all non-trap calls without PGO)
    total_locs: i64 = 0,
    block_bt: u64 = 0,
    entry: u8 = 0,      // the count of its first block, see x64_counts.goose
    entered: i64 = 0,   // with all digits
    zero_mask: u64 = 0, // bit l set if declared local l (0..63) may be read before write
    has_loop: bool = false,
}

// The type of a block that takes nothing and has the results of `ty`.
fn inline_result_block(m: wdec::Module&, ty: wtype::SubTypeRec) -> i64 {
    for i in 0..m.subtypes.len {
        let t = m.subtypes[i];
        if t.comp_kind != ty.comp_kind || t.len1 != 0 || t.len2 != ty.len2 { continue; }
        var same = true;
        for k in 0..ty.len2 {
            if !(m.val_types[t.start2 + k] == m.val_types[ty.start2 + k]) { same = false; break; }
        }
        if same { return i; }
    }
    var made = ty;
    made.len1 = 0;
    m.subtypes.push(made);
    return m.subtypes.len - 1;
}

// The longest function that --optimize inlines at every call.
const INLINE_DEEP: i64 = 70;
// With counts, the longest one that it inlines at the calls that most executed
// calls come from, at the other calls, and at those that did not run.
const INLINE_HOT: i64 = 600;
const INLINE_WARM: i64 = 12;
const INLINE_COLD: i64 = 6;

// `deep`: the optimizing compiler takes functions of any size, with any number
// of locals and up to sixteen results.
fn inline_analyze_callee(m: const wdec::Module&, bi: i64, cdylib: bool = false, deep: bool = false, cas_func: i64 = -1) -> InlineCalleeInfo {
    var info = InlineCalleeInfo {};
    let body = m.bodies[bi];
    if body.insns_len < 1 || body.insns_len > (if deep { INLINE_HOT } else { 128 }) { return info; }
    let end = body.insns_start + body.insns_len;
    if m.insns[end - 1].opcode != 0x0B { return info; }
    let ty = m.subtypes[m.functions[bi]];
    if ty.len2 > (if deep { 16 } else { 1 }) || !deep && (body.locals_len > 24 || ty.len1 + body.locals_len > 32) { return info; }
    if cdylib && vs_library_signature(m, ty) {
        let code = m.insns[body.insns_start..end];
        if vs_numeric_leaf(code) || vs_guarded_leaf(code) { return info; }
    }
    if cdylib {
        var h_base: i64 = 0;
        var h_ord: u16 = 0;
        if heap_match_sift(m, m.imported_funcs + (bi as u32), h_base, h_ord) { return info; }
    }
    var bt: i64 = -64;
    if ty.len2 == 1 {
        let rbt, rok = inline_simple_val_bt(m.val_types[ty.start2]);
        if !rok { return info; }
        bt = rbt;
    }
    if ty.len2 > 1 {
        for p in 0..ty.len2 {
            let _, ok = inline_simple_val_bt(m.val_types[ty.start2 + p]);
            if !ok { return info; }
        }
    }
    for p in 0..ty.len1 {
        let _, ok = inline_simple_val_bt(m.val_types[ty.start1 + p]);
        if !ok { return info; }
    }
    for l in 0..body.locals_len {
        let _, ok = inline_simple_val_bt(m.local_types[body.locals_start + l]);
        if !ok { return info; }
    }
    let self_fidx = (m.imported_funcs as i64) + bi;
    let entry = count_first(m, body.insns_start, end);
    var depth: i64 = 0;
    var calls: i64 = 0;
    var hot_calls: i64 = 0;
    var hot_insns: i64 = 0;
    var need_wrap = false;
    var seen_branch = false;
    var has_loop = false;
    var written_mask: u64 = 0;
    var zero_mask: u64 = 0;
    let nparams = ty.len1;
    for ip in body.insns_start..(end - 1) {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if x64_counts.len == 0 || entry <= COUNT_ZERO || !count_takes(op) || (ins.aux > COUNT_ZERO && (ins.aux as i64) + 18 >= (entry as i64)) {
            hot_insns += 1;
        }
        if deep && op == 0x0E {
            for k in 0..wdec::pool_len(ins) { if (m.u32_pool[wdec::pool_start(ins) + k] as i64) == depth { need_wrap = true; } }
            if (ins.b as i64) == depth { need_wrap = true; }
            seen_branch = true;
            continue;
        }
        if deep && (op == 0xFC0A || op == 0xFC0B) {
            calls += 1;
            let cold_call = x64_counts.len > 0 && (ins.aux == COUNT_ZERO || (entry > COUNT_ZERO && (ins.aux as i64) + 18 < (entry as i64)));
            if !cold_call { hot_calls += 1; }
            continue;
        }
        if op == 0x0E || op == 0x12 || op == 0x13 || op == 0x15 || op == 0x1F
            || op == 0xFC08 || op == 0xFC0A || op == 0xFC0B
            || op == 0xD5 || op == 0xD6 || (op >= 0xE0 && op <= 0xE6)
            || (op >= 0xFB00 && op <= 0xFBFF) || (op >= 0xFE00 && op <= 0xFEFF) {
            return info;
        }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            depth += 1;
            seen_branch = true;
            if op == 0x03 { has_loop = true; }
        } else if op == 0x0B {
            if depth <= 0 { return info; }
            depth -= 1;
        } else if op == 0x0F {
            need_wrap = true;
            seen_branch = true;
        } else if op == 0x0C || op == 0x0D {
            if (ins.a as i64) == depth { need_wrap = true; }
            seen_branch = true;
        } else if op == 0x10 {
            if (ins.a as i64) == self_fidx { return info; }
            if (ins.a as i64) != cas_func {
                calls += 1;
                let trap_call = ip + 1 < end && m.insns[ip + 1].opcode == 0x00;
                let cold_call = x64_counts.len > 0 && (ins.aux == COUNT_ZERO || (entry > COUNT_ZERO && (ins.aux as i64) + 18 < (entry as i64)));
                if !trap_call && !cold_call { hot_calls += 1; }
            }
        } else if op == 0x11 || op == 0x14 || op == 0x40 {
            calls += 1;
            let cold_call = x64_counts.len > 0 && (ins.aux == COUNT_ZERO || (entry > COUNT_ZERO && (ins.aux as i64) + 18 < (entry as i64)));
            if !cold_call { hot_calls += 1; }
        } else if op == 0x20 {
            let idx = ins.a as i64;
            if idx >= nparams && idx - nparams < 64 {
                let bit = (1 as u64) << ((idx - nparams) as u32);
                if (written_mask & bit) == 0 { zero_mask |= bit; }
            }
        } else if op == 0x21 || op == 0x22 {
            let idx = ins.a as i64;
            if depth == 0 && !seen_branch && idx >= nparams && idx - nparams < 64 {
                let bit = (1 as u64) << ((idx - nparams) as u32);
                written_mask |= bit;
            }
        }
    }
    if depth != 0 { return info; }
    // Never inline non-returning trap/panic stubs: inlining them bloats callers
    // and destroys `vs_match_cold_trap` (`if(void) { [const;] call trap; unreachable } end`).
    var last = end - 2;
    while last > body.insns_start && m.insns[last].opcode == 0x0B { last -= 1; }
    if ty.len2 == 0 && !need_wrap && last >= body.insns_start && m.insns[last].opcode == 0x00 {
        var leaves = false;
        for ip in body.insns_start..last {
            let op = m.insns[ip].opcode;
            if op >= 0x0C && op <= 0x0F || op == 0x04 { leaves = true; break; }
        }
        if !leaves { return info; }
    }
    info.eligible = true;
    info.need_wrap = need_wrap;
    info.insns_len = body.insns_len;
    info.hot_insns = hot_insns;
    info.calls = calls;
    info.hot_calls = hot_calls;
    info.total_locs = ty.len1 + body.locals_len;
    info.block_bt = bt as! u64;
    info.zero_mask = zero_mask;
    info.has_loop = has_loop;
    info.entry = entry;
    info.entered = count_entry(m, body.insns_start, end);
    return info;
}

fn inline_clone_module(src: const wdec::Module&, dst: wdec::Module&) {
    dst.budget = src.budget;
    dst.bytes.append(src.bytes);
    dst.customs.append(src.customs);
    dst.subtypes.append(src.subtypes);
    dst.type_groups.append(src.type_groups);
    dst.val_types.append(src.val_types);
    dst.fields.append(src.fields);
    dst.imports.append(src.imports);
    dst.functions.append(src.functions);
    dst.tables.append(src.tables);
    dst.memories.append(src.memories);
    dst.globals.append(src.globals);
    dst.exports.append(src.exports);
    dst.has_start = src.has_start;
    dst.start_func = src.start_func;
    dst.elements.append(src.elements);
    dst.elem_exprs.append(src.elem_exprs);
    dst.data.append(src.data);
    dst.bodies.append(src.bodies);
    dst.tags.append(src.tags);
    dst.has_data_count = src.has_data_count;
    dst.data_count = src.data_count;
    dst.saw_data_count_op = src.saw_data_count_op;
    dst.saw_cont_op = src.saw_cont_op;
    dst.saw_gc_op = src.saw_gc_op;
    dst.saw_host_tail = src.saw_host_tail;
    dst.insns.append(src.insns);
    dst.widths_known = src.widths_known;
    dst.u32_pool.append(src.u32_pool);
    dst.catches.append(src.catches);
    dst.resume_handlers.append(src.resume_handlers);
    dst.local_types.append(src.local_types);
    dst.import_order.append(src.import_order);
    dst.imported_funcs = src.imported_funcs;
    dst.imported_tables = src.imported_tables;
    dst.imported_memories = src.imported_memories;
    dst.imported_globals = src.imported_globals;
    dst.imported_tags = src.imported_tags;
}

fn inline_is_pure_push(op: u16) -> bool {
    return op == 0x20 || op == 0x41 || op == 0x42 || op == 0x43 || op == 0x44 || op == 0xFD0C;
}

fn inline_is_tail_site(m: const wdec::Module&, ip: i64, start: i64, end: i64, ret_loc: i64, lo_ep: i64, ep_pos: i64, open_stack: const i64[:], close_at: const i32[:]) -> bool {
    var k = ip + 1;
    while k < ep_pos && m.insns[k].opcode == 0x0B { k += 1; }
    if k < end && m.insns[k].opcode == 0x0F { return true; }
    if ret_loc < 0 {
        if k == ep_pos { return true; }
        if k < end && m.insns[k].opcode == 0x0C {
            let d = m.insns[k].a as i64;
            if d == open_stack.len { return true; }
            if d < open_stack.len {
                let op_ip = open_stack[open_stack.len - 1 - d];
                return m.insns[op_ip].opcode != 0x03 && (close_at[op_ip - start] as i64) >= lo_ep;
            }
        }
        return false;
    }
    if k < end && m.insns[k].opcode == 0x21 && (m.insns[k].a as i64) == ret_loc {
        k += 1;
        while k < ep_pos && m.insns[k].opcode == 0x0B { k += 1; }
        if k == ep_pos { return true; }
        if k < end && m.insns[k].opcode == 0x0C {
            let d = m.insns[k].a as i64;
            if d < open_stack.len {
                let op_ip = open_stack[open_stack.len - 1 - d];
                let cl = close_at[op_ip - start] as i64;
                return m.insns[op_ip].opcode != 0x03 && cl >= lo_ep && cl < ep_pos;
            }
        }
    }
    return false;
}

fn inline_should_inline(info: InlineCalleeInfo, pass: i64, loop_depth: i64, call_cnt: i64, small: bool = false, deep: bool = false, site: u8 = 0, hot: u8 = 0, caller_entry: u8 = 0, caller_len: i64 = 0, is_tail: bool = false, caller_has_calls: bool = true, hot_cnt: i64 = 0, top_hot: u8 = 0, top_cnt: i64 = 0) -> bool {
    if !info.eligible { return false; }
    // Protect bare-leaf fast-path wrappers (callers with no non-tail non-leaf calls)
    // from absorbing non-leaf, looping, or large tail callees (which would add callee-saved
    // pushes and stack frames to the fast path), while keeping hot tail-call inlining for
    // callers that already have calls.
    if is_tail && !caller_has_calls && (info.calls > 0 || info.insns_len > 120 || info.has_loop) { return false; }
    // Never inline large multi-call tail callees: a tail call is already a single `jmp`,
    // whereas inlining merges giant slow-path live ranges and spills into the caller's fast path.
    if is_tail && info.calls >= 3 && info.insns_len > 120 { return false; }
    if hot != 0 {
        // Tiny leaf helpers (e.g. text_part, slice_part, getters) inline everywhere at Wasm level.
        if info.insns_len <= 24 && info.calls == 0 { return true; }
        // Callers never executed in training (e.g. JSX, node_modules/package.json resolution, tsconfig)
        // have no PGO signal; fall back to conservative non-PGO inlining rather than starving them.
        if caller_entry == COUNT_ZERO {
            if info.insns_len <= 40 && info.calls == 0 { return true; }
            if info.insns_len <= 32 && info.calls <= 1 && (call_cnt <= 4 || loop_depth > 0) { return true; }
            if info.insns_len <= 60 && info.calls == 0 && (call_cnt <= 4 || loop_depth > 0) { return true; }
            return false;
        }
        if site > COUNT_ZERO && info.insns_len <= 40 && info.calls == 0 { return true; }
        // Tiny getters & bump-allocators whose only calls are dead panic/slow paths (hot_calls == 0)
        // inline cleanly at executed sites, unlocking dominating bit-test folding and eliminating call clobbers.
        if site > COUNT_ZERO && !info.has_loop && info.hot_calls == 0 && info.insns_len <= 72 { return true; }
        if site > COUNT_ZERO && (caller_entry == COUNT_ZERO || (site as i64) + 18 >= (caller_entry as i64)) {
            if !info.has_loop && info.hot_calls == 0 && info.insns_len <= 360 && info.hot_insns <= 200 { return true; }
            if info.calls == 0 && info.insns_len <= 140 && info.hot_insns <= 30 { return true; }
            if !info.has_loop && info.hot_calls <= 1 && info.insns_len <= 48 && info.hot_insns <= 40 { return true; }
        }
        if site > COUNT_ZERO && !info.has_loop && info.calls <= 1 && info.insns_len <= 28 { return true; }
        if site > COUNT_ZERO && info.insns_len <= INLINE_WARM && info.calls <= 2 { return true; }
        if site < hot { return false; }
        // Cold tail calls (< 25% of caller entries) are already zero-overhead jumps (jmp); never bloat hot callers with them!
        if is_tail && caller_entry > COUNT_ZERO && (site as i64) + 12 < (caller_entry as i64) { return false; }
        // Truly cold non-tail sites (< 12.5% of caller entries): allow leaf / zero-hot-call helpers but not large non-leaf slow paths.
        if caller_entry > COUNT_ZERO && (site as i64) + 18 < (caller_entry as i64) {
            return (info.calls == 0 && info.insns_len <= 200) || (!info.has_loop && info.hot_calls == 0 && info.insns_len <= 115);
        }
        // Guard large callers (> 1600 Wasm insns) from absorbing another large non-leaf callee (keeps spills & L1i tight).
        let top_allow = top_hot != 0 && site >= top_hot && info.hot_insns <= 320 && info.hot_insns * top_cnt <= 8000;
        if caller_len > 1600 && info.hot_insns > (if top_allow { 220 } else { 160 }) && (info.hot_calls > 0 || info.has_loop) { return false; }
        // Prevent giant hot callees (e.g. Scanner_Scan/Parser_nextToken) from cloning across many hot sites and thrashing L1I,
        // while allowing non-looping zero-hot-call accessors, thin 1-call wrappers, and very-hot (top_hot) callsites with bounded total footprint.
        let getter_like = !info.has_loop && info.hot_calls == 0 && info.insns_len <= 480 && info.hot_insns <= 220;
        let thin_wrap = !info.has_loop && info.hot_calls <= 1 && info.insns_len <= 420 && info.hot_insns <= 180 && info.hot_insns * hot_cnt <= 3600;
        if !getter_like && !thin_wrap && !top_allow && info.hot_insns > 140 && hot_cnt > 3 && info.hot_insns * hot_cnt > 1400 { return false; }
        return true;
    }
    if deep && info.insns_len <= INLINE_DEEP && info.calls <= 2 { return true; }
    if small {
        return info.insns_len <= 18 && info.calls == 0 && (call_cnt <= 2 || info.insns_len <= 10);
    }
    if pass == 0 {
        if info.insns_len <= 24 && info.calls <= 2 { return true; }
        if info.insns_len <= 36 && info.calls <= 1 && (call_cnt <= 4 || loop_depth > 0) { return true; }
        if info.insns_len <= 95 && info.calls <= 2 && (call_cnt <= 2 || loop_depth > 0) { return true; }
        return false;
    }
    if info.insns_len <= 30 && info.calls <= 2 && (call_cnt <= 4 || loop_depth > 0) { return true; }
    if info.insns_len <= 115 && info.calls <= 1 && (call_cnt <= 2 || loop_depth > 0) { return true; }
    return false;
}

// The lowest level of the calls that make up `share` of executed ones, or 0 without counts.
fn inline_hot_level(m: const wdec::Module&, share: f64 = 0.93) -> u8 {
    if x64_counts.len == 0 { return 0; }
    var sums: f64[256] = [0.0; 256];
    var total = 0.0;
    for b in m.bodies {
        for ip in b.insns_start..b.insns_start + b.insns_len {
            let ins = m.insns[ip];
            if ins.opcode != 0x10 { continue; }
            let n = count_value(ins.aux);
            sums[ins.aux as i64] += n;
            total += n;
        }
    }
    var level: i64 = 255;
    var sum = sums[255];
    while level > COUNT_ONE && sum < total * share { level -= 1; sum += sums[level]; }
    return level as! u8;
}

// Run 2-pass decoded-Wasm small-function inlining into `out`.
// Returns true if any call site was inlined (`out` is populated and ready for codegen).
fn x64_inline_module(m: const wdec::Module&, out: wdec::Module&, cdylib: bool = false, small: bool = false, cloned: bool = false, deep: bool = false) -> bool {
    if m.bodies.len < 2 || m.insns.len == 0 { return false; }
    let imp_n = m.imported_funcs as i64;
    let nb = m.bodies.len;

    // Quick pre-check on immutable `m` so tiny modules with no inline candidates skip cloning!
    var call_counts: i64[>..] = [];
    call_counts.resize(nb, 0);
    for bi in 0..nb {
        let b = m.bodies[bi];
        for ip in b.insns_start..(b.insns_start + b.insns_len) {
            let ins = m.insns[ip];
            if ins.opcode == 0x10 {
                let cbi = (ins.a as i64) - imp_n;
                if cbi >= 0 && cbi < nb && cbi != bi { call_counts[cbi] += 1; }
            }
        }
    }
    var any_cand = false;
    let pre_max: i64 = if deep && x64_counts.len > 0 { INLINE_HOT } else if small { 18 } else { 95 };
    for bi in 0..nb {
        if call_counts[bi] > 0 && m.bodies[bi].insns_len <= pre_max {
            let ci = inline_analyze_callee(m, bi, cdylib, deep);
            if ci.eligible { any_cand = true; break; }
        }
    }
    if !any_cand { return false; }

    if !cloned { inline_clone_module(m, out); }
    let hot = if deep { inline_hot_level(out, 0.93) } else { 0 as u8 };
    let top_hot = if hot != 0 { inline_hot_level(out, 0.75) } else { 0 as u8 };
    var cas_func: i64 = -1;
    var imp_f: i64 = 0;
    for imp in out.imports {
        if imp.kind != wdec::ImportKindTag.Func && imp.kind != wdec::ImportKindTag.ExactFunc { continue; }
        if wdec::mod_slice(out, imp.module_span) == "env" && wdec::mod_slice(out, imp.name_span) == "wt_word_cas" {
            let st = out.subtypes[imp.type_idx];
            if st.len1 == 4 && st.len2 == 1 { cas_func = imp_f; }
            break;
        }
        imp_f += 1;
    }
    let max_mod_growth: i64 = if hot != 0 { m.insns.len * 2 + 4500 } else if m.insns.len > 6000 { (m.insns.len * 3) / 4 } else { 4500 };
    let max_locals: i64 = if deep { 2000 } else { 84 };
    let max_insns: i64 = if deep { 50000 } else { 4800 };
    var total_added: i64 = 0;
    var any_inlined = false;

    var hot_counts: i64[>..] = [];
    hot_counts.resize(nb, 0);
    var top_counts: i64[>..] = [];
    top_counts.resize(nb, 0);
    for pass in 0..(if hot != 0 { 3 } else { 2 }) {
        if total_added >= max_mod_growth { break; }
        for i in 0..nb { call_counts[i] = 0; hot_counts[i] = 0; top_counts[i] = 0; }
        for bi in 0..nb {
            let b = out.bodies[bi];
            for ip in b.insns_start..(b.insns_start + b.insns_len) {
                let ins = out.insns[ip];
                if ins.opcode == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    if cbi >= 0 && cbi < nb && cbi != bi {
                        call_counts[cbi] += 1;
                        if hot != 0 && ins.aux >= hot { hot_counts[cbi] += 1; }
                        if top_hot != 0 && ins.aux >= top_hot { top_counts[cbi] += 1; }
                    }
                }
            }
        }
        var infos: InlineCalleeInfo[>..] = [];
        infos.resize(nb, InlineCalleeInfo {});
        for bi in 0..nb {
            if call_counts[bi] > 0 { infos[bi] = inline_analyze_callee(out, bi, cdylib, deep, cas_func); }
        }
        // Snapshot current body headers so callees read stable pre-pass instructions.
        var snap: wdec::FunctionBodyRec[>..] = [];
        snap.append(out.bodies);
        var pass_changed = false;
        var blk_loop: u8[>..] = [];
        var open_stack: i64[>..] = [];
        var close_at: i32[>..] = [];
        var new_insns: wdec::Instruction[>..] = [];
        var new_locs: wtype::ValType[>..] = [];

        // With PGO counts, visit hottest callers first so max_mod_growth budget goes to hot code.
        var caller_order: i64[>..] = [];
        if hot != 0 {
            var keys: i64[>..] = [];
            for bi in 0..nb {
                let b = snap[bi];
                let ce = count_first(out, b.insns_start, b.insns_start + b.insns_len) as i64;
                keys.push(((255 - ce) << 32) | bi);
            }
            keys.sort();
            for k in keys { caller_order.push(k & 0xFFFFFFFF); }
        } else {
            for bi in 0..nb { caller_order.push(bi); }
        }

        for bi in caller_order {
            if total_added >= max_mod_growth { break; }
            let caller = snap[bi];
            let caller_ty = out.subtypes[out.functions[bi]];
            let caller_nparams = caller_ty.len1;
            let orig_total_locs = caller_nparams + caller.locals_len;
            if orig_total_locs >= max_locals - 4 || caller.insns_len >= max_insns - 300 { continue; }
            // Preserve callers matched by sparse equality-filtered loop narrowing (e.g. graph_bfs).
            if cdylib {
                var sp = SparsePlanSet {};
                sparse_analyze_func(out, bi, sp);
                if sp.plans.len > 0 { continue; }
            }

            let caller_entry = if hot != 0 { count_first(out, caller.insns_start, caller.insns_start + caller.insns_len) } else { 0 as u8 };
            let max_added: i64 = if hot != 0 { 3000 + caller.insns_len } else if deep { max(640, caller.insns_len) } else { 640 };

            let c_start = caller.insns_start;
            let c_end = c_start + caller.insns_len;
            var ret_loc: i64 = -1;
            var ep_pos = c_end - 1;
            if caller_ty.len2 == 1 && caller.insns_len >= 3 && out.insns[c_end - 1].opcode == 0x0B && out.insns[c_end - 2].opcode == 0x20 {
                ret_loc = out.insns[c_end - 2].a as i64;
                ep_pos = c_end - 2;
            }
            var lo_ep = ep_pos;
            while lo_ep > c_start && out.insns[lo_ep - 1].opcode == 0x0B { lo_ep -= 1; }
            close_at.clear();
            close_at.resize(caller.insns_len, -1);
            open_stack.clear();
            for ip in c_start..c_end {
                let op = out.insns[ip].opcode;
                if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F { open_stack.push(ip); }
                else if op == 0x0B && open_stack.len > 0 { close_at[open_stack.pop() - c_start] = ip as! i32; }
            }

            var caller_has_calls = false;
            open_stack.clear();
            for ip in c_start..c_end {
                let ins = out.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x03 || op == 0x04 || op == 0x1F { open_stack.push(ip); }
                else if op == 0x0B { if open_stack.len > 0 { open_stack.pop(); } }
                else if op == 0x11 || op == 0x40 || op == 0xFC0A || op == 0xFC0B {
                    caller_has_calls = true; break;
                } else if op == 0x10 && !inline_is_tail_site(out, ip, c_start, c_end, ret_loc, lo_ep, ep_pos, open_stack, close_at) {
                    let fi = ins.a as i64;
                    if fi == cas_func { continue; }
                    if ip + 1 < c_end && out.insns[ip + 1].opcode == 0x00 { continue; }
                    let cbi = fi - imp_n;
                    if cbi < 0 || cbi >= nb || cbi == bi || !infos[cbi].eligible || infos[cbi].hot_calls > 0 || infos[cbi].insns_len > 120 {
                        caller_has_calls = true; break;
                    }
                }
            }

            // Check whether this caller has any call site we want to inline.
            var will_inline = false;
            var ld_scan: i64 = 0;
            blk_loop.clear();
            open_stack.clear();
            for ip in c_start..c_end {
                let ins = out.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x04 || op == 0x1F { blk_loop.push(0); open_stack.push(ip); }
                else if op == 0x03 { blk_loop.push(1); ld_scan += 1; open_stack.push(ip); }
                else if op == 0x0B {
                    if blk_loop.len > 0 && blk_loop.pop() != 0 { ld_scan -= 1; }
                    if open_stack.len > 0 { open_stack.pop(); }
                } else if op == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    if cbi >= 0 && cbi < nb && cbi != bi
                        && inline_should_inline(infos[cbi], pass, ld_scan, call_counts[cbi], small, deep, ins.aux, hot, caller_entry, caller.insns_len, inline_is_tail_site(out, ip, c_start, c_end, ret_loc, lo_ep, ep_pos, open_stack, close_at), caller_has_calls, hot_counts[cbi], top_hot, top_counts[cbi]) {
                        will_inline = true;
                        break;
                    }
                }
            }
            if !will_inline { continue; }

            new_insns.clear();
            new_locs.clear();
            for l in 0..caller.locals_len {
                new_locs.push(out.local_types[caller.locals_start + l]);
            }
            var cur_nest: i64 = 1;
            var loop_depth: i64 = 0;
            blk_loop.clear();
            open_stack.clear();
            var added_insns: i64 = 0;
            var new_max_nest = caller.maximum_nesting;
            var new_stack_peak = caller.stack_peak;
            var new_restore = caller.needs_stack_restore;
            var inlined_here = false;

            for ip in c_start..c_end {
                let ins = out.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x04 || op == 0x1F {
                    cur_nest += 1;
                    blk_loop.push(0);
                    open_stack.push(ip);
                    new_insns.push(ins);
                } else if op == 0x03 {
                    cur_nest += 1;
                    loop_depth += 1;
                    blk_loop.push(1);
                    open_stack.push(ip);
                    new_insns.push(ins);
                } else if op == 0x0B {
                    if blk_loop.len > 0 {
                        cur_nest -= 1;
                        if blk_loop.pop() != 0 { loop_depth -= 1; }
                    }
                    if open_stack.len > 0 { open_stack.pop(); }
                    new_insns.push(ins);
                } else if op == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    var do_it = false;
                    if cbi >= 0 && cbi < nb && cbi != bi {
                        let ci = infos[cbi];
                        if inline_should_inline(ci, pass, loop_depth, call_counts[cbi], small, deep, ins.aux, hot, caller_entry, caller.insns_len + added_insns, inline_is_tail_site(out, ip, c_start, c_end, ret_loc, lo_ep, ep_pos, open_stack, close_at), caller_has_calls, hot_counts[cbi], top_hot, top_counts[cbi])
                            && caller_nparams + new_locs.len + ci.total_locs <= max_locals
                            && added_insns + ci.insns_len <= max_added
                            && caller.insns_len + added_insns + ci.insns_len <= max_insns
                            && total_added + added_insns + ci.insns_len <= max_mod_growth {
                            do_it = true;
                        }
                    }
                    if !do_it {
                        new_insns.push(ins);
                        continue;
                    }
                    let callee = snap[cbi];
                    let ci = infos[cbi];
                    let cty = out.subtypes[out.functions[cbi]];
                    let base_loc = caller_nparams + new_locs.len;
                    for p in 0..cty.len1 { new_locs.push(out.val_types[cty.start1 + p]); }
                    for l in 0..callee.locals_len { new_locs.push(out.local_types[callee.locals_start + l]); }
                    let before_len = new_insns.len;
                    // Interleave pure 1-insn argument pushes with param local.sets so v128 copies stay adjacent for SROA.
                    var paired = cty.len1 > 1 && new_insns.len >= cty.len1;
                    if paired {
                        for p in 0..cty.len1 {
                            if !inline_is_pure_push(new_insns[new_insns.len - cty.len1 + p].opcode) {
                                paired = false;
                                break;
                            }
                        }
                    }
                    if paired {
                        var arg_ins: wdec::Instruction[>..] = [];
                        let arg_start = new_insns.len - cty.len1;
                        for p in 0..cty.len1 { arg_ins.push(new_insns[arg_start + p]); }
                        new_insns.resize(arg_start, wdec::Instruction {});
                        for p in 0..cty.len1 {
                            new_insns.push(arg_ins[p]);
                            new_insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: (base_loc + p) as u32, .. });
                        }
                    } else {
                        var p = cty.len1 - 1;
                        while p >= 0 {
                            new_insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: (base_loc + p) as u32, .. });
                            p -= 1;
                        }
                    }
                    // Zero-initialize any callee declared locals that may be read before write.
                    for l in 0..callee.locals_len {
                        if l >= 64 || (ci.zero_mask >> (l as u32) & 1) != 0 {
                            new_insns.push(inline_zero_insn(out.local_types[callee.locals_start + l]));
                            new_insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: (base_loc + cty.len1 + l) as u32, .. });
                        }
                    }
                    if ci.need_wrap {
                        new_insns.push(wdec::Instruction { opcode: 0x02, imm_kind: wdec::IMM_BLOCK, u64_val: if cty.len2 > 1 { inline_result_block(out, cty) as! u64 } else { ci.block_bt }, .. });
                    }
                    var cdepth: i64 = 0;
                    let cend = callee.insns_start + callee.insns_len - 1;
                    for cip in callee.insns_start..cend {
                        var cins = out.insns[cip];
                        let cop = cins.opcode;
                        if hot != 0 && count_takes(cop) { count_scale(cins, ci.entered, count_of(ins)); }
                        if cop == 0x02 || cop == 0x03 || cop == 0x04 {
                            cdepth += 1;
                            new_insns.push(cins);
                        } else if cop == 0x0B {
                            cdepth -= 1;
                            new_insns.push(cins);
                        } else if cop == 0x20 || cop == 0x21 || cop == 0x22 {
                            cins.a += base_loc as u32;
                            new_insns.push(cins);
                        } else if cop == 0x0F {
                            new_insns.push(wdec::Instruction { opcode: 0x0C, imm_kind: wdec::IMM_INDEX, a: cdepth as u32, .. });
                        } else {
                            new_insns.push(cins);
                        }
                    }
                    if ci.need_wrap {
                        new_insns.push(wdec::Instruction { opcode: 0x0B, imm_kind: wdec::IMM_NONE, .. });
                    }
                    let delta = (new_insns.len - before_len) - 1;
                    added_insns += delta;
                    let cand_nest = cur_nest + (if ci.need_wrap { 1 } else { 0 }) + callee.maximum_nesting;
                    if cand_nest > new_max_nest { new_max_nest = cand_nest; }
                    new_stack_peak += callee.stack_peak + cty.len1 + 2;
                    if callee.needs_stack_restore || ci.need_wrap {
                        new_restore = true;
                    }
                    inlined_here = true;
                } else {
                    new_insns.push(ins);
                }
            }

            if inlined_here {
                let ns = out.insns.len;
                out.insns.append(new_insns);
                let ls = out.local_types.len;
                out.local_types.append(new_locs);
                out.bodies[bi].insns_start = ns;
                out.bodies[bi].insns_len = new_insns.len;
                out.bodies[bi].locals_start = ls;
                out.bodies[bi].locals_len = new_locs.len;
                out.bodies[bi].maximum_nesting = new_max_nest;
                out.bodies[bi].stack_peak = new_stack_peak;
                out.bodies[bi].needs_stack_restore = new_restore && fold_restore_needed(out, bi);
                total_added += added_insns;
                pass_changed = true;
                any_inlined = true;
            }
        }
        if !pass_changed { break; }
    }
    return any_inlined;
}

// The i64x2.splat that starts `pointer splat length replace_lane 1` before the
// local.set at `at`, or -1.
fn scalarize_view_start(m: const wdec::Module&, start: i64, at: i64, vectors: const bool[:]) -> i64 {
    if at - 1 < start || m.insns[at - 1].opcode != 0xFD1E || m.insns[at - 1].a != 1 { return -1; }
    var count: i64 = 1;
    var ip = at - 2;
    while ip > max(start, at - 60) {
        let op = m.insns[ip].opcode;
        if tidy_pure_push(op) { count -= 1; }
        else if op == 0x21 || op == 0x22 {
            if vectors[m.insns[ip].a] { return -1; }
            if op == 0x21 { count += 1; }
        } else if tidy_pure_binary(op) { count += 1; }
        else if !tidy_pure_unary(op, true) { return -1; }
        ip -= 1;
        if count == 0 { return if m.insns[ip].opcode == 0xFD12 { ip } else { -1 }; }
    }
    return -1;
}

// Per-body Wasm IR optimization:
// 1. i64x2 (v128) slice scalarization (SROA) for declared v128 locals used purely as (i64, i64) pairs.
// 2. Depth-0 single-def constant scalar local propagation.
fn x64_scalarize_body(m: wdec::Module&, bi: i64, do_const_prop: bool = true) -> bool {
    let body = m.bodies[bi];
    if body.insns_len < 4 || body.insns_len > 200000 { return false; }
    let ty = m.subtypes[m.functions[bi]];
    let nparams = ty.len1;
    let total_locs = nparams + body.locals_len;
    if total_locs > 8192 { return false; }

    let start = body.insns_start;
    let end = start + body.insns_len;
    var has_v128_loc = false;
    for l in 0..nparams {
        if m.val_types[ty.start1 + l].kind == wtype::ValKind.V128 { has_v128_loc = true; break; }
    }
    if !has_v128_loc {
        for l in 0..body.locals_len {
            if m.local_types[body.locals_start + l].kind == wtype::ValKind.V128 { has_v128_loc = true; break; }
        }
    }
    if !has_v128_loc && !do_const_prop { return false; }

    var any_changed = false;

    // --- Pass A: i64x2 slice scalarization (including read-only v128 params & multi-extract locals) ---
    if has_v128_loc {
        var is_v128: bool[>..] = []; is_v128.resize(total_locs, false);
        var elig: bool[>..] = []; elig.resize(total_locs, false);
        for l in 0..nparams {
            if m.val_types[ty.start1 + l].kind == wtype::ValKind.V128 {
                is_v128[l] = true;
                elig[l] = true;
            }
        }
        for l in 0..body.locals_len {
            if m.local_types[body.locals_start + l].kind == wtype::ValKind.V128 {
                is_v128[nparams + l] = true;
                elig[nparams + l] = true;
            }
        }
        var extract_cnt: i32[>..] = []; extract_cnt.resize(total_locs, 0);
        var copy_cnt: i32[>..] = []; copy_cnt.resize(total_locs, 0);
        var has_generic_def: bool[>..] = []; has_generic_def.resize(total_locs, false);
        let nins = body.insns_len;
        var def_rels: i32[>..] = [];
        var def_kinds: u8[>..] = [];
        var def_lanes: i8[>..] = []; // the lane that a local.tee also reads, or -1
        var def_starts: i32[>..] = []; // where a view of kind 7 or 9 starts
        var copy_src: i32[>..] = [];
        var copy_dst: i32[>..] = [];

        var ip = start;
        while ip < end {
            let op = m.insns[ip].opcode;
            if op > 0x22 {
                ip += 1;
                continue;
            }
            if op < 0x20 {
                if op == 0x1F { return false; }
                ip += 1;
                continue;
            }
            let loc_a = m.insns[ip].a;
            if (loc_a as i64) >= total_locs || !is_v128[loc_a] {
                ip += 1;
                continue;
            }
            let lid = loc_a as i64;
            let rel = ip - start;
            var lane: i8 = -1;
            if op == 0x22 && ip + 1 < end && m.insns[ip + 1].opcode == 0xFD1D && m.insns[ip + 1].a <= 1 {
                lane = m.insns[ip + 1].a as! i8;
                extract_cnt[lid] += 1;
            }
            if op == 0x22 && lane < 0 {
                elig[lid] = false;
            } else if op == 0x20 {
                if ip + 1 < end {
                    let n1op = m.insns[ip + 1].opcode;
                    if n1op == 0xFD1D {
                        let n1a = m.insns[ip + 1].a;
                        if n1a == 0 || n1a == 1 { extract_cnt[lid] += 1; }
                        else { elig[lid] = false; }
                    } else if n1op == 0x1A {
                    } else if n1op == 0x21 {
                        let n1a = m.insns[ip + 1].a;
                        if (n1a as i64) < total_locs && is_v128[n1a] && (n1a as i64) >= nparams {
                            copy_cnt[lid] += 1;
                            copy_src.push(lid as i32);
                            copy_dst.push(n1a as i32);
                        } else {
                            elig[lid] = false;
                        }
                    } else {
                        elig[lid] = false;
                    }
                } else {
                    elig[lid] = false;
                }
            } else {
                let first = scalarize_view_start(m, start, ip, is_v128);
                if lid < nparams {
                    elig[lid] = false;
                } else if rel >= 1 && m.insns[ip - 1].opcode == 0xFD0C {
                    def_rels.push(rel as! i32);
                    def_kinds.push(1);
                } else if rel >= 1 && m.insns[ip - 1].opcode == 0x20
                    && is_v128[m.insns[ip - 1].a] {
                    def_rels.push(rel as! i32);
                    def_kinds.push(2);
                    copy_src.push(m.insns[ip - 1].a as i32);
                    copy_dst.push(lid as i32);
                } else if rel >= 5 && m.insns[ip - 5].opcode == 0xFD0C
                    && m.insns[ip - 3].opcode == 0xFD1E && m.insns[ip - 1].opcode == 0xFD1E
                    && ((m.insns[ip - 3].a == 0 && m.insns[ip - 1].a == 1) || (m.insns[ip - 3].a == 1 && m.insns[ip - 1].a == 0))
                    && (m.insns[ip - 4].opcode == 0x42 || m.insns[ip - 4].opcode == 0x20)
                    && (m.insns[ip - 2].opcode == 0x42 || m.insns[ip - 2].opcode == 0x20) {
                    def_rels.push(rel as! i32);
                    def_kinds.push(if m.insns[ip - 3].a == 0 { 3 } else { 4 });
                } else if rel >= 3 && m.insns[ip - 3].opcode == 0xFD12
                    && m.insns[ip - 1].opcode == 0xFD1E && m.insns[ip - 1].a == 1
                    && (m.insns[ip - 2].opcode == 0x42 || m.insns[ip - 2].opcode == 0x20) {
                    def_rels.push(rel as! i32);
                    def_kinds.push(5);
                } else if first >= 0 {
                    // Two edits: one where the view starts, one where it ends.
                    var reads = false;
                    for k in first..ip { if m.insns[k].opcode == 0x20 && m.insns[k].a == loc_a { reads = true; } }
                    def_rels.push(rel as! i32); def_kinds.push(if reads { 9 } else { 7 }); def_lanes.push(-1); def_starts.push((first - start) as! i32);
                    def_rels.push(rel as! i32); def_kinds.push(if reads { 10 } else { 8 });
                } else {
                    def_rels.push(rel as! i32);
                    def_kinds.push(6);
                    has_generic_def[lid] = true;
                }
                if def_rels.len > def_lanes.len { def_lanes.push(lane); def_starts.push(-1); }
            }
            ip += 1;
        }
        // Only scalarize read-only v128 params with a copy or >= 2 extracts, and generic-def locals with >= 2 extracts or copies.
        for i in 0..nparams {
            if elig[i] && copy_cnt[i] == 0 && extract_cnt[i] < 2 { elig[i] = false; }
        }
        for i in nparams..total_locs {
            if elig[i] && has_generic_def[i] && extract_cnt[i] + copy_cnt[i] < 2 { elig[i] = false; }
        }
        if copy_src.len > 0 {
            var prop = true;
            while prop {
                prop = false;
                for k in 0..copy_src.len {
                    let s = copy_src[k] as i64;
                    let d = copy_dst[k] as i64;
                    if elig[s] && !elig[d] { elig[s] = false; prop = true; }
                    else if !elig[s] && elig[d] { elig[d] = false; prop = true; }
                }
            }
        }
        var n_sroa: i64 = 0;
        for i in 0..total_locs {
            if elig[i] { n_sroa += 1; }
        }
        if n_sroa > 0 && total_locs + n_sroa * 2 <= 10000 {
            var map_lo: i32[>..] = []; map_lo.resize(total_locs, -1);
            var map_hi: i32[>..] = []; map_hi.resize(total_locs, -1);
            var next_loc = total_locs as i32;
            for i in 0..total_locs {
                if elig[i] {
                    map_lo[i] = next_loc;
                    map_hi[i] = next_loc + 1;
                    next_loc += 2;
                }
            }
            let new_loc_start = m.local_types.len;
            for l in 0..body.locals_len {
                m.local_types.push(m.local_types[body.locals_start + l]);
            }
            for _ in 0..(n_sroa * 2) {
                m.local_types.push(wtype::vt_i64());
            }
            var sk_pos: i32[>..] = [];
            var sk_kind: u8[>..] = [];
            var sk_lane: i8[>..] = [];
            var sk_local: i32[>..] = [];
            for di in 0..def_rels.len {
                let r = def_rels[di] as i64;
                let dk = def_kinds[di];
                let lid = m.insns[start + r].a as i64;
                if !elig[lid] { continue; }
                let sp = if dk == 1 || dk == 2 { r - 1 }
                    else if dk == 3 || dk == 4 { r - 5 }
                    else if dk == 5 { r - 3 }
                    else if dk == 7 || dk == 9 { def_starts[di] as i64 }
                    else if dk == 8 || dk == 10 { r - 1 }
                    else { r };
                sk_pos.push(sp as! i32);
                sk_kind.push(dk);
                sk_lane.push(def_lanes[di]);
                sk_local.push(lid as! i32);
            }
            let new_ins_start = m.insns.len;
            // Unpack scalarized read-only v128 params once at function entry.
            for i in 0..nparams {
                if elig[i] {
                    m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: i as u32, .. });
                    m.insns.push(wdec::Instruction { opcode: 0xFD1D, imm_kind: wdec::IMM_INDEX, a: 0, .. });
                    m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[i] as u32, .. });
                    m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: i as u32, .. });
                    m.insns.push(wdec::Instruction { opcode: 0xFD1D, imm_kind: wdec::IMM_INDEX, a: 1, .. });
                    m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[i] as u32, .. });
                }
            }
            var ski: i64 = 0;
            let nsk = sk_pos.len;
            var next_sk: i64 = if nsk > 0 { sk_pos[0] as i64 } else { nins };
            var rel: i64 = 0;
            while rel < nins {
                if rel == next_sk {
                    let sk = sk_kind[ski];
                    let lane = sk_lane[ski];
                    let view = sk_local[ski] as i64;
                    ski += 1;
                    let span: i64 = if sk == 6 || sk == 7 || sk == 9 { 1 } else if sk <= 2 || sk == 8 || sk == 10 { 2 } else if sk == 5 { 4 } else { 6 };
                    next_sk = if ski < nsk { sk_pos[ski] as i64 } else { nins };
                    if sk == 6 {
                        let lid = m.insns[start + rel].a as i64;
                        m.insns.push(wdec::Instruction { opcode: 0x22, imm_kind: wdec::IMM_INDEX, a: lid as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0xFD1D, imm_kind: wdec::IMM_INDEX, a: 0, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[lid] as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: lid as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0xFD1D, imm_kind: wdec::IMM_INDEX, a: 1, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[lid] as u32, .. });
                    }
                    if sk == 1 {
                        let c = m.insns[start + rel];
                        let lid = m.insns[start + rel + 1].a as i64;
                        m.insns.push(wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: c.u64_val, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[lid] as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: c.u64_val2, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[lid] as u32, .. });
                    }
                    if sk == 2 {
                        let s = m.insns[start + rel].a as i64;
                        let d = m.insns[start + rel + 1].a as i64;
                        m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: map_lo[s] as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[d] as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: map_hi[s] as u32, .. });
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[d] as u32, .. });
                    }
                    if sk == 3 || sk == 4 {
                        let v_first = m.insns[start + rel + 1];
                        let v_second = m.insns[start + rel + 3];
                        let lid = m.insns[start + rel + 5].a as i64;
                        let lo_v = if sk == 3 { v_first } else { v_second };
                        let hi_v = if sk == 3 { v_second } else { v_first };
                        m.insns.push(lo_v);
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[lid] as u32, .. });
                        m.insns.push(hi_v);
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[lid] as u32, .. });
                    }
                    if sk == 5 {
                        let v1 = m.insns[start + rel + 1];
                        let lid = m.insns[start + rel + 3].a as i64;
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[lid] as u32, .. });
                        m.insns.push(v1);
                        m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[lid] as u32, .. });
                    }
                    // The pointer waits on the stack when the length reads the old view.
                    if sk == 8 || sk == 10 { m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_hi[view] as u32, .. }); }
                    if sk == 7 || sk == 10 { m.insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: map_lo[view] as u32, .. }); }
                    rel += span;
                    if lane >= 0 {
                        // The local.tee left the view for the extract that follows.
                        m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: (if lane == 0 { map_lo[view] } else { map_hi[view] }) as! u32, .. });
                        rel += 1;
                    }
                    continue;
                }
                if m.insns[start + rel].opcode == 0x20 {
                    let lid = m.insns[start + rel].a as i64;
                    if lid < total_locs && elig[lid] {
                        let n1 = m.insns[start + rel + 1];
                        if n1.opcode == 0xFD1D {
                            let mapped = if n1.a == 0 { map_lo[lid] } else { map_hi[lid] };
                            m.insns.push(wdec::Instruction { opcode: 0x20, imm_kind: wdec::IMM_INDEX, a: mapped as u32, .. });
                            rel += 2;
                            continue;
                        }
                        if n1.opcode == 0x1A {
                            rel += 2;
                            continue;
                        }
                    }
                }
                m.insns.push(m.insns[start + rel]);
                rel += 1;
            }
            m.bodies[bi].locals_start = new_loc_start;
            m.bodies[bi].locals_len = (next_loc as i64) - nparams;
            m.bodies[bi].insns_start = new_ins_start;
            m.bodies[bi].insns_len = m.insns.len - new_ins_start;
            any_changed = true;
        }
    }

    // --- Pass B: Single-def depth-0 constant scalar local propagation ---
    if !do_const_prop { return any_changed; }
    let b2 = m.bodies[bi];
    let s2 = b2.insns_start;
    let e2 = s2 + b2.insns_len;
    let tloc2 = nparams + b2.locals_len;
    if tloc2 <= 640 {
        var def_cnt: i32[>..] = [];
        var def_ip: i64[>..] = [];
        var def_op: u16[>..] = [];
        var def_a: u32[>..] = [];
        var def_u64: u64[>..] = [];
        var read_before: bool[>..] = [];
        def_cnt.resize(tloc2, 0);
        def_ip.resize(tloc2, -1);
        def_op.resize(tloc2, 0);
        def_a.resize(tloc2, 0);
        def_u64.resize(tloc2, 0);
        read_before.resize(tloc2, false);
        var depth: i64 = 0;
        var seen_branch = false;
        for ip in s2..e2 {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x03 || op == 0x04 { depth += 1; seen_branch = true; }
            else if op == 0x05 { seen_branch = true; }
            else if op == 0x0B { if depth > 0 { depth -= 1; } }
            else if op == 0x0C || op == 0x0D || op == 0x0E || op == 0x0F { seen_branch = true; }
            else if op == 0x20 {
                let lid = ins.a as i64;
                if lid >= nparams && lid < tloc2 && def_cnt[lid] == 0 {
                    read_before[lid] = true;
                }
            } else if op == 0x21 || op == 0x22 {
                let lid = ins.a as i64;
                if lid >= nparams && lid < tloc2 {
                    def_cnt[lid] += 1;
                    if def_cnt[lid] == 1 && op == 0x21 && depth == 0 && !seen_branch && ip > s2 {
                        let prev = m.insns[ip - 1];
                        let small_i64 = prev.opcode == 0x42
                            && (prev.u64_val as! i64) >= -2147483648
                            && (prev.u64_val as! i64) <= 2147483647;
                        if prev.opcode == 0x41 || small_i64 {
                            def_ip[lid] = ip;
                            def_op[lid] = prev.opcode;
                            def_a[lid] = prev.a;
                            def_u64[lid] = prev.u64_val;
                        }
                    }
                }
            }
        }
        var any_const = false;
        for lid in nparams..tloc2 {
            if def_cnt[lid] == 1 && !read_before[lid] && def_ip[lid] >= 0 {
                any_const = true;
                break;
            }
        }
        if any_const {
            for ip in s2..e2 {
                let ins = m.insns[ip];
                if ins.opcode == 0x20 {
                    let lid = ins.a as i64;
                    if lid >= nparams && lid < tloc2 && def_cnt[lid] == 1 && !read_before[lid]
                        && def_ip[lid] >= 0 && ip > def_ip[lid] {
                        if def_op[lid] == 0x41 {
                            m.insns[ip] = wdec::Instruction { opcode: 0x41, imm_kind: wdec::IMM_I32, a: def_a[lid], .. };
                        } else {
                            m.insns[ip] = wdec::Instruction { opcode: 0x42, imm_kind: wdec::IMM_I64, u64_val: def_u64[lid], .. };
                        }
                        any_changed = true;
                    }
                }
            }
        }
    }

    // --- Pass C: Intra-basic-block scalar local copy propagation ---
    // Forwards `local.get src; local.set/tee dst` chains within straight-line blocks
    // (skipping non-returning cold-trap `if`s), letting downstream liveness eliminate
    // dead slice/arg copy temps and keep hot loop accumulators in registers.
    if tloc2 <= 640 {
        var lkind: u8[>..] = [];
        lkind.resize(tloc2, 0);
        for l in 0..nparams {
            match m.val_types[ty.start1 + l].kind {
                I32 => { lkind[l] = 1; },
                I64 => { lkind[l] = 2; },
                F32 => { lkind[l] = 3; },
                F64 => { lkind[l] = 4; },
                _ => {},
            }
        }
        for l in 0..b2.locals_len {
            match m.local_types[b2.locals_start + l].kind {
                I32 => { lkind[nparams + l] = 1; },
                I64 => { lkind[nparams + l] = 2; },
                F32 => { lkind[nparams + l] = 3; },
                F64 => { lkind[nparams + l] = 4; },
                _ => {},
            }
        }
        var alias: i32[>..] = [];
        alias.resize(tloc2, -1);
        var active: i32[>..] = [];
        var prev_src: i32 = -1;
        var ip = s2;
        while ip < e2 {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x01 {
                ip += 1;
                continue;
            }
            if op == 0x20 {
                let lid = ins.a as i64;
                if lid < tloc2 && lkind[lid] != 0 {
                    let root = if alias[lid] >= 0 { alias[lid] } else { lid as i32 };
                    if root != (lid as i32) {
                        m.insns[ip].a = root as u32;
                        any_changed = true;
                    }
                    prev_src = root;
                } else {
                    prev_src = -1;
                }
                ip += 1;
                continue;
            }
            if op == 0x21 || op == 0x22 {
                let dst = ins.a as i64;
                let src = prev_src;
                if dst < tloc2 {
                    if !(src == (dst as i32) && lkind[dst] != 0) {
                        if alias[dst] >= 0 { alias[dst] = -1; }
                        var k: i64 = 0;
                        while k < active.len {
                            let al = active[k] as i64;
                            if alias[al] < 0 || alias[al] == (dst as i32) {
                                alias[al] = -1;
                                active[k] = active[active.len - 1];
                                let _ = active.pop();
                            } else {
                                k += 1;
                            }
                        }
                        if src >= 0 && lkind[dst] != 0 && lkind[src] == lkind[dst]
                            && src != (dst as i32) && alias[src] < 0 {
                            alias[dst] = src;
                            active.push(dst as i32);
                        }
                    }
                }
                if op == 0x22 && dst < tloc2 && lkind[dst] != 0 {
                    prev_src = if alias[dst] >= 0 { alias[dst] } else { dst as i32 };
                } else {
                    prev_src = -1;
                }
                ip += 1;
                continue;
            }
            // Entering `block` (0x02) has no incoming branch edge; keep aliases, reset prev_src.
            if op == 0x02 {
                prev_src = -1;
                ip += 1;
                continue;
            }
            // Pure non-returning cold-trap `if(void)` never reads/writes locals or merges back.
            if op == 0x04 && ins.imm_kind == wdec::IMM_BLOCK && (ins.u64_val as! i64) == -64 {
                if ip + 2 < e2 && m.insns[ip + 1].opcode == 0x00 && m.insns[ip + 2].opcode == 0x0B {
                    prev_src = -1;
                    ip += 3;
                    continue;
                }
                if ip + 3 < e2 && m.insns[ip + 1].opcode == 0x10 && m.insns[ip + 2].opcode == 0x00 && m.insns[ip + 3].opcode == 0x0B {
                    prev_src = -1;
                    ip += 4;
                    continue;
                }
                if ip + 4 < e2 && m.insns[ip + 1].opcode == 0x41 && m.insns[ip + 2].opcode == 0x10
                    && m.insns[ip + 3].opcode == 0x00 && m.insns[ip + 4].opcode == 0x0B {
                    prev_src = -1;
                    ip += 5;
                    continue;
                }
            }
            if op == 0x00 || op == 0x03 || op == 0x04 || op == 0x05
                || op == 0x08 || op == 0x0A || op == 0x0B || op == 0x0C || op == 0x0D
                || op == 0x0E || op == 0x0F || op == 0x12 || op == 0x13 || op == 0x15
                || op == 0x1F || op == 0xD5 || op == 0xD6
                || (op >= 0xE0 && op <= 0xE6) || (op >= 0xFB18 && op <= 0xFB26) {
                for al in active { alias[al] = -1; }
                active.clear();
            }
            prev_src = -1;
            ip += 1;
        }
    }
    return any_changed;
}

// Programs up to this many Wasm bytes compile in milliseconds, so every body
// gets all passes. In larger ones only bodies that are likely to be hot do.
const X64_DEEP_BYTES: i64 = 262144;

// Unpack the views of a body and simplify what that shows.
// `lean` leaves out what the optimizing generator does itself.
fn x64_simplify_body(m: wdec::Module&, bi: i64, loads: bool, deep: bool, fold: FoldState&, plan: u8[>..]&, dead: bool[>..]&, out: wdec::Instruction[>..]&, lean: bool = false) -> bool {
    let changed = x64_simplify_steps(m, bi, loads, deep, fold, plan, dead, out, lean);
    // Removed checks were often the only branches that left values behind.
    if changed && m.bodies[bi].needs_stack_restore && !fold_restore_needed(m, bi) { m.bodies[bi].needs_stack_restore = false; }
    return changed;
}

fn x64_simplify_steps(m: wdec::Module&, bi: i64, loads: bool, deep: bool, fold: FoldState&, plan: u8[>..]&, dead: bool[>..]&, out: wdec::Instruction[>..]&, lean: bool) -> bool {
    var changed = x64_scalarize_body(m, bi);
    let body = m.bodies[bi];
    if !deep && body.insns_len > 1500 { return changed; }
    var loops = false;
    for ip in body.insns_start..body.insns_start + body.insns_len {
        let op = m.insns[ip].opcode;
        if !fold_supports(op) { return changed; }
        if op != 0x03 { continue; }
        loops = true;
        if x64_is_crc32_loop(m, bi, ip) { return changed; }
    }
    if (!deep || lean) && !loops && body.insns_len > 200 { return changed; }
    // The values of split vectors go through locals that would hide the bounds of a loop.
    if lean && loops && changed && tidy_body(m, bi, loads, plan, dead, out) {}
    if x64_fold_body(m, bi, fold) { changed = true; }
    if deep && !lean && tidy_body(m, bi, loads, plan, dead, out) { changed = true; }
    if loops && m.memories.len > 0 && x64_range_body(m, bi, fold, out) {
        changed = true;
        if lean { return true; }
        let _ = x64_fold_body(m, bi, fold);
        let _ = tidy_body(m, bi, loads, plan, dead, out);
    }
    return changed;
}

fn x64_has_vector_locals(m: const wdec::Module&, bi: i64) -> bool {
    let b = m.bodies[bi];
    for l in 0..b.locals_len {
        if m.local_types[b.locals_start + l].kind == wtype::ValKind.V128 { return true; }
    }
    return false;
}

// Loop recognition in libraries expects scalar code as the producer wrote it,
// so clean up only functions that already use vectors.
fn x64_library_body(m: wdec::Module&, bi: i64, loads: bool, deep: bool, fold: FoldState&, values: TidyValues&, plan: u8[>..]&, dead: bool[>..]&, out: wdec::Instruction[>..]&) -> bool {
    var changed = x64_scalarize_body(m, bi);
    if deep && x64_has_vector_locals(m, bi) {
        if tidy_body(m, bi, loads, plan, dead, out) { changed = true; }
        if tidy_values(m, bi, loads, values, out) { changed = true; }
        if tidy_body(m, bi, loads, plan, dead, out) { changed = true; }
        if x64_simplify_body(m, bi, loads, true, fold, plan, dead, out) { changed = true; }
    }
    if x64_lane_body(m, bi) { changed = true; }
    return changed;
}

// Optimize a decoded module before codegen (inlining + v128 slice SROA + const local prop).
// `vectors` cleans up functions of x64 libraries that use vectors.
// Returns true if `dst` was populated with optimized bodies; false if `src` can be used directly.
fn x64_optimize_module(src: const wdec::Module&, dst: wdec::Module&, cdylib: bool, small: bool, tidy: bool = false, loads: bool = false, vectors: bool = false, lean: bool = false) -> bool {
    if src.bodies.len == 0 || src.insns.len == 0 || src.saw_gc_op || src.saw_cont_op {
        return false;
    }
    var cloned = false;
    var changed = false;
    // The cleanup rewrites whole bodies. Leave libraries and size builds alone.
    if tidy {
        inline_clone_module(src, dst);
        if x64_counts.len > 0 { apply_counts(dst); }
        changed = x64_counts.len > 0; // the source has no counts
        if x64_tidy_module(dst, loads) { changed = true; }
        if x64_inline_module(dst, dst, cdylib, small, true, x64_optimize) { changed = true; }
        cloned = true;
        if !lean {
            if x64_tidy_module(dst, loads) { changed = true; }
            if x64_value_module(dst, loads) { changed = true; }
            if x64_tidy_module(dst, loads) { changed = true; }
        }
    } else if x64_counts.len > 0 && !small {
        inline_clone_module(src, dst);
        apply_counts(dst);
        let _ = x64_inline_module(dst, dst, cdylib, small, true, true);
        cloned = true;
        changed = true; // the source has no counts
    } else if x64_inline_module(src, dst, cdylib, small) {
        cloned = true;
        changed = true;
    }
    var has_v128_or_const = false;
    if !cloned {
        for bi in 0..src.bodies.len {
            if x64_has_vector_locals(src, bi) { has_v128_or_const = true; break; }
        }
        if !has_v128_or_const { return false; }
        if dst.bodies.len == 0 { inline_clone_module(src, dst); }
    }
    var fold = FoldState {};
    var values = TidyValues {};
    var plan: u8[>..] = [];
    var dead: bool[>..] = [];
    var out: wdec::Instruction[>..] = [];
    for bi in 0..dst.bodies.len {
        if tidy {
            if x64_simplify_body(dst, bi, loads, true, fold, plan, dead, out, lean) { changed = true; }
            if !lean && x64_lane_body(dst, bi) { changed = true; }
        } else if vectors {
            if x64_library_body(dst, bi, loads, true, fold, values, plan, dead, out) { changed = true; }
        } else if x64_scalarize_body(dst, bi) { changed = true; }
    }
    return changed;
}

namespace waot;

import std;
import types.types;
import decode.module;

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
    calls: i64 = 0,
    total_locs: i64 = 0,
    block_bt: u64 = 0,
    zero_mask: u64 = 0, // bit l set if declared local l (0..63) may be read before write
}

fn inline_analyze_callee(m: const wdec::Module&, bi: i64) -> InlineCalleeInfo {
    var info = InlineCalleeInfo {};
    let body = m.bodies[bi];
    if body.insns_len < 1 || body.insns_len > 128 { return info; }
    let end = body.insns_start + body.insns_len;
    if m.insns[end - 1].opcode != 0x0B { return info; }
    let ty = m.subtypes[m.functions[bi]];
    if ty.len2 > 1 || body.locals_len > 24 || ty.len1 + body.locals_len > 32 { return info; }
    var bt: i64 = -64;
    if ty.len2 == 1 {
        let rbt, rok = inline_simple_val_bt(m.val_types[ty.start2]);
        if !rok { return info; }
        bt = rbt;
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
    var depth: i64 = 0;
    var calls: i64 = 0;
    var need_wrap = false;
    var seen_branch = false;
    var written_mask: u64 = 0;
    var zero_mask: u64 = 0;
    let nparams = ty.len1;
    for ip in body.insns_start..(end - 1) {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x0E || op == 0x12 || op == 0x13 || op == 0x15 || op == 0x1F
            || op == 0xD5 || op == 0xD6 || (op >= 0xE0 && op <= 0xE6)
            || (op >= 0xFB00 && op <= 0xFBFF) {
            return info;
        }
        if op == 0x02 || op == 0x03 || op == 0x04 {
            depth += 1;
            seen_branch = true;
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
            calls += 1;
        } else if op == 0x11 || op == 0x14 {
            calls += 1;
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
    info.eligible = true;
    info.need_wrap = need_wrap;
    info.insns_len = body.insns_len;
    info.calls = calls;
    info.total_locs = ty.len1 + body.locals_len;
    info.block_bt = bt as! u64;
    info.zero_mask = zero_mask;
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

fn inline_should_inline(info: InlineCalleeInfo, pass: i64, loop_depth: i64, call_cnt: i64) -> bool {
    if !info.eligible { return false; }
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

// Run 2-pass decoded-Wasm small-function inlining into `out`.
// Returns true if any call site was inlined (`out` is populated and ready for codegen).
fn x64_inline_module(m: const wdec::Module&, out: wdec::Module&) -> bool {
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
    for bi in 0..nb {
        if call_counts[bi] > 0 && m.bodies[bi].insns_len <= 95 {
            let ci = inline_analyze_callee(m, bi);
            if ci.eligible { any_cand = true; break; }
        }
    }
    if !any_cand { return false; }

    inline_clone_module(m, out);
    let max_mod_growth: i64 = if m.insns.len > 6000 { (m.insns.len * 3) / 4 } else { 4500 };
    var total_added: i64 = 0;
    var any_inlined = false;

    for pass in 0..2 {
        if total_added >= max_mod_growth { break; }
        for i in 0..nb { call_counts[i] = 0; }
        for bi in 0..nb {
            let b = out.bodies[bi];
            for ip in b.insns_start..(b.insns_start + b.insns_len) {
                let ins = out.insns[ip];
                if ins.opcode == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    if cbi >= 0 && cbi < nb && cbi != bi { call_counts[cbi] += 1; }
                }
            }
        }
        var infos: InlineCalleeInfo[>..] = [];
        infos.resize(nb, InlineCalleeInfo {});
        for bi in 0..nb {
            if call_counts[bi] > 0 { infos[bi] = inline_analyze_callee(out, bi); }
        }
        // Snapshot current body headers so callees read stable pre-pass instructions.
        var snap: wdec::FunctionBodyRec[>..] = [];
        snap.append(out.bodies);
        var pass_changed = false;
        var blk_loop: u8[>..] = [];
        var new_insns: wdec::Instruction[>..] = [];
        var new_locs: wtype::ValType[>..] = [];

        for bi in 0..nb {
            if total_added >= max_mod_growth { break; }
            let caller = snap[bi];
            let caller_ty = out.subtypes[out.functions[bi]];
            let caller_nparams = caller_ty.len1;
            let orig_total_locs = caller_nparams + caller.locals_len;
            if orig_total_locs >= 80 || caller.insns_len >= 4500 { continue; }

            // Check whether this caller has any call site we want to inline.
            var will_inline = false;
            var ld_scan: i64 = 0;
            blk_loop.clear();
            for ip in caller.insns_start..(caller.insns_start + caller.insns_len) {
                let ins = out.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x04 || op == 0x1F { blk_loop.push(0); }
                else if op == 0x03 { blk_loop.push(1); ld_scan += 1; }
                else if op == 0x0B {
                    if blk_loop.len > 0 && blk_loop.pop() != 0 { ld_scan -= 1; }
                } else if op == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    if cbi >= 0 && cbi < nb && cbi != bi
                        && inline_should_inline(infos[cbi], pass, ld_scan, call_counts[cbi]) {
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
            var added_insns: i64 = 0;
            var new_max_nest = caller.maximum_nesting;
            var new_stack_peak = caller.stack_peak;
            var new_restore = caller.needs_stack_restore;
            var inlined_here = false;

            for ip in caller.insns_start..(caller.insns_start + caller.insns_len) {
                let ins = out.insns[ip];
                let op = ins.opcode;
                if op == 0x02 || op == 0x04 || op == 0x1F {
                    cur_nest += 1;
                    blk_loop.push(0);
                    new_insns.push(ins);
                } else if op == 0x03 {
                    cur_nest += 1;
                    loop_depth += 1;
                    blk_loop.push(1);
                    new_insns.push(ins);
                } else if op == 0x0B {
                    if blk_loop.len > 0 {
                        cur_nest -= 1;
                        if blk_loop.pop() != 0 { loop_depth -= 1; }
                    }
                    new_insns.push(ins);
                } else if op == 0x10 {
                    let cbi = (ins.a as i64) - imp_n;
                    var do_it = false;
                    if cbi >= 0 && cbi < nb && cbi != bi {
                        let ci = infos[cbi];
                        if inline_should_inline(ci, pass, loop_depth, call_counts[cbi])
                            && caller_nparams + new_locs.len + ci.total_locs <= 84
                            && added_insns + ci.insns_len <= 640
                            && caller.insns_len + added_insns + ci.insns_len <= 4800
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
                    // Bind callee params in reverse stack order.
                    var p = cty.len1 - 1;
                    while p >= 0 {
                        new_insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: (base_loc + p) as u32, .. });
                        p -= 1;
                    }
                    // Zero-initialize any callee declared locals that may be read before write.
                    for l in 0..callee.locals_len {
                        let bit = (1 as u64) << (l as u32);
                        if (ci.zero_mask & bit) != 0 {
                            new_insns.push(inline_zero_insn(out.local_types[callee.locals_start + l]));
                            new_insns.push(wdec::Instruction { opcode: 0x21, imm_kind: wdec::IMM_INDEX, a: (base_loc + cty.len1 + l) as u32, .. });
                        }
                    }
                    if ci.need_wrap {
                        new_insns.push(wdec::Instruction { opcode: 0x02, imm_kind: wdec::IMM_BLOCK, u64_val: ci.block_bt, .. });
                    }
                    var cdepth: i64 = 0;
                    let cend = callee.insns_start + callee.insns_len - 1;
                    for cip in callee.insns_start..cend {
                        var cins = out.insns[cip];
                        let cop = cins.opcode;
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
                    if callee.needs_stack_restore || (ci.need_wrap && callee.has_deep_return) {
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
                out.bodies[bi].needs_stack_restore = new_restore;
                total_added += added_insns;
                pass_changed = true;
                any_inlined = true;
            }
        }
        if !pass_changed { break; }
    }
    return any_inlined;
}

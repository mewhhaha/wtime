namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_numeric;
import aot.x64_vreg;

// XMM10..15 can carry six scalar reductions around a flat loop. The
// register belongs to a local only if the expression emitter consumes
// its sole read and write together. Otherwise the usual local storage remains valid.
struct FloatSums {
    exit_ip: i64 = -1,
    count: i64 = 0,
    checked_reserve: u16 = 0,
    loop_checked_reserve: u16 = 0,
    cached_call: i64 = -1,
    next_ip: i64 = -1,
    hoisted_glob: i32 = -1,
    clamp_hoisted: bool = false,
    clamp_lo: u64 = 0,
    clamp_hi: u64 = 0,
    // Optional fast-path counted loop with hoisted mem0 bounds + stack check + bottom-tested latch.
    fast_active: bool = false,
    fast_body_ip: i64 = -1,
    fast_latch_ip: i64 = -1,
    fast_loop_lbl: i64 = -1,
    fast_slow_lbl: i64 = -1,
    fast_exit_lbl: i64 = -1,
    fast_idx_reg: u8 = 0,
    fast_lim_reg: u8 = 0,
    fast_saved_budget: i64 = 0,
    unchecked_base: i32 = -1,
    field_count: i64 = 0,
    fields: u32[4] = [0; 4],
    field_dirty: u32 = 0, // A bit per updated pair, indexed by its low lane.
    ids: u32[6] = [0; 6],
    reads: i64[6] = [0; 6],
    used: bool[6] = [false; 6],
    high: bool[6] = [false; 6],
}

fn float_sums_enter(a: X64Asm&, vs: const X64VState&, m: const wdec::Module&, bi: i64,
                    ip: i64, offsets: const i32[:], vectors: const u32[:],
                    outer_end_lbl: i64, stack_trap: i64, memory64: bool, sums: FloatSums&, probe: bool = false) {
    if vs.flocal_pinned_mask != 0 { return; }
    let body = m.bodies[bi];
    let end = body.insns_start + body.insns_len;
    var stop = ip+1;
    var outer = false;
    // Permit a conditional latch, or an exit to an immediately enclosing
    // block. No path may bypass initialization and reach the writeback.
    while stop < end && stop-ip <= 256 {
        let ins = m.insns[stop];
        let op = ins.opcode;
        if op == 0x0B { break; }
        if op == 0x0C || op == 0x0D {
            if ins.a == 1 && op == 0x0D { outer = true; }
            else if ins.a != 0 || stop+1 >= end || m.insns[stop+1].opcode != 0x0B { return; }
        } else if op == 0x10 {
            if ins.a >= a.numeric_leaves.len || !a.numeric_leaves[ins.a].preserves_high_xmm { return; }
        } else if op >= 0x20 && op <= 0x22 {
            if !vs_is_scalar_local(offsets, ins.a) { return; }
        } else if op == 0x23 || op == 0x24 {
            if ins.a < vectors.len && vectors[ins.a] != 0 { return; }
        } else if op == 0xFC0A && ins.a == 0 && ins.b == 0 {
            // Fixed copies use at most the four scratch XMM registers.
            let n = m.insns[stop-1];
            if !((n.opcode == 0x41 && n.a <= 64) || (n.opcode == 0x42 && n.u64_val <= 64)) { return; }
        } else if !(op >= 0x28 && op <= 0x3E) && !(op >= 0x41 && op <= 0x8A) &&
                  !(op >= 0x92 && op <= 0x95) && !(op >= 0xA0 && op <= 0xA3) &&
                  !(op >= 0xB2 && op <= 0xBB) { return; }
        stop += 1;
    }
    if stop >= end || m.insns[stop].opcode != 0x0B { return; }
    let latch = m.insns[stop-1];
    if (latch.opcode != 0x0C && latch.opcode != 0x0D) || latch.a != 0 { return; }
    if outer && (ip == body.insns_start || m.insns[ip-1].opcode != 2 ||
                 stop+1 >= end || m.insns[stop+1].opcode != 0x0B) { return; }

    var previous_gap: i64 = -1;
    for pc in ip+1..stop {
        let ins = m.insns[pc];
        if ins.opcode != 0x21 || vs.local_forward[ins.a] || (vs_insn_live(vs, pc) & IL_DEAD_DEF) != 0 { continue; }
        let reg = vs.local_reg[ins.a];
        if reg >= 0 && vs.has_shared_regs { continue; }
        let add = m.insns[pc-1].opcode;
        if add != 0x92 && add != 0xA0 { continue; }
        var read: i64 = -1;
        for j in ip+1..stop {
            let other = m.insns[j];
            if j == pc || other.a != ins.a || other.opcode < 0x20 || other.opcode > 0x22 { continue; }
            if other.opcode != 0x20 || read >= 0 || j >= pc { read = -1; break; }
            read = j;
        }
        if read < 0 { continue; }
        let slot = sums.count;
        sums.ids[slot] = ins.a;
        sums.reads[slot] = read;
        sums.used[slot] = false;
        sums.high[slot] = false;
        sums.count += 1;
        if probe { return; }
        sums.exit_ip = if outer { stop+1 } else { stop };
        let x = 10+(slot as u8);
        if reg < 0 {
            x64_sse_op_rm(a, if add == 0xA0 { 0xF2 } else { 0xF3 }, 0x10, x, RBP, vs_ldisp(vs, offsets, ins.a));
        } else if add == 0xA0 { x64_movq_xmm_gpr(a, x, reg as u8); }
        else { x64_movd_xmm_gpr(a, x, reg as u8); }
        // Preserve the scalar in each low lane and seed its predecessor's
        // high lane. Matched reductions always have identical distances
        // from the accumulator read to its store (see float_pair).
        let gap = if add == 0xA0 { pc-read } else { -1 };
        if gap > 0 && gap == previous_gap && !vs.has_shared_regs { x64_sse_op(a, 0x66, 0x14, x-1, x); }
        previous_gap = gap;
        if sums.count == 6 { break; }
    }
    // Hoist one loop-invariant read-only f64 global into XMM7 (broadcast via MOVDDUP).
    // XMM7 is untouched by x64_vreg scratch (XMM0..3), numeric leaves (XMM0..6),
    // memory.copy <= 64 (XMM0..3), fields (XMM8..9), sums (XMM10..15), and depth <= 3 float exprs.
    sums.hoisted_glob = -1;
    if sums.count > 0 && !vs.has_shared_regs && a.isa >= 3 {
        var cand: i32 = -1;
        var reads_c: i64 = 0;
        for pc in ip+1..stop {
            let ins = m.insns[pc];
            if ins.opcode == 0x23 {
                let gt, ok = wdec::mod_global_type(m, ins.a);
                if ok && gt.value.kind == wtype::ValKind.F64 {
                    if cand < 0 { cand = ins.a as i32; reads_c = 1; }
                    else if cand == (ins.a as i32) { reads_c += 1; }
                }
            }
        }
        if cand >= 0 && reads_c >= 2 {
            var written = false;
            for pc in ip+1..stop {
                if m.insns[pc].opcode == 0x24 && (m.insns[pc].a as i32) == cand {
                    written = true; break;
                }
            }
            if !written {
                let base, disp = x64_global_address(a,cand);
                x64_sse_op_rm(a, 0xF2, 0x12, 7, base, disp);
                sums.hoisted_glob = cand;
            }
        }
    }
    // Hoist loop-invariant clamp constants (lo, hi) into XMM2/XMM3 when safe:
    // XMM2..3 are untouched by integer ops, sum_squares (XMM0..1), clamp, and <= 32B copies.
    sums.clamp_hoisted = false;
    if sums.count > 0 && !vs.has_shared_regs && a.isa >= 3 {
        var safe_xmm23 = true;
        var found_clamp = false;
        var clo: u64 = 0;
        var chi: u64 = 0;
        for pc in ip+1..stop {
            let ins = m.insns[pc];
            let op = ins.opcode;
            if op == 0x10 {
                let lf = a.numeric_leaves[ins.a];
                if lf.xmm_len != 0 && !lf.clamp_f64 && !lf.sum_squares { safe_xmm23 = false; break; }
                if !found_clamp && lf.clamp_f64 && pc >= ip + 3 {
                    let i1 = m.insns[pc - 2];
                    let i2 = m.insns[pc - 1];
                    let e1 = (i1.u64_val >> 52) & 0x7FF;
                    let e2 = (i2.u64_val >> 52) & 0x7FF;
                    if i1.opcode == 0x44 && i2.opcode == 0x44 && e1 != 0 && e1 != 0x7FF && e2 != 0 && e2 != 0x7FF {
                        found_clamp = true;
                        clo = i1.u64_val;
                        chi = i2.u64_val;
                    }
                }
            } else if op == 0xFC0A {
                let n_ins = m.insns[pc - 1];
                if !(n_ins.opcode == 0x41 && n_ins.a <= 32) { safe_xmm23 = false; break; }
            }
        }
        if safe_xmm23 && found_clamp {
            let lo_ro = x64_add_v128_rodata(a, clo, clo);
            let hi_ro = x64_add_v128_rodata(a, chi, chi);
            x64_movdqu_rip(a, 2, lo_ro);
            x64_movdqu_rip(a, 3, hi_ro);
            sums.clamp_hoisted = true;
            sums.clamp_lo = clo;
            sums.clamp_hi = chi;
        }
    }
    // Plan a hoisted-bounds, hoisted-stack-check, bottom-tested fast loop for
    // fixed private mem0 counted loops (block { loop { i >= n br_if 1; base = i << sh; ... i += 1; br 0 } }).
    sums.fast_active = false;
    sums.unchecked_base = -1;
    sums.loop_checked_reserve = 0;
    if sums.count > 0 && outer && outer_end_lbl >= 0 && stack_trap >= 0 && !memory64 && !vs.has_shared_regs &&
        !a.small && m.imported_memories == 0 && m.memories.len > 0 && !m.memories[0].shared &&
        m.memories[0].limits.has_max && m.memories[0].limits.max == m.memories[0].limits.min &&
        vs.min_mem0_bytes <= 0x7FFFFFFF && stop - ip >= 20 &&
        m.insns[ip+1].opcode == 0x20 && m.insns[ip+2].opcode == 0x20 &&
        m.insns[ip+3].opcode == 0x4F && m.insns[ip+4].opcode == 0x0D && m.insns[ip+4].a == 1 &&
        m.insns[stop-1].opcode == 0x0C && m.insns[stop-1].a == 0 &&
        m.insns[stop-2].opcode == 0x21 && m.insns[stop-3].opcode == 0x6A &&
        m.insns[stop-4].opcode == 0x41 && m.insns[stop-4].a == 1 &&
        m.insns[stop-5].opcode == 0x20 &&
        m.insns[ip+5].opcode == 0x20 && m.insns[ip+6].opcode == 0x41 &&
        m.insns[ip+7].opcode == 0x74 && m.insns[ip+8].opcode == 0x21 {
        let idx_loc = m.insns[ip+1].a;
        let lim_loc = m.insns[ip+2].a;
        let sh = m.insns[ip+6].a;
        let base_loc = m.insns[ip+8].a;
        let idx_reg = vs.local_reg[idx_loc];
        let lim_reg = vs.local_reg[lim_loc];
        let base_reg = vs.local_reg[base_loc];
        if idx_loc != lim_loc && base_loc != idx_loc && base_loc != lim_loc &&
            m.insns[stop-5].a == idx_loc && m.insns[stop-2].a == idx_loc &&
            m.insns[ip+5].a == idx_loc && sh >= 1 && sh <= 6 &&
            idx_reg >= 0 && lim_reg >= 0 && base_reg >= 0 {
            var ok_fast = true;
            var max_end: u64 = 0;
            var max_res: u16 = 0;
            for pc in ip+9..stop-5 {
                let ins = m.insns[pc];
                let op = ins.opcode;
                if op == 0x0C || op == 0x0D { ok_fast = false; break; }
                if (op == 0x21 || op == 0x22) && (ins.a == idx_loc || ins.a == lim_loc || ins.a == base_loc) {
                    ok_fast = false; break;
                }
                if op == 0x10 {
                    let lf = a.numeric_leaves[ins.a];
                    if lf.len == 0 { ok_fast = false; break; }
                    let r = lf.reserve + 8;
                    if r > max_res { max_res = r; }
                } else if op == 0x6D || op == 0x6F || (op >= 0x7F && op <= 0x82) || (op >= 0xA8 && op <= 0xB1) {
                    ok_fast = false; break;
                } else if op == 0x6E || op == 0x70 {
                    if !(m.insns[pc-1].opcode == 0x41 && m.insns[pc-1].a != 0) { ok_fast = false; break; }
                } else if op >= 0x28 && op <= 0x3E {
                    if ins.b != 0 { ok_fast = false; break; }
                    let is_st = op >= 0x36;
                    let apc = if is_st { pc - 2 } else { pc - 1 };
                    if apc < ip + 9 || m.insns[apc].opcode != 0x20 || m.insns[apc].a != base_loc { ok_fast = false; break; }
                    let e = ins.u64_val + 8;
                    if e > max_end { max_end = e; }
                } else if op == 0xFC0A {
                    if ins.a != 0 || ins.b != 0 || pc < ip + 14 ||
                        m.insns[pc-5].opcode != 0x20 || m.insns[pc-5].a != base_loc ||
                        m.insns[pc-4].opcode != 0x41 || m.insns[pc-3].opcode != 0x6A ||
                        m.insns[pc-2].opcode != 0x20 || m.insns[pc-2].a != base_loc ||
                        m.insns[pc-1].opcode != 0x41 || m.insns[pc-1].a > 64 {
                        ok_fast = false; break;
                    }
                    let e = (m.insns[pc-4].a as u64) + (m.insns[pc-1].a as u64);
                    if e > max_end { max_end = e; }
                }
            }
            if ok_fast && max_end > 0 && max_end < vs.min_mem0_bytes {
                let safe_lim = ((vs.min_mem0_bytes - max_end) >> (sh as u64)) + 1;
                if safe_lim > 0 && safe_lim <= 0x7FFFFFFF && (((safe_lim - 1) << (sh as u64)) + max_end) <= vs.min_mem0_bytes {
                    let fast_sl = x64_new_label(a);
                    let slow_sl = x64_new_label(a);
                    x64_cmp_rr(a, false, idx_reg as u8, lim_reg as u8);
                    x64_jcc(a, CC_AE, outer_end_lbl);
                    x64_cmp_ri(a, false, lim_reg as u8, safe_lim as i32);
                    x64_jcc(a, CC_A, slow_sl);
                    if max_res > 0 {
                        let fake_leaf = X64NumericLeaf { reserve: max_res, .. };
                        numeric_stack_check(a, fake_leaf, stack_trap);
                    }
                    sums.fast_active = true;
                    sums.fast_body_ip = ip + 5;
                    sums.fast_latch_ip = stop - 5;
                    sums.fast_loop_lbl = fast_sl;
                    sums.fast_slow_lbl = slow_sl;
                    sums.fast_exit_lbl = outer_end_lbl;
                    sums.fast_idx_reg = idx_reg as u8;
                    sums.fast_lim_reg = lim_reg as u8;
                    sums.fast_saved_budget = vs.inline_budget;
                    sums.unchecked_base = base_loc as i32;
                    sums.loop_checked_reserve = max_res;
                }
            }
        }
    }
}

fn float_sums_exit(a: X64Asm&, vs: const X64VState&, offsets: const i32[:], sums: FloatSums&) {
    for slot in sums.count {
        if sums.used[slot] {
            let idx = sums.ids[slot];
            let reg = vs.local_reg[idx];
            let x = 10+(slot as u8);
            // Paired updates leave the second sum in the preceding register.
            if sums.high[slot] { x64_sse_op(a, 0, 0x12, x, x-1); } // movhlps
            if reg < 0 { x64_sse_op_rm(a, 0x66, 0xD6, x, RBP, vs_ldisp(vs, offsets, idx)); }
            else { x64_movq_gpr_xmm(a, reg as u8, x); }
        }
    }
    sums.count = 0;
    sums.exit_ip = -1;
    sums.hoisted_glob = -1;
    sums.clamp_hoisted = false;
    sums.fast_active = false;
    sums.unchecked_base = -1;
    sums.loop_checked_reserve = 0;
}

// The first expression has already passed the scalar checks. Match
// a second independent f64 reduction with the same operation order.
// Different input locals are fine. Only a final tee may write a local,
// and its value must not feed the second expression.
fn float_pair(a: const X64Asm&, vs: const X64VState&, m: const wdec::Module&,
              ip: i64, stop: i64, end: i64, sums: const FloatSums&, slot: i64) -> bool {
    let len = stop-ip;
    if slot+1 >= sums.count || stop+len > end || vs.has_shared_regs ||
        sums.reads[slot+1] != sums.reads[slot]+len ||
        m.insns[stop+len-1].a != sums.ids[slot+1] { return false; }
    var tee: i64 = -1;
    for pc in ip..stop {
        let l = m.insns[pc];
        let r = m.insns[pc+len];
        if l.opcode != r.opcode { return false; }
        if l.opcode == 0x20 {
            if vs.local_forward[r.a] { return false; }
        } else if l.opcode == 0x21 {
            if pc != stop-1 { return false; }
        } else if l.opcode == 0x22 {
            if pc != stop-4 || vs.local_forward[r.a] || r.a == l.a { return false; }
            tee = l.a as i64;
        } else if l.opcode == 0x44 {
            if l.u64_val != r.u64_val { return false; }
        } else if l.opcode == 0x23 {
            if l.a != r.a { return false; }
        } else if l.opcode == 0x10 {
            if l.a != r.a || a.numeric_leaves[l.a].pair_len == 0 ||
                (a.numeric_leaves[l.a].pair_len as i64)+24 > vs.inline_budget { return false; }
        }
    }
    if tee >= 0 {
        for pc in stop..stop+len {
            if m.insns[pc].opcode == 0x20 && m.insns[pc].a == tee { return false; }
        }
    }
    return true;
}

// A scalar inline leaf leaves its result in XMM0. Between such calls the
// expression emitter uses XMM4 and up and never adjusts the stack, so the
// first call's stack check covers a repeat with the same local arguments.
fn float_same_call(m: const wdec::Module&, prev: i64, call: i64, arity: i64) -> bool {
    if prev < 0 || m.insns[prev].a != m.insns[call].a { return false; }
    for i in 1..arity+1 {
        let arg = m.insns[call-i];
        let old = m.insns[prev-i];
        if arg.opcode != 0x20 || old.opcode != 0x20 || arg.a != old.a { return false; }
        for pc in prev+1..call-arity {
            let ins = m.insns[pc];
            if (ins.opcode == 0x21 || ins.opcode == 0x22) && ins.a == arg.a { return false; }
        }
    }
    return true;
}

// XMM8..9 hold adjacent pairs of private-memory fields only while this
// emitter owns the entire straight-line sequence. A negative lane means
// the local still uses the normal register or frame slot.
fn float_lane(sums: const FloatSums&, idx: u32) -> i64 {
    for lane in sums.field_count {
        if sums.fields[lane] == idx { return lane; }
    }
    return -1;
}

// A run of adjacent f64 loads has no intervening effects. Check the
// complete range before loading, then reuse that proof for matching stores.
fn x64_float_fields(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, bi: i64,
                    ip: i64, end: i64, offsets: const i32[:], trap: i64, bounds: i64,
                    memory64: bool, sums: FloatSums&) -> i64 {
    if sums.count == 0 || vs.has_shared_regs || m.imported_memories != 0 ||
        m.memories.len == 0 || m.memories[0].shared || vs.stack.len != 1 { return ip; }
    let addr = vs.stack[0];
    if addr.kind != VK_LOCAL || vs.local_reg[addr.local_idx] < 0 { return ip; }
    let base = addr.local_idx;
    let base_reg = vs.local_reg[base] as u8;
    var n: i64 = 0;
    while n < 4 && ip+3*n+1 < end {
        let pc = ip+3*n;
        if n > 0 && (m.insns[pc-1].opcode != 0x20 || m.insns[pc-1].a != base) { break; }
        let load = m.insns[pc];
        let set = m.insns[pc+1];
        if load.opcode != 0x2B || load.b != 0 || load.u64_val != (n as u64)*8 ||
            set.opcode != 0x21 || vs.local_forward[set.a] { break; }
        for j in n { if sums.fields[j] == set.a { return ip; } }
        sums.fields[n] = set.a;
        n += 1;
    }
    if n != 2 && n != 4 { return ip; }
    var pc = ip+3*n-1;
    if pc >= end || m.insns[pc].opcode != 0x20 || m.insns[pc].a == base { return ip; }
    let _ = vs.stack.pop();
    vs_vcache_flush_clear(a, vs, offsets);
    vs_gpcache_evict_reg(a, vs, offsets, RAX);
    x64_mov_rr(a, memory64, RAX, base_reg);
    let span = (n as u64)*8;
    let limits = m.memories[0].limits;
    let fixed = !memory64 && limits.has_max && limits.max == limits.min &&
                vs.min_mem0_bytes >= span && vs.min_mem0_bytes <= 0x7FFFFFFF;
    let skip_bounds = fixed && sums.unchecked_base == (base as i32);
    if skip_bounds {
        // Bounds proven in pre-loop range guard for all iterations.
    } else if fixed {
        // This private memory cannot grow. Compare the entire field group
        // with its last legal start address and retain the proof for stores.
        if vs.bound_val[base] < span {
            x64_cmp_ri(a, true, RAX, (vs.min_mem0_bytes-span) as i32);
            x64_jcc(a, CC_A, bounds);
            vs_bound_record(vs, base, span);
        }
    } else { vs_check_mem0_bounds(a, vs, offsets, memory64, 0, span, RAX, addr, 0, bounds); }
    sums.field_count = n;
    sums.field_dirty = 0;
    for lane in n {
        vs_bound_kill(vs, sums.fields[lane]);
        vs_gpcache_kill_local(vs, sums.fields[lane]);
        if (lane & 1) == 0 { x64_movdqu_idx_d(a, 8+((lane/2) as u8), R12, RAX, (lane*8) as i32); }
    }
    while pc < end && m.insns[pc].opcode == 0x20 {
        let next = x64_float_expr(a, vs, m, bi, pc, end, offsets, trap, sums);
        if next == pc { break; }
        pc = next;
    }
    let stores = pc;
    while pc+5 < end && m.insns[pc].opcode == 0x20 && m.insns[pc].a == base &&
          m.insns[pc+1].opcode == 0x20 && m.insns[pc+2].opcode == 0x39 &&
          m.insns[pc+3].opcode == 0x20 && m.insns[pc+3].a == base &&
          m.insns[pc+4].opcode == 0x20 && m.insns[pc+5].opcode == 0x39 {
        let lane = float_lane(sums, m.insns[pc+1].a);
        let lo = m.insns[pc+2];
        let hi = m.insns[pc+5];
        if lane < 0 || (lane & 1) != 0 || sums.fields[lane+1] != m.insns[pc+4].a ||
            lo.b != 0 || hi.b != 0 || lo.u64_val != (lane as u64)*8 || hi.u64_val != lo.u64_val+8 { break; }
        x64_mov_rr(a, memory64, RAX, base_reg);
        x64_movdqu_store_idx_d(a, R12, RAX, 8+((lane/2) as u8), (lane*8) as i32);
        sums.field_dirty &= ~(1 << (lane as u32));
        pc += 6;
    }
    let after_stores = pc;
    // A following copy to base+offset can use the same zero-extended
    // address as the last store. Both base and offset are below 2 GiB,
    // so the guest i32.add cannot wrap. Check the destination only after
    // committing the source stores, even when the ranges overlap.
    if fixed && pc > stores && sums.field_dirty == 0 && pc+5 < end &&
        m.insns[pc].opcode == 0x20 && m.insns[pc].a == base &&
        m.insns[pc+1].opcode == 0x41 && m.insns[pc+2].opcode == 0x6A &&
        m.insns[pc+3].opcode == 0x20 && m.insns[pc+3].a == base &&
        m.insns[pc+4].opcode == 0x41 && m.insns[pc+5].opcode == 0xFC0A &&
        m.insns[pc+5].a == 0 && m.insns[pc+5].b == 0 {
        let delta = m.insns[pc+1].a as u64;
        let size = m.insns[pc+4].a as u64;
        if (size == 16 || size == 32) && size <= span && delta+size <= vs.min_mem0_bytes {
            if !skip_bounds {
                x64_cmp_ri(a, true, RAX, (vs.min_mem0_bytes-delta-size) as i32);
                x64_jcc(a, CC_A, bounds);
            }
            x64_movdqu_store_idx_d(a, R12, RAX, 8, delta as i32);
            if size == 32 { x64_movdqu_store_idx_d(a, R12, RAX, 9, (delta+16) as i32); }
            pc += 6;
        }
    }
    // The small-copy emitter may forward these registers only while the
    // values match memory and no intervening instruction can clobber them.
    // A fused copy can overlap its source, so never forward past it.
    vs.packed_store_end = after_stores;
    vs.packed_base = base;
    vs.packed_bytes = if sums.field_dirty == 0 { (n as u64)*8 } else { 0 };
    // Materialize only fields still live when normal emission resumes.
    for lane in sums.field_count {
        let idx = sums.fields[lane];
        var last = pc-1;
        while last > ip {
            let ins = m.insns[last];
            if ins.opcode >= 0x20 && ins.opcode <= 0x22 && ins.a == idx { break; }
            last -= 1;
        }
        if (vs_insn_live(vs, last) & (IL_LAST_USE | IL_DEAD_DEF)) != 0 { continue; }
        let reg = vs.local_reg[idx];
        let x = 8+((lane/2) as u8);
        let high = (lane & 1) != 0;
        if reg < 0 {
            x64_sse_op_rm(a, 0x66, if high { 0x17 } else { 0xD6 }, x, RBP, vs_ldisp(vs, offsets, idx));
        } else if high { x64_pextrq(a, reg as u8, x, 1); }
        else { x64_movq_gpr_xmm(a, reg as u8, x); }
    }
    sums.field_count = 0;
    return pc;
}

// Consecutive expressions leave RSP and the stack floor unchanged. Keep
// the first check at its original site and recheck only deeper leaves.
fn float_stack_check(a: X64Asm&, vs: X64VState&, leaf: X64NumericLeaf, trap: i64, sums: FloatSums&) {
    if leaf.reserve <= sums.loop_checked_reserve { return; }
    if leaf.reserve > sums.checked_reserve {
        if (leaf.reserve as i32) > vs.checked_inline_reserve || vs.stack.len > 0 || vs.save_heights {
            numeric_stack_check(a, leaf, trap);
            if vs.stack.len == 0 && !vs.save_heights {
                vs.checked_inline_reserve = leaf.reserve as i32;
            }
        }
        sums.checked_reserve = leaf.reserve;
    }
}

// Recognize one stack-neutral scalar expression before changing any cache
// state. XMM4..11 hold operands, ending at XMM9 with sums or XMM7 with
// fields. A numeric leaf uses XMM0..3 as scratch and XMM4..6 for arguments.
fn x64_float_expr(a: X64Asm&, vs: X64VState&, m: const wdec::Module&, bi: i64,
                  ip: i64, end: i64, offsets: const i32[:], trap: i64, sums: FloatSums&) -> i64 {
    let ty = m.subtypes[m.functions[bi]];
    let locals = m.bodies[bi].locals_start;
    let first = m.insns[ip].a as i64;
    let kind = if first < ty.len1 { m.val_types[ty.start1+first].kind }
               else { m.local_types[locals+first-ty.len1].kind };
    let wide = kind == wtype::ValKind.F64;
    if !wide && kind != wtype::ValKind.F32 { return ip; }
    let base: u16 = if wide { 0xA0 } else { 0x92 };
    let literal: u16 = if wide { 0x44 } else { 0x43 };
    var depth: i64 = 0;
    var stop = ip;
    var ops: i64 = 0;
    var arity: i64 = 0;
    var call: i64 = -1;
    var save_left = false;
    var first_is_local = true;
    var left_sum = false;
    while stop < end && stop-ip < 32 {
        let ins = m.insns[stop];
        let op = ins.opcode;
        let idx = ins.a as i64;
        stop += 1;
        if op >= 0x20 && op <= 0x22 {
            let k = if idx < ty.len1 { m.val_types[ty.start1+idx].kind }
                    else { m.local_types[locals+idx-ty.len1].kind };
            if k != kind || vs.local_forward[idx] { return ip; }
            if op == 0x20 { depth += 1; }
            else if op == 0x21 { depth -= 1; first_is_local = false; }
            else { first_is_local = false; }
        } else if op == 0x23 {
            let gt, ok = wdec::mod_global_type(m, ins.a);
            if !ok || gt.value.kind != kind { return ip; }
            depth += 1;
        } else if op == literal {
            depth += 1;
        } else if op >= base && op <= base+3 && depth >= 2 {
            depth -= 1;
            ops += 1;
            if depth == 1 {
                left_sum = first_is_local;
                first_is_local = false;
            }
        } else if op == 0x10 && arity == 0 && vs.callee_saved_calls && idx < a.numeric_leaves.len {
            let leaf = a.numeric_leaves[idx];
            if leaf.xmm_len == 0 || (leaf.xmm_len as i64)+24 > vs.inline_budget { return ip; }
            let ft = m.subtypes[m.functions[idx-(m.imported_funcs as i64)]];
            if m.val_types[ft.start2].kind != kind { return ip; }
            arity = ft.len1;
            call = stop-1;
            save_left = depth == arity+1;
            // A single unmodified local below the arguments stays lazy
            // across a normal call, so the stack floor is identical.
            if depth != arity && !(first_is_local && depth == arity+1) { return ip; }
            if depth == arity { first_is_local = false; }
            depth = depth-arity+1;
            ops += 1;
        } else { return ip; }
        if depth == 0 || depth > 8 || (sums.count > 0 && depth > 6) || (sums.field_count > 0 && depth > 4) || (sums.hoisted_glob >= 0 && depth > 3) { break; }
    }
    if depth != 0 || ops == 0 { return ip; }

    // Elide the accumulator read and feed the other operand straight
    // into the final add. Preserve operand order even for NaN payloads.
    var skip: i64 = -1;
    var acc: u8 = 0;
    var stride: i64 = 0;
    for slot in sums.count {
        if sums.ids[slot] != m.insns[stop-1].a { continue; }
        let read = sums.reads[slot];
        if read != stop-3 && !(read == ip && left_sum) { break; }
        skip = read;
        acc = 10+(slot as u8);
        if wide && float_pair(a, vs, m, ip, stop, end, sums, slot) { stride = stop-ip; }
        break;
    }
    if sums.field_count > 0 {
        // A live operand below the call arguments needs XMM9.
        if save_left && skip != ip { return ip; }
        // Decline a split or reordered pair before changing any cache state.
        for pc in ip..stop {
            let ins = m.insns[pc];
            if ins.opcode < 0x20 || ins.opcode > 0x22 { continue; }
            let lane = float_lane(sums, ins.a);
            if stride == 0 {
                if lane >= 0 && ins.opcode != 0x20 { return ip; }
            } else {
                let hi = float_lane(sums, m.insns[pc+stride].a);
                if (lane >= 0 || hi >= 0) && (lane < 0 || (lane & 1) != 0 || hi != lane+1) { return ip; }
            }
        }
    }
    if acc != 0 {
        let slot = (acc as i64)-10;
        sums.used[slot] = true;
        if stride != 0 {
            sums.used[slot+1] = true;
            sums.high[slot+1] = true;
        }
    }
    vs_vcache_flush_clear(a, vs, offsets);
    vs_gpcache_evict_reg(a, vs, offsets, RAX);
    let scalar: u8 = if wide { 0xF2 } else { 0xF3 };
    let pair = stride != 0;
    let prefix: u8 = if pair { 0x66 } else { scalar };
    // Only consecutive expressions in the same flat loop preserve XMM0.
    // The arguments must fill the entire prefix after any elided sum.
    if sums.next_ip != ip {
        sums.cached_call = -1;
        sums.checked_reserve = 0;
    }
    sums.next_ip = stop+stride;
    // A borrowed register stays read-only until its consumer. Arithmetic
    // writes to the usual scratch slot, so a second use still sees the input.
    var src: u8[12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    var top: u8 = 4;
    var start_ip = ip;
    if call >= 0 {
        let args = if skip == ip { ip+1 } else { ip };
        if pair || sums.count == 0 || vs.has_shared_regs || call-arity != args {
            sums.cached_call = -1;
        } else {
            if float_same_call(m, sums.cached_call, call, arity) {
                start_ip = call+1;
            } else if sums.field_count > 0 && a.numeric_leaves[m.insns[call].a].sum_squares &&
                      m.insns[args].opcode == 0x20 && m.insns[args+1].opcode == 0x20 {
                let lane = float_lane(sums, m.insns[args].a);
                if lane >= 0 && (lane & 1) == 0 && sums.fields[lane+1] == m.insns[args+1].a {
                    let leaf = a.numeric_leaves[m.insns[call].a];
                    vs.inline_budget -= (leaf.xmm_len as i64)+24;
                    float_stack_check(a, vs, leaf, trap, sums);
                    let x = 8+((lane/2) as u8);
                    if a.isa >= 3 {
                        x64_vex_rrr(a, 1, 1, false, 0x59, 0, x, x);
                        x64_vex_rrr(a, 1, 1, false, 0x15, 1, 0, 0); // vunpckhpd xmm1, xmm0, xmm0
                        x64_vex_rrr(a, 1, 3, false, 0x58, 0, 0, 1); // vaddsd xmm0, xmm0, xmm1
                    } else {
                        x64_sse_op(a, 0x66, 0x6F, 0, x);
                        x64_sse_op(a, 0x66, 0x59, 0, 0);
                        x64_sse_op(a, 0, 0x12, 1, 0);    // movhlps
                        x64_sse_op(a, 0xF2, 0x58, 0, 1); // addsd
                    }
                    start_ip = call+1;
                }
            }
            if start_ip == call+1 {
                if a.isa >= 3 {
                    src[4] = 0;
                } else { x64_sse_op(a, 0x66, 0x6F, 4, 0); }
                top = 5;
            }
            sums.cached_call = call;
        }
    }
    // MINPD/MAXPD choose the second operand on unordered or equal
    // inputs. A normal constant on the right gives the select's NaN
    // fallback and makes ties bit-identical, including with FTZ/DAZ.
    var clamp = pair && call >= ip+3 && a.numeric_leaves[m.insns[call].a].clamp_f64;
    if clamp {
        for pc in call-2..call {
            let ins = m.insns[pc];
            let exp = (ins.u64_val >> 52) & 0x7FF;
            if ins.opcode != 0x44 || exp == 0 || exp == 0x7FF { clamp = false; break; }
        }
    }
    // Paired expressions have no writes before the optional final tee.
    // Generic inline calls still need their arguments in XMM4..6.
    let borrow = pair && a.isa >= 3 && (call < 0 || clamp);
    for pc in start_ip..stop {
        if pc == skip { continue; }
        if acc != 0 && pc == stop-2 {
            if skip == ip {
                if a.isa >= 3 { x64_vex_rrr(a, 1, if pair { 1 } else if wide { 3 } else { 2 }, false, 0x58, acc, acc, src[4]); }
                else { x64_sse_op(a, prefix, 0x58, acc, src[4]); }
            }
            else if a.isa >= 3 { x64_vex_rrr(a, 1, if pair { 1 } else if wide { 3 } else { 2 }, false, 0x58, acc, src[4], acc); }
            else {
                x64_sse_op(a, prefix, 0x58, 4, acc);
                x64_sse_op(a, 0x66, 0x6F, acc, 4);
            }
            vs_bound_kill(vs, m.insns[stop-1].a);
            vs_gpcache_kill_local(vs, m.insns[stop-1].a);
            if pair {
                vs_bound_kill(vs, m.insns[stop+stride-1].a);
                vs_gpcache_kill_local(vs, m.insns[stop+stride-1].a);
            }
            break;
        }
        let ins = m.insns[pc];
        let op = ins.opcode;
        let idx = ins.a;
        // A push reuses this logical slot after local.set may have popped a borrowed value.
        if op == 0x20 || op == 0x23 || op == literal { src[top] = top; }
        if sums.field_count > 0 && op >= 0x20 && op <= 0x22 {
            let lane = float_lane(sums, idx);
            if lane >= 0 {
                let x = 8+((lane/2) as u8);
                if op == 0x20 {
                    if borrow { src[top] = x; }
                    else if (lane & 1) == 0 { x64_sse_op(a, 0x66, 0x6F, top, x); }
                    else { x64_sse_op(a, 0, 0x12, top, x); }
                    top += 1;
                } else {
                    if src[top-1] != x { x64_sse_op(a, 0x66, 0x6F, x, src[top-1]); }
                    sums.field_dirty |= 1 << (lane as u32);
                    if op == 0x21 { top -= 1; }
                }
                continue;
            }
        }
        if op == 0x20 {
            let reg = vs.local_reg[idx];
            if reg < 0 {
                vs_gpcache_flush_local(a, vs, offsets, idx);
                x64_sse_op_rm(a, scalar, 0x10, top, RBP, vs_ldisp(vs, offsets, idx));
            } else if wide { x64_movq_xmm_gpr(a, top, reg as u8); }
            else { x64_movd_xmm_gpr(a, top, reg as u8); }
            if pair {
                let other = m.insns[pc+stride].a;
                let hi = vs.local_reg[other];
                if idx == other { x64_sse_op(a, 0x66, 0x14, top, top); }
                else if hi < 0 {
                    vs_gpcache_flush_local(a, vs, offsets, other);
                    x64_sse_op_rm(a, 0x66, 0x16, top, RBP, vs_ldisp(vs, offsets, other));
                } else {
                    x64_pinsrq(a, top, hi as u8, 1);
                }
            }
            top += 1;
        } else if op == 0x21 || op == 0x22 {
            if (vs_insn_live(vs, pc) & IL_DEAD_DEF) == 0 {
                vs_bound_kill(vs, idx);
                vs_gpcache_kill_local(vs, idx);
                let reg = vs.local_reg[idx];
                // MOVSS loads and MOVD clear the upper word. Scalar
                // operations preserve it, so both widths fill a full slot.
                if reg < 0 { x64_sse_op_rm(a, 0x66, 0xD6, src[top-1], RBP, vs_ldisp(vs, offsets, idx)); }
                else { x64_movq_gpr_xmm(a, reg as u8, src[top-1]); }
            }
            if pair && (vs_insn_live(vs, pc+stride) & IL_DEAD_DEF) == 0 {
                let other = m.insns[pc+stride].a;
                vs_bound_kill(vs, other);
                vs_gpcache_kill_local(vs, other);
                let hi = vs.local_reg[other];
                if hi < 0 { x64_sse_op_rm(a, 0x66, 0x17, src[top-1], RBP, vs_ldisp(vs, offsets, other)); }
                else { x64_pextrq(a, hi as u8, src[top-1], 1); }
            }
            if op == 0x21 { top -= 1; }
        } else if op == 0x23 {
            // Reuse loop-hoisted broadcast in XMM7 when available; otherwise MOVDDUP/MOVSD.
            if wide && sums.hoisted_glob == (idx as i32) && a.isa >= 3 && (borrow || call < 0 || start_ip == call + 1) {
                src[top] = 7;
            } else if wide && sums.hoisted_glob == (idx as i32) {
                x64_sse_op(a, 0x66, 0x6F, top, 7);
            } else {
                let base, disp = x64_global_address(a,idx as! i32);
                x64_sse_op_rm(a, scalar, if pair { 0x12 } else { 0x10 }, top, base, disp);
            }
            top += 1;
        } else if op == literal {
            if clamp && pc >= call-2 && pc < call { continue; }
            if pair {
                x64_movdqu_rip(a, top, x64_add_v128_rodata(a, ins.u64_val, ins.u64_val));
            } else {
                x64_mov_ri_opt(a, wide, RAX, if wide { ins.u64_val } else { idx as u64 });
                if wide { x64_movq_xmm_gpr(a, top, RAX); }
                else { x64_movd_xmm_gpr(a, top, RAX); }
            }
            top += 1;
        } else if op == 0x10 {
            let leaf = a.numeric_leaves[idx];
            let size = if clamp { 16 } else if pair { leaf.pair_len as i64 } else { leaf.xmm_len as i64 };
            vs.inline_budget -= size+24;
            // Both calls have the same floor and no intervening stack change.
            float_stack_check(a, vs, leaf, trap, sums);
            if clamp {
                // Both skipped literals are broadcast in aligned read-only data.
                let lo = m.insns[pc-2].u64_val;
                let hi = m.insns[pc-1].u64_val;
                let lo_ro = x64_add_v128_rodata(a, lo, lo);
                let hi_ro = x64_add_v128_rodata(a, hi, hi);
                var dst_c: u8 = top-1;
                if a.isa >= 3 && sums.field_count > 0 && pc + 1 < stop
                    && (m.insns[pc + 1].opcode == 0x21 || m.insns[pc + 1].opcode == 0x22) {
                    let tlane = float_lane(sums, m.insns[pc + 1].a);
                    if tlane >= 0 && (tlane & 1) == 0 && sums.fields[tlane + 1] == m.insns[pc + 1 + stride].a {
                        let tx = 8 + ((tlane / 2) as u8);
                        var safe_tx = true;
                        for kk in 4..(top - 1) {
                            if src[kk] == tx { safe_tx = false; break; }
                        }
                        if safe_tx { dst_c = tx; }
                    }
                }
                if a.isa >= 3 && sums.clamp_hoisted && lo == sums.clamp_lo && hi == sums.clamp_hi {
                    x64_vex_rrr(a, 1, 1, false, 0x5F, dst_c, src[top-1], 2);
                    x64_vex_rrr(a, 1, 1, false, 0x5D, dst_c, dst_c, 3);
                    src[top-1] = dst_c;
                } else if a.isa >= 3 {
                    x64_vex_rip(a, 1, 0x5F, dst_c, src[top-1], lo_ro);
                    x64_vex_rip(a, 1, 0x5D, dst_c, dst_c, hi_ro);
                    src[top-1] = dst_c;
                } else {
                    if src[top-1] != top-1 {
                        x64_sse_op(a, 0x66, 0x6F, top-1, src[top-1]);
                        src[top-1] = top-1;
                    }
                    x64_sse_rip(a, 0x5F, top-1, lo_ro);
                    x64_sse_rip(a, 0x5D, top-1, hi_ro);
                }
                continue;
            }
            top -= arity as u8;
            if top == 5 {
                x64_sse_op(a, 0x66, 0x6F, 9, 4);
                for i in arity { x64_sse_op(a, 0x66, 0x6F, 4+(i as u8), 5+(i as u8)); }
            }
            let start = (leaf.start as i64) + (leaf.len as i64) + (if pair { leaf.xmm_len as i64 } else { 0 });
            a.code.append(a.numeric_code[start..start+size]);
            if top == 5 { x64_sse_op(a, 0x66, 0x6F, 4, 9); }
            x64_sse_op(a, 0x66, 0x6F, top, 0);
            top += 1;
        } else {
            let dst = top-2;
            if a.isa >= 3 {
                let pp: u8 = if pair { 1 } else if wide { 3 } else { 2 };
                x64_vex_rrr(a, 1, pp, false, numeric_float_opcode(op-base), dst, src[dst], src[top-1]);
            } else { numeric_float_op(a, prefix, op-base, dst, src[top-1]); }
            src[dst] = dst;
            src[top-1] = top-1;
            top -= 1;
        }
    }
    return stop+stride;
}

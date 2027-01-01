namespace waot;

import std;
import aot.native_guards;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import types.parallel;
import decode.module;
import decode.decoder;
import validate.validator;
import validate.streaming;
import aot.options;
import aot.standalone_imports;
import aot.library;
import aot.x64_asm;
import aot.x64_dce;
import aot.x64_reuse;
import aot.x64_numeric;
import aot.x64_vreg;
import aot.x64_inline;
import aot.x64_fold;
import aot.x64_tidy;
import aot.x64_ssa;
import aot.x64_ssa_emit;
import aot.store_layout;
import aot.store_segments;
import aot.x64_codegen;

// Roughly how long a function takes to compile, in units of 0.2 us. With `graphs`, those with loops go through the
// optimizing generator, whose time also depends on the number of blocks, see x64_aot_worker.
fn x64_body_cost(m: const wdec::Module&, bi: i64, live: const u8[:], canon: const i32[:], graphs: bool) -> i64 {
    let size = m.bodies[bi].body_span.end - m.bodies[bi].body_span.start;
    if live.len > 0 && live[bi] == 0 || canon.len > 0 && canon[bi] != (bi as i32) { return (size >> 4) + 8; }
    let blocks = if graphs && live.len > 0 && live[bi] & LIVE_LOOP != 0 { ((live[bi] >> LIVE_BLOCKS) as i64) * 8 + 4 } else { 0 };
    return size + blocks * 50 + 64;
}

// Heapsort body indices by cost descending (tie-break by smaller bi).
fn x64_lpt_before(costs: const i64[:], a: i32, b: i32) -> bool {
    if costs[a] != costs[b] { return costs[a] > costs[b]; }
    return a < b;
}

// Contiguous byte-balanced partitioning preserves original module order across
// worker chunks, maximizing CPU cache locality during compilation and LZMA
// match locality during --compress while keeping worker loads balanced.
fn x64_contiguous_assign(m: const wdec::Module&, lanes: i64, owner: i32[>..]&, live: const u8[:] = [], canon: const i32[:] = [], graphs: bool = false) {
    let n = m.bodies.len;
    owner.clear();
    owner.resize(n, 0);
    if lanes <= 1 || n == 0 { return; }
    var total_w: i64 = 0;
    for bi in 0..n {
        total_w += x64_body_cost(m, bi, live, canon, graphs);
    }
    if total_w <= 0 { return; }
    var cur_lane: i64 = 0;
    var cum: i64 = 0;
    for bi in 0..n {
        let w = x64_body_cost(m, bi, live, canon, graphs);
        if cur_lane + 1 < lanes {
            let boundary = (total_w * (cur_lane + 1)) / lanes;
            if cum >= boundary || (cum > 0 && cum + w > boundary && (cum + w - boundary) > (boundary - cum)) {
                cur_lane += 1;
                while cur_lane + 1 < lanes && cum >= (total_w * (cur_lane + 1)) / lanes {
                    cur_lane += 1;
                }
            }
        }
        owner[bi] = cur_lane as! i32;
        cum += w;
    }
}

fn x64_lpt_assign(m: const wdec::Module&, lanes: i64, owner: i32[>..]&, live: const u8[:] = [], canon: const i32[:] = [], graphs: bool = false) {
    let n = m.bodies.len;
    owner.clear();
    owner.resize(n, 0);
    if lanes <= 1 || n == 0 { return; }
    var costs: i64[>..] = [];
    for bi in 0..n { costs.push(x64_body_cost(m, bi, live, canon, graphs)); }
    var order: i32[>..] = [];
    order.resize(n, 0);
    for i in 0..n { order[i] = i as! i32; }
    // Build max-heap (using reverse of x64_lpt_before so popping yields descending order).
    var start = (n - 2) / 2;
    while start >= 0 {
        var root = start;
        loop {
            let left = root * 2 + 1;
            if left >= n { break; }
            var pick = left;
            if left + 1 < n && x64_lpt_before(costs[..], order[left], order[left + 1]) { pick = left + 1; }
            if x64_lpt_before(costs[..], order[root], order[pick]) {
                let tmp = order[root];
                order[root] = order[pick];
                order[pick] = tmp;
                root = pick;
            } else { break; }
        }
        start -= 1;
    }
    var end = n - 1;
    while end > 0 {
        let tmp = order[0];
        order[0] = order[end];
        order[end] = tmp;
        var root: i64 = 0;
        loop {
            let left = root * 2 + 1;
            if left >= end { break; }
            var pick = left;
            if left + 1 < end && x64_lpt_before(costs[..], order[left], order[left + 1]) { pick = left + 1; }
            if x64_lpt_before(costs[..], order[root], order[pick]) {
                let t2 = order[root];
                order[root] = order[pick];
                order[pick] = t2;
                root = pick;
            } else { break; }
        }
        end -= 1;
    }
    // Starting another lane takes about as long as the support code that the main one compiles.
    var loads: i64[256] = [0; 256];
    for bi32 in order {
        let bi = bi32 as i64;
        var best_w: i64 = 0;
        var best_load = loads[0];
        for w in 1..lanes {
            if loads[w] < best_load {
                best_load = loads[w];
                best_w = w;
            }
        }
        owner[bi] = best_w as! i32;
        let size = m.bodies[bi].body_span.end - m.bodies[bi].body_span.start;
        // The passes that are not linear in the size.
        loads[best_w] += costs[bi] + ((size * size) >> 19);
    }
}

fn x64_skip_uleb32(bytes: const u8[:], pos: i64&, end: i64) -> u32, bool {
    var result: u32 = 0;
    var shift: u32 = 0;
    while pos < end {
        let b = bytes[pos];
        pos += 1;
        let low: u32 = b & 0x7F;
        if shift == 28 && ((b & 0x80) != 0 || low > 0x0F) { return 0, false; }
        result |= low << shift;
        if (b & 0x80) == 0 { return result, true; }
        shift += 7;
    }
    return 0, false;
}

// Fast metadata + raw-prefix scan for Goose guard functions without decoding all bodies.
fn x64_scan_guard_funcs_streaming(
    raw: const u8[:],
    feats: const wtype::FeatureSet&,
    lims: const wtype::ResourceLimits&,
    m: wdec::Module&,
    vector_globals: const u32[:],
    out: GuardFuncInfo[>..]&,
) {
    out.clear();
    out.resize(wdec::mod_total_funcs(m), GuardFuncInfo {});
    let saved_locs = m.local_types.len;
    let saved_insns = m.insns.len;
    let saved_u32 = m.u32_pool.len;
    let saved_budget = m.budget;
    for bi in 0..m.bodies.len {
        let ty = m.subtypes[m.functions[bi]];
        if ty.len1 != 2 || (ty.len2 != 1 && ty.len2 != 0) { continue; }
        if m.val_types[ty.start1].kind == wtype::ValKind.V128
            || m.val_types[ty.start1 + 1].kind == wtype::ValKind.V128 { continue; }
        if ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.V128 { continue; }
        let sp = m.bodies[bi].body_span;
        if sp.end - sp.start > 1024 || sp.end - sp.start < 12 { continue; }
        var p = sp.start;
        let n_decls, ok0 = x64_skip_uleb32(raw, p, sp.end);
        if !ok0 { continue; }
        var ok_locs = true;
        for _ in 0..n_decls {
            let _, okc = x64_skip_uleb32(raw, p, sp.end);
            if !okc || p >= sp.end { ok_locs = false; break; }
            p += 1;
        }
        if !ok_locs || p + 5 > sp.end { continue; }
        if raw[p] != 0x02 || raw[p + 1] != 0x40 || raw[p + 2] != 0x03 || raw[p + 3] != 0x40 || raw[p + 4] != 0x23 {
            continue;
        }
        m.local_types.resize(saved_locs, wtype::ValType {});
        m.insns.resize(saved_insns, wdec::Instruction {});
        m.u32_pool.resize(saved_u32, 0);
        m.budget = wdec::DecodeBudget {};
        let saved_body = m.bodies[bi];
        var tmp_locs: i64 = 0;
        let ed = wdec::decode_single_body_into(raw, feats, lims, m, bi, tmp_locs);
        if wtype::err_is_ok(ed) {
            native_check_guard_body(m, bi, vector_globals, out);
        }
        m.bodies[bi] = saved_body;
    }
    m.local_types.resize(saved_locs, wtype::ValType {});
    m.insns.resize(saved_insns, wdec::Instruction {});
    m.u32_pool.resize(saved_u32, 0);
    m.budget = saved_budget;
}

const TAILS_UNKNOWN: u32 = 0xFFFFFFFF;

// Bodies that lose their register entry because of a return_call: the same
// rule as vs_prepare_fast_abi, from the call edges alone.
fn x64_slow_tail_bodies(m: const wdec::Module&, tails: const TailEdge[:], allow_fast_tail: bool, slow: u32[>..]&) {
    if tails.len == 0 { return; }
    var is_slow: bool[>..] = [];
    is_slow.resize(m.bodies.len, false);
    var changed = true;
    while changed {
        changed = false;
        for t in tails {
            if is_slow[t.from] { continue; }
            var ok = allow_fast_tail && t.to < m.bodies.len;
            if ok {
                let from = m.subtypes[m.functions[t.from]];
                let to = m.subtypes[m.functions[t.to]];
                ok = !is_slow[t.to] && vs_fast_scalar_params(m, from) <= 5
                    && vs_is_fast_sig(m, to) && vs_fast_scalar_params(m, to) <= 5;
            }
            if !ok { is_slow[t.from] = true; slow.push(t.from as! u32); changed = true; }
        }
    }
}

fn x64_patch_i32_at(buf: u8[>..]&, pos: i64, val: i32) {
    let u = val as! u32;
    buf[pos] = u as! u8;
    buf[pos + 1] = (u >> 8) as! u8;
    buf[pos + 2] = (u >> 16) as! u8;
    buf[pos + 3] = (u >> 24) as! u8;
}

// A worker retains only its current body. Classify small numeric leaves
// deterministically before emitting calls, including calls to other lanes.
// This bounded lookahead is separate from the owning worker's validation
// and accounting. Never trust an instruction prefix cut off by a limit.
fn x64_scan_library_leaves(a: X64Asm&, raw: const u8[:], feats: const wtype::FeatureSet&,
                           m: const wdec::Module&, fast_lbls: i64[>..]&) {
    let limits = wtype::ResourceLimits { max_locals: 16, max_instructions: 64, .. };
    var scratch = wdec::Module {};
    scratch.bodies.push(wdec::FunctionBodyRec {});
    let total = wdec::mod_total_funcs(m);
    for bi in m.bodies.len {
        let sp = m.bodies[bi].body_span;
        let ty = m.subtypes[m.functions[bi]];
        let pair = ty.len1 == 0 && ty.len2 == 2;
        if !pair && !vs_library_signature(m, ty) { continue; }
        if sp.end - sp.start < 3 || sp.end - sp.start > (if pair { 128 } else { 96 }) { continue; }
        scratch.bodies[0].body_span = sp;
        scratch.local_types.clear();
        scratch.insns.clear();
        scratch.insn_offsets.clear();
        scratch.u32_pool.clear();
        scratch.catches.clear();
        scratch.resume_handlers.clear();
        scratch.budget = wdec::DecodeBudget {};
        var locals: i64 = 0;
        let err = wdec::decode_single_body_into(raw, feats, limits, scratch, 0, locals, false);
        let budget = wdec::budget_error(scratch.budget);
        if !wtype::err_is_ok(err) || !wtype::err_is_ok(budget) { continue; }
        let fidx = (m.imported_funcs as i64) + bi;
        if pair {
            vs_note_provider(a,m,fidx,ty,scratch.insns);
            continue;
        }
        if locals > 8 || (!vs_numeric_leaf(scratch.insns) && !vs_guarded_leaf(scratch.insns)) { continue; }
        vs_note_checked(a,m,fidx,ty,scratch.insns);
        if locals == 0 { numeric_plan(a, m, fidx, ty, scratch.insns); }
        fast_lbls[fidx] = total + fidx;
    }
}

// How many pieces a module is cut into. Every lane takes the next piece when it is done with one, and the pieces are
// joined in module order, so neither the number of lanes nor their speed changes the output.
const X64_PIECES: i64 = 64;
const X64_PIECE_COST: i64 = 8192;

fn x64_piece_count(m: const wdec::Module&, live: const u8[:], canon: const i32[:], graphs: bool) -> i64 {
    var total: i64 = 0;
    for bi in 0..m.bodies.len { total += x64_body_cost(m, bi, live, canon, graphs); }
    return max(1, min(X64_PIECES, total / X64_PIECE_COST));
}

// The pieces with the highest cost first, so that none of them is left for the end.
fn x64_piece_order(m: const wdec::Module&, owner: const i32[:], pieces: i64, live: const u8[:], canon: const i32[:], graphs: bool, order: u32[>..]&) {
    var costs: i64[>..] = [];
    costs.resize(pieces, 0);
    for bi in 0..m.bodies.len {
        let size = m.bodies[bi].body_span.end - m.bodies[bi].body_span.start;
        // The passes that are not linear in the size.
        costs[owner[bi]] += x64_body_cost(m, bi, live, canon, graphs) + ((size * size) >> 19);
    }
    for piece in 0..pieces {
        order.push(piece as u32);
        var at = piece;
        while at > 0 && costs[order[at - 1]] < costs[piece] { order[at] = order[at - 1]; at -= 1; }
        order[at] = piece as u32;
    }
}

// Compiles pieces until none is left, for a thread that spawn_blob_workers started.
fn x64_aot_worker(slot: i64, total_slots: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    var none: i64[>..] = [];
    out.clear();
    if !x64_aot_lane(wtype::blob_handle(), input, tag, out, none) { return false; }
    out.push(1);
    return true;
}

// Compiles pieces until none is left. With other lanes each piece goes to its slot of `handle`. Without, all of them go to
// `out` in module order and `ends` tells where they end. The input ends with the order of the pieces, their number, the
// queue that the lanes share and the length of everything after the module.
fn x64_aot_lane(handle: i64, input: const u8[:], tag: i64, out: u8[>..]&, ends: i64[>..]&) -> bool {
    if input.len < 16 { return false; }
    let meta_len = binary::u32le(input, input.len - 4) as i64;
    let pieces = binary::u32le(input, input.len - 16) as i64;
    let queue = binary::u64le(input, input.len - 12) as! i64;
    if meta_len < 16 + pieces * 4 || meta_len + 4 > input.len { return false; }
    let split = input.len - 4 - meta_len;
    let raw = input[..split];
    let meta = input[split..input.len - 16 - pieces * 4];
    let order = input[input.len - 16 - pieces * 4..input.len - 16];
    var m = wdec::Module { split_host_tail: (tag & 0x20) == 0, .. };
    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    let ed = wdec::decode_module_opt(raw, feats, lims, m, true);
    if !wtype::err_is_ok(ed) { return false; }
    var ctx = wval::FastValCtx {};
    wval::sv_init_tables(m, ctx);
    ctx.vstack.resize(2048, 0);
    var state = wval::ValState { collect_bounds: true, record_codegen: true, native_boxes: true, .. };
    var state_ready = false;
    if handle <= 0 {
        for piece in 0..pieces {
            if !x64_aot_piece(piece, raw, meta, tag, m, ctx, state, state_ready, out) { return false; }
            ends.push(out.len);
        }
        return true;
    }
    var bytes: u8[>..] = [];
    loop {
        var none: u64[0] = [];
        let next = wtype::map_next(none[..], queue, -1);
        if next < 0 { return next == -1; }
        let piece = binary::u32le(order, next * 4) as i64;
        bytes.clear();
        if !x64_aot_piece(piece, raw, meta, tag, m, ctx, state, state_ready, bytes)
            || wtype::blob_put(bytes, handle, X64_LANES + piece) != 0 { return false; }
    }
}

// Appends the code of a piece to `out`, then its constants, functions and fixups, and X64_PIECE_HEADER bytes that tell
// how much there is of each.
fn x64_aot_piece(piece: i64, raw: const u8[:], meta: const u8[:], tag: i64, m: wdec::Module&, ctx: wval::FastValCtx&,
                 state: wval::ValState&, state_ready: bool&, out: u8[>..]&) -> bool {
    let grow_guards = (tag & 1) != 0;
    let library = (tag & 0x20) != 0;
    let implicit_guards = (tag & 0x80) != 0;
    let baseline = (tag & 0x100) != 0;
    let implicit_guards64 = (tag & 0x200) != 0;
    let static_table0_ok = (tag & 0x400) != 0;
    let deep = raw.len <= X64_DEEP_BYTES;
    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    let nb = m.bodies.len;
    let need_meta = nb + nb * 4 + nb * 4 + 4;
    if meta.len < need_meta { return false; }
    let live_funcs = meta[0..nb];
    let canon_off = nb;
    let owner_off = canon_off + nb * 4;
    let guards_off = owner_off + nb * 4;
    let nguards = binary::u32le(meta, guards_off) as i64;
    if guards_off + 4 + nguards * 12 > meta.len { return false; }

    var canon: i32[>..] = [];
    canon.resize(nb, 0);
    var owner: i32[>..] = [];
    owner.resize(nb, 0);
    for bi in 0..nb {
        canon[bi] = binary::u32le(meta, canon_off + bi * 4) as! i32;
        owner[bi] = binary::u32le(meta, owner_off + bi * 4) as! i32;
    }

    var local_a = X64Asm { isa: ((tag & 31) >> 1) as i32, has_hw_caps: true, small: (tag & 0x40) != 0, streaming: true, native_program: !library, implicit_guards: implicit_guards, implicit_guards64: implicit_guards64, baseline: baseline, .. };
    local_a.compress = (tag & 0x800) != 0;
    local_a.trusted64 = (tag & 0x2000) != 0;
    local_a.import_ref_state = if (tag & 0x1000) != 0 { 2 } else { 1 };
    if library { local_a.profile_base = 24; }
    let registers = (tag & X64_TAG_REGISTERS) != 0;
    if registers { x64_use_library_registers(local_a); }
    if !baseline && static_table0_ok {
        x64_init_static_table0(local_a, m, true);
    }
    var vectors: u32[>..] = [];
    let scalar_end = segment_base(local_a, m) + ((m.elements.len + m.data.len) as u32);
    var context_bytes = x64_global_layout(m, if library { 128 } else { CTX_BYTES as u32 }, scalar_end, vectors);
    if m.memories.len > 1 {
        context_bytes += 24 * (m.memories.len as u32);
        local_a.extra_end = (context_bytes as i32) - 24;
    }

    let initial_work = state.type_work_left;

    let total_funcs = wdec::mod_total_funcs(m);
    var guard_funcs: GuardFuncInfo[>..] = [];
    guard_funcs.resize(total_funcs, GuardFuncInfo {});
    for gi in 0..nguards {
        let gp = guards_off + 4 + gi * 12;
        let fidx = binary::u32le(meta, gp) as i64;
        let gidx = binary::u32le(meta, gp + 4) as! i32;
        let gfl = binary::u32le(meta, gp + 8);
        if fidx >= 0 && fidx < total_funcs {
            guard_funcs[fidx] = GuardFuncInfo {
                global_idx: gidx,
                is64: (gfl & 1) != 0,
                is_void: (gfl & 2) != 0,
            };
        }
    }
    var mpos = guards_off + 4 + nguards * 12;

    // Pre-allocate global symbol IDs shared with x64_merge_parallel_chunks:
    //   0..total_funcs-1:           func_lbls
    //   total_funcs..2*total_funcs: fast_lbls
    //   base_sym + 0..7:            traps (bounds, overflow, divide, table_bounds, bad_call, unreachable, invalid_conversion, unaligned)
    //   base_sym + 8:               memcpy_lbl
    //   base_sym + 9:               memory.grow
    //   base_sym + 10:              memset_lbl
    //   base_sym + 11:              memmove_lbl
    //   base_sym + 12:              library stack exhaustion (cdylib only)
    //   base_chk + 0..159:          small_chk_base (when local_a.small && memories > 0)
    //   base_dispatch + 0..ntypes:  dispatch[ty]
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(x64_new_label(local_a)); }
    var fast_lbls: i64[>..] = [];
    for _ in 0..total_funcs { let _ = x64_new_label(local_a); }
    fast_lbls.resize(total_funcs, -1);
    var direct_tails = false; // return_call edges were resolved by the main thread
    if library {
        if !baseline {
            if mpos + 4 > meta.len { return false; }
            let n_fast = binary::u32le(meta, mpos) as i64; mpos += 4;
            if mpos + n_fast * 4 > meta.len { return false; }
            for _ in 0..n_fast {
                let fidx = binary::u32le(meta, mpos) as i64; mpos += 4;
                if fidx >= 0 && fidx < total_funcs { fast_lbls[fidx] = total_funcs + fidx; }
            }
            if mpos + 4 > meta.len { return false; }
            let n_stable = binary::u32le(meta, mpos) as i64; mpos += 4;
            if mpos + n_stable * 4 > meta.len { return false; }
            if n_stable > 0 {
                local_a.stable_pairs.resize(total_funcs, false);
                for _ in 0..n_stable {
                    let fidx = binary::u32le(meta, mpos) as i64; mpos += 4;
                    if fidx >= 0 && fidx < total_funcs { local_a.stable_pairs[fidx] = true; }
                }
            }
            if mpos + 4 > meta.len { return false; }
            let n_checked = binary::u32le(meta, mpos) as i64; mpos += 4;
            if mpos + n_checked * 4 > meta.len { return false; }
            if n_checked > 0 {
                local_a.checked_leaves.resize(total_funcs, false);
                for _ in 0..n_checked {
                    let fidx = binary::u32le(meta, mpos) as i64; mpos += 4;
                    if fidx >= 0 && fidx < total_funcs { local_a.checked_leaves[fidx] = true; }
                }
            }
            if mpos + 4 > meta.len { return false; }
            let n_num = binary::u32le(meta, mpos) as i64; mpos += 4;
            if mpos + n_num * 16 > meta.len { return false; }
            if n_num > 0 {
                local_a.numeric_leaves.resize(total_funcs, X64NumericLeaf {});
                for _ in 0..n_num {
                    let fidx = binary::u32le(meta, mpos) as i64;
                    let nstart = binary::u32le(meta, mpos + 4);
                    let nlen = binary::u16le(meta, mpos + 8);
                    let nres = binary::u16le(meta, mpos + 10);
                    let nxmm = binary::u16le(meta, mpos + 12);
                    let npair = meta[mpos + 14];
                    let nfl = meta[mpos + 15];
                    mpos += 16;
                    if fidx >= 0 && fidx < total_funcs {
                        local_a.numeric_leaves[fidx] = X64NumericLeaf {
                            start: nstart, len: nlen, reserve: nres, xmm_len: nxmm, pair_len: npair,
                            clamp_f64: (nfl & 1) != 0, sum_squares: (nfl & 2) != 0,
                            preserves_high_xmm: (nfl & 4) != 0,
                        };
                    }
                }
            }
            if mpos + 4 > meta.len { return false; }
            let ncode_len = binary::u32le(meta, mpos) as i64; mpos += 4;
            if mpos + ncode_len > meta.len { return false; }
            if ncode_len > 0 {
                local_a.numeric_code.append(meta[mpos..mpos + ncode_len]);
                mpos += ncode_len;
            }
        }
    } else {
        for bi in 0..m.bodies.len {
            let fidx = (m.imported_funcs as i64) + bi;
            let ty = m.subtypes[m.functions[bi]];
            if !vs_is_fast_sig(m, ty) { continue; }
            fast_lbls[fidx] = total_funcs + fidx;
        }
        if mpos + 4 > meta.len { return false; }
        let n_slow = binary::u32le(meta, mpos); mpos += 4;
        if n_slow != TAILS_UNKNOWN {
            if mpos + (n_slow as i64) * 4 > meta.len { return false; }
            direct_tails = true;
            for _ in 0..n_slow {
                let bi = binary::u32le(meta, mpos) as i64; mpos += 4;
                if bi < m.bodies.len { fast_lbls[(m.imported_funcs as i64) + bi] = -1; }
            }
        }
    }
    let traps = X64Traps {
        bounds: x64_new_label(local_a),
        overflow: x64_new_label(local_a),
        divide: x64_new_label(local_a),
        table_bounds: x64_new_label(local_a),
        bad_call: x64_new_label(local_a),
        unreachable: x64_new_label(local_a),
        invalid_conversion: x64_new_label(local_a),
        unaligned: x64_new_label(local_a),
    };
    let memcpy_sym = x64_new_label(local_a);
    let mem_grow_sym = x64_new_label(local_a);
    let memset_sym = x64_new_label(local_a);
    let memmove_sym = x64_new_label(local_a);
    // The stack floor applies to both register and stack entries.
    let stack_trap = if library { x64_new_label(local_a) } else { -1 };
    if local_a.small && m.memories.len > 0 {
        local_a.small_chk_base = x64_new_label(local_a);
        for _ in 1..VS_SMALL_CHK_COUNT { let _ = x64_new_label(local_a); }
        local_a.small_chk_used = [0, 0, 0];
    }
    let memcpy_lbl: i64 = if m.memories.len > 0 { memcpy_sym } else { -1 };
    let mem_grow_lbl: i64 = if m.memories.len > 0 { mem_grow_sym } else { -1 };
    let memset_lbl: i64 = if m.memories.len > 0 { memset_sym } else { -1 };
    let memmove_lbl: i64 = if m.memories.len > 0 { memmove_sym } else { -1 };
    var dispatch: i64[>..] = [];
    for _ in 0..m.subtypes.len { dispatch.push(x64_new_label(local_a)); }
    var register_dispatch: i64[>..] = [];
    for _ in 0..m.subtypes.len { register_dispatch.push(x64_new_label(local_a)); }

    var all_cold_stubs = ColdStubPool {
        allow_traps: !library && !baseline,
        traps_unreachable: traps.unreachable,
        memcpy_lbl: memcpy_lbl,
        memset_lbl: memset_lbl,
        memmove_lbl: memmove_lbl,
        mem_grow_lbl: mem_grow_lbl,
        ..
    };
    var segments: i64[>..] = [];
    segments.resize(m.elements.len + m.data.len, 0);

    var chunk_locals: i64 = 0;
    var chunk_insns: i64 = 0;
    let mod_locs = m.local_types.len;
    let mod_insns = m.insns.len;
    let mod_offs = m.insn_offsets.len;
    let mod_u32 = m.u32_pool.len;
    var body_ids: u32[>..] = [];
    var body_fn_offs: u32[>..] = [];
    var body_fast_offs: u32[>..] = [];
    var worker_vs = X64VState {};
    var worker_sc = VsInitScratch {};
    var fold = FoldState {};
    var fold_values = TidyValues {};
    var fold_plan: u8[>..] = [];
    var fold_dead: bool[>..] = [];
    var fold_out: wdec::Instruction[>..] = [];
    // Loops go through the optimizing generator, in a large program only those that are likely to take much of the time.
    let use_ssa = registers || !library && direct_tails && ssa_program(local_a, m);
    var ssa = Ssa {};
    // Functions with loops have a register entry even if the other generator cannot make one for their type. Only the
    // optimizing generator calls it.
    var reg_lbls: i64[>..] = [];
    reg_lbls.append(fast_lbls);
    if use_ssa {
        for bi in 0..m.bodies.len {
            let fidx = (m.imported_funcs as i64) + bi;
            let ty = m.subtypes[m.functions[bi]];
            let same = if canon[bi] >= 0 { canon[bi] as i64 } else { bi };
            if registers && ssa_signature(m, ty, SSA_LIBRARY_RESULTS) || !library && live_funcs[same] & LIVE_LOOP != 0 && !vs_is_fast_sig(m, ty) && ssa_signature(m, ty, 5) { reg_lbls[fidx] = total_funcs + fidx; }
        }
    }

    for bi in 0..m.bodies.len {
        if (owner[bi] as i64) != piece { continue; }
        m.saw_data_count_op = false;
        let locals_before = chunk_locals;
        let insns_before = chunk_insns;
        let want_compile = live_funcs[bi] != 0 && canon[bi] == (bi as i32);
        var status: u8 = wval::SV_FALLBACK;
        if want_compile {
            m.local_types.resize(mod_locs, wtype::ValType {});
            m.insns.resize(mod_insns, wdec::Instruction {});
            m.insn_offsets.resize(mod_offs, 0);
            m.u32_pool.resize(mod_u32, 0);
            m.catches.clear();
            m.resume_handlers.clear();
            m.budget = wdec::DecodeBudget {};
            m.saw_gc_op = false;
            m.saw_cont_op = false;
            m.saw_host_tail = false;
            status = wval::sv_validate_and_decode_body(raw, m, feats, lims, bi, ctx, chunk_locals, chunk_insns);
        } else {
            status = wval::sv_validate_body(raw, m, feats, lims, bi, ctx, chunk_locals, chunk_insns);
        }
        let sv_fast_ok = status == wval::SV_OK && (!ctx.saw_tail || (direct_tails && !ctx.saw_indirect_tail)) && !m.saw_data_count_op;
        if sv_fast_ok {
            let nparams = m.subtypes[m.functions[bi]].len1;
            if nparams + (chunk_locals - locals_before) > lims.max_locals {
                return false;
            }
            m.bodies[bi].needs_stack_restore = ctx.needs_stack_restore;
            m.bodies[bi].has_deep_return = ctx.has_deep_return;
            m.bodies[bi].maximum_nesting = ctx.maximum_nesting;
            m.bodies[bi].stack_peak = ctx.stack_peak;
            if !want_compile { continue; }
        } else if !library {
            return false;
        } else {
            chunk_locals = locals_before;
            chunk_insns = insns_before;
            m.local_types.resize(mod_locs, wtype::ValType {});
            m.insns.resize(mod_insns, wdec::Instruction {});
            m.insn_offsets.resize(mod_offs, 0);
            m.u32_pool.resize(mod_u32, 0);
            m.catches.clear();
            m.resume_handlers.clear();
            m.budget = wdec::DecodeBudget {};
            m.saw_gc_op = false;
            m.saw_cont_op = false;
            m.saw_host_tail = false;
            var tmp_locs: i64 = 0;
            let eb = wdec::decode_single_body_into(raw, feats, lims, m, bi, tmp_locs, false);
            let berr = wdec::budget_error(m.budget);
            if !wtype::err_is_ok(eb) || !wtype::err_is_ok(berr)
                || m.saw_gc_op || m.saw_cont_op || m.saw_host_tail {
                return false;
            }
            // Fallback validation for bodies with complex ops.
            if !state_ready {
                let sections = wval::validate_module_sections(m,feats,raw,state,lims);
                if !wtype::err_is_ok(sections) { return false; }
                state_ready = true;
            }
            let nparams = m.subtypes[m.functions[bi]].len1;
            if nparams + tmp_locs > lims.max_locals || m.saw_data_count_op {
                return false;
            }
            state.vector_ops.clear();
            let checked = wval::validate_function_body(m,feats,lims,bi,state);
            if !wtype::err_is_ok(checked) { return false; }
            for ip in state.vector_ops { m.insns[ip].aux = 1; }
            m.bodies[bi].needs_stack_restore = state.needs_stack_restore;
            m.bodies[bi].has_deep_return = state.has_deep_return;
            m.bodies[bi].maximum_nesting = state.current.maximum_nesting;
            m.bodies[bi].stack_peak = state.current.stack_peak;
            chunk_locals += tmp_locs;
            chunk_insns += m.budget.instructions;
            if !want_compile { continue; }
        }
        let lean = registers && live_funcs[bi] & LIVE_LOOP != 0 || use_ssa && (if deep { ssa_worth(m, bi) } else { live_funcs[bi] & LIVE_LOOP != 0 });
        if !baseline && local_a.small { let _ = x64_scalarize_body(m, bi, false); }
        else if !baseline && library {
            let _ = x64_library_body(m, bi, false, deep, fold, fold_values, fold_plan, fold_dead, fold_out);
        }
        else if !baseline {
            let _ = x64_simplify_body(m, bi, false, deep || lean, fold, fold_plan, fold_dead, fold_out, lean);
            if !lean { let _ = x64_lane_body(m, bi); }
        }
        let fidx = (m.imported_funcs as i64) + bi;
        let register = reg_lbls[fidx];
        // What the main thread has noted of the short functions in a library holds for the code of the other generator.
        let leave = library && (fast_lbls[fidx] >= 0 || x64_any_sums_calls(local_a, m, bi));
        let hold = registers && !implicit_guards && register >= 0 && x64_holds_registers(local_a, worker_vs, m, bi);
        if lean && !leave && !hold && register >= 0 && !x64_replaces_loop(local_a, m, bi)
            && ssa_body(ssa, local_a, m, bi, func_lbls, reg_lbls, traps, all_cold_stubs, stack_trap, library, register_dispatch) {
            body_ids.push(bi as u32);
            body_fn_offs.push(local_a.labels[func_lbls[fidx]] as u32);
            body_fast_offs.push(local_a.labels[register] as u32);
            continue;
        }
        if register >= 0 && fast_lbls[fidx] < 0 && !hold { ssa_register_entry(reg_lbls, local_a, m, fidx, func_lbls[fidx], library, if registers { 2 } else { 0 }); }
        if fast_lbls[fidx] < 0 { x64_align_entry(local_a); }
        let entry = fast_lbls[fidx];
        let stack_entry = func_lbls[fidx];
        if hold {
            fast_lbls[fidx] = x64_new_label(local_a);
            func_lbls[fidx] = x64_new_label(local_a);
            local_a.free_r13_r14 = false;
        }
        let ce = x64_compile_func(local_a, m, bi, func_lbls, traps, grow_guards, dispatch, null, vectors,
            -1, -1, [], false, -1, [], segments, 0, traps.bounds, [], false, stack_trap, false,
            guard_funcs, false, &all_cold_stubs, [], fast_lbls, -1, &worker_vs, &worker_sc);
        if !wtype::err_is_ok(ce) {
            return false;
        }
        if hold {
            local_a.free_r13_r14 = true;
            x64_hold_registers(local_a, register, fast_lbls[fidx]);
            fast_lbls[fidx] = entry;
            func_lbls[fidx] = stack_entry;
            ssa_stack_entry(reg_lbls, local_a, m, fidx, stack_entry, true);
        }
        body_ids.push(bi as u32);
        body_fn_offs.push(local_a.labels[func_lbls[fidx]] as u32);
        body_fast_offs.push(if register >= 0 { local_a.labels[register] as u32 } else { 0xFFFFFFFF });
    }

    m.local_types.resize(mod_locs, wtype::ValType {});
    m.insns.resize(mod_insns, wdec::Instruction {});
    m.insn_offsets.resize(mod_offs, 0);
    m.u32_pool.resize(mod_u32, 0);

    if all_cold_stubs.guards.len > 0 || all_cold_stubs.traps.len > 0 || all_cold_stubs.calls.len > 0 {
        vs_emit_cold_stubs(local_a, all_cold_stubs);
    }

    var ext_pos: u32[>..] = [];
    var ext_sym: u32[>..] = [];
    var ext_kind: u32[>..] = [];
    for fx in local_a.fixups {
        if fx.kind == 0 {
            let target_off = local_a.labels[fx.label];
            if target_off >= 0 {
                x64_patch_i32_at(local_a.code, fx.pos, (target_off - (fx.pos + 4)) as! i32);
            } else {
                ext_pos.push(fx.pos as u32);
                ext_sym.push(fx.label as u32);
                ext_kind.push(0);
            }
        } else if fx.kind == 4 {
            let target_off = local_a.labels[fx.label];
            x64_patch_i32_at(local_a.code, fx.pos, (target_off - fx.pos) as! i32);
        } else {
            ext_pos.push(fx.pos as u32);
            ext_sym.push(fx.label as u32);
            ext_kind.push(fx.kind as u32);
        }
    }

    out.append(local_a.code);
    out.append(local_a.rodata);
    let functions_at = out.len;
    out.resize(functions_at + (body_ids.len + ext_pos.len) * 12, 0);
    var wp = functions_at;
    for i in 0..body_ids.len {
        let u0 = body_ids[i];
        let u1 = body_fn_offs[i];
        let u2 = body_fast_offs[i];
        out[wp] = u0 as! u8; out[wp + 1] = (u0 >> 8) as! u8; out[wp + 2] = (u0 >> 16) as! u8; out[wp + 3] = (u0 >> 24) as! u8;
        out[wp + 4] = u1 as! u8; out[wp + 5] = (u1 >> 8) as! u8; out[wp + 6] = (u1 >> 16) as! u8; out[wp + 7] = (u1 >> 24) as! u8;
        out[wp + 8] = u2 as! u8; out[wp + 9] = (u2 >> 8) as! u8; out[wp + 10] = (u2 >> 16) as! u8; out[wp + 11] = (u2 >> 24) as! u8;
        wp += 12;
    }
    for i in 0..ext_pos.len {
        let u0 = ext_pos[i];
        let u1 = ext_sym[i];
        let u2 = ext_kind[i];
        out[wp] = u0 as! u8; out[wp + 1] = (u0 >> 8) as! u8; out[wp + 2] = (u0 >> 16) as! u8; out[wp + 3] = (u0 >> 24) as! u8;
        out[wp + 4] = u1 as! u8; out[wp + 5] = (u1 >> 8) as! u8; out[wp + 6] = (u1 >> 16) as! u8; out[wp + 7] = (u1 >> 24) as! u8;
        out[wp + 8] = u2 as! u8; out[wp + 9] = (u2 >> 8) as! u8; out[wp + 10] = (u2 >> 16) as! u8; out[wp + 11] = (u2 >> 24) as! u8;
        wp += 12;
    }
    binary::write_u64le(out, chunk_locals as u64);
    binary::write_u64le(out, chunk_insns as u64);
    binary::write_u64le(out, (initial_work - state.type_work_left) as u64);
    for used in local_a.small_chk_used { binary::write_u64le(out, used); }
    let flags: u32 = (if all_cold_stubs.memcpy_used { 2 } else { 0 })
        | (if all_cold_stubs.mem_grow_used { 4 } else { 0 })
        | (if all_cold_stubs.memset_used { 8 } else { 0 })
        | (if all_cold_stubs.memmove_used { 16 } else { 0 });
    binary::write_u32le(out, flags);
    binary::write_u32le(out, body_ids.len as u32);
    binary::write_u32le(out, local_a.code.len as u32);
    binary::write_u32le(out, local_a.rodata.len as u32);
    binary::write_u32le(out, ext_pos.len as u32);
    return true;
}

// Compiles pieces with the other lanes until none is left. Linking an executable calls this after the support code,
// which the main thread compiles while the others have already started.
fn x64_finish_pieces(m: const wdec::Module&, given: X64ParallelBlobs&?) -> bool {
    let blobs = given;
    if !blobs { return true; }
    if !blobs.waiting { return blobs.ok; }
    blobs.waiting = false;
    blobs.ok = x64_aot_lane(blobs.handle, m.bytes, blobs.tag, blobs.data, blobs.ends);
    if blobs.workers.len > 0 && !wtype::join_blob_workers(blobs.workers) { blobs.ok = false; }
    blobs.workers.clear();
    return blobs.ok;
}

fn x64_close_pieces(blobs: X64ParallelBlobs&) {
    if blobs.workers.len > 0 { let _ = wtype::join_blob_workers(blobs.workers); }
    if blobs.handle > 0 { let _ = wtype::blob_close(blobs.handle); }
    var none: u64[0] = [];
    if blobs.queue > 0 { let _ = wtype::map_close(none[..], blobs.queue); }
}

fn compile_x64_elf_parallel(m: const wdec::Module&, guards: bool, support: const u8[:], process_lib: const u8[:], blobs: X64ParallelBlobs&, out: u8[>..]&, isa: i32, library: bool, small: bool = false, compress: bool = false, typed_callbacks: bool = false, baseline: bool = false) -> wtype::Error {
    compile_x64_with_linker(m,library,guards,support,process_lib,null,out,"","",false,false,small,&blobs,[],isa,null,false,[],null,compress,typed_callbacks,baseline,x64_finish_pieces,x64_no_import)
}

fn x64_parse_jobs(s: const u8[:]) -> i64 {
    var i: i64 = 0;
    if s.len > 0 && s[0] == '+' { i = 1; }
    var v: i64 = 0;
    while i < s.len {
        let c = s[i];
        if c < '0' || c > '9' { return 0; }
        v = v * 10 + ((c - '0') as i64);
        if v > 256 { return 256; }
        i += 1;
    }
    return v;
}

// Modules from this many bytes on compile function by function on several
// threads. That is faster on one thread too, but costs a little to set up.
fn parallel_bytes(options: const Options&, x64: bool) -> i64 {
    if options.cdylib { return 65536; }
    // The optimizing generator takes the most time, so it gains the soonest.
    return if x64 && !options.baseline && !options.small { 8192 } else { 16384 };
}

// Fast single-pass parallel validate + decode + x64 emit for standalone modules.
// Returns (handled, err). When handled == false, caller falls back cleanly to sequential decode+validate+emit.
fn try_compile_x64_parallel(
    raw: const u8[:],
    options: const Options&,
    argv: u8[:][:],
    init_export: const u8[:],
    support: const u8[:],
    process_lib: const u8[:],
    out: u8[>..]&,
    m_out: wdec::Module&,
    isa: i32,
) -> bool, wtype::Error {
    if options.debug || options.spectre || options.whole_program
        || options.generate != 0 || options.profile != 0 || raw.len < parallel_bytes(options, true) {
        return false, wtype::err_ok();
    }
    var graphs = !options.baseline && !options.small;
    var avail = wtype::map_available();
    var lanes: i64 = if avail > 0 { avail } else { 1 };
    let req = if options.jobs != 0 { x64_parse_jobs(argv[options.jobs]) } else { 0 };
    if req > 0 {
        if req < lanes { lanes = req; }
    } else {
        let cap = if avail > 10 { (if raw.len >= 4000000 { (if avail > 16 { 16 } else { avail }) } else if raw.len >= 1500000 { 10 } else { 8 }) } else { avail };
        // In a larger program the optimizing generator still takes about as long as in one of X64_DEEP_BYTES.
        var target = if graphs { min(raw.len, X64_DEEP_BYTES) / 32768 + 1 } else { 0 };
        target = max(target, raw.len / 131072);
        if target < 2 { target = 2; }
        if target > cap { target = cap; }
        if target < lanes { lanes = target; }
    }
    if lanes > X64_LANES { lanes = X64_LANES; }

    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    let ed = wdec::decode_module_opt(raw, feats, lims, m_out, true);
    if !wtype::err_is_ok(ed) { return false, wtype::err_ok(); }
    if m_out.tags.len != 0 || m_out.imported_tags != 0 || m_out.bodies.len < 16 {
        return false, wtype::err_ok();
    }
    if options.cdylib && (m_out.memories.len > 1 || m_out.imported_memories > 0 ||
        m_out.saw_gc_op || m_out.saw_cont_op) { return false, wtype::err_ok(); }
    for el in m_out.elements {
        if el.mode == wdec::SegmentModeKind.Passive { return false, wtype::err_ok(); }
    }
    for d in m_out.data {
        if d.mode == wdec::SegmentModeKind.Passive { return false, wtype::err_ok(); }
    }
    if lanes > m_out.bodies.len { lanes = m_out.bodies.len; }
    if lanes < 1 { lanes = 1; }

    m_out.bytes.append(raw);
    if init_export.len > 0 {
        if m_out.has_start { return false, wtype::err_ok(); }
        for ex in m_out.exports {
            if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(m_out, ex.name) == init_export {
                m_out.has_start = true;
                m_out.start_func = ex.index;
                break;
            }
        }
        if !m_out.has_start { return false, wtype::err_ok(); }
    }
    var st = wval::ValState {};
    let es = wval::validate_module_sections(m_out, feats, raw, st, lims);
    if !wtype::err_is_ok(es) { return false, wtype::err_ok(); }

    let guards = options.guards;
    var sparse_host = false;
    if !options.cdylib && guards && supports_memory_workers(process_lib) {
        for imp in m_out.imports {
            if (imp.kind == wdec::ImportKindTag.Func || imp.kind == wdec::ImportKindTag.ExactFunc)
                && wdec::mod_slice(m_out, imp.module_span) == "env" {
                let nm = wdec::mod_slice(m_out, imp.name_span);
                if nm == "wt_store_enter" || nm == "wt_cli_input" { sparse_host = true; break; }
            }
        }
    }
    let precommit_host = guards && sparse_host;
    var lazy_sparse = false;
    if !options.cdylib && !precommit_host && m_out.memories.len > 0 {
        let sh = m_out.memories[0].page_size_log2;
        var mp: u64 = (67108864 as u64) >> sh;
        if m_out.memories[0].limits.has_max {
            mp = m_out.memories[0].limits.max;
            let cap = (if sparse_host { 549755813888 as u64 } else { 8796093022208 as u64 }) >> sh;
            if mp > cap { mp = cap; }
        }
        if m_out.memories[0].limits.min > mp { mp = m_out.memories[0].limits.min; }
        if (mp << sh) >= 67108864 { lazy_sparse = true; }
    }
    let view_worker = x64_view_worker_index(m_out, options.cdylib, guards, process_lib);
    let implicit_guards = view_worker < 0 && (!options.cdylib || guards) && !options.spectre && !sparse_host
        && m_out.imported_memories == 0 && m_out.memories.len > 0
        && !m_out.memories[0].shared
        && m_out.memories[0].index_type == wtype::IndexType.I32
        && m_out.memories[0].page_size_log2 == 16;
    let implicit_guards64 = view_worker < 0 && !options.cdylib && !options.spectre && !sparse_host
        && m_out.imported_memories == 0 && m_out.memories.len > 0
        && !m_out.memories[0].shared
        && m_out.memories[0].index_type == wtype::IndexType.I64
        && m_out.memories[0].page_size_log2 == 16;
    let grow_guards = (guards || lazy_sparse || implicit_guards || implicit_guards64) && !precommit_host;
    let baseline = options.baseline;
    let static_t0 = !baseline && x64_table0_immutable_raw(raw, m_out);
    // Precompute live (+ has_imp_ref), canon, owner, and guard_funcs ONCE on main thread.
    var blobs = X64ParallelBlobs {};
    defer x64_close_pieces(blobs);
    var has_imp_ref = false;
    var tails: TailEdge[>..] = [];
    var busy: BusyBody[>..] = [];
    var edges: CallEdge[>..] = [];
    let tails_known = x64_compute_live_raw_imp(raw, m_out, blobs.live, has_imp_ref, tails, busy, edges);
    let registers = options.cdylib && !baseline && !options.small && x64_library_memory(m_out);
    if options.cdylib { graphs = registers; }
    if registers {
        x64_pick_called(m_out, blobs.live, edges, if tails_known { CALLED_SHARE } else { 0 });
        x64_pick_busy(blobs.live, busy, true, BUSY_LIBRARY);
    } else if !options.cdylib && raw.len > X64_DEEP_BYTES { x64_pick_busy(blobs.live, busy); }
    let tag = (if implicit_guards64 && x64_trusted_memory { 0x2000 } else { 0 }) | (if has_imp_ref { 0x1000 } else { 0 }) | (if options.compress { 0x800 } else { 0 }) | (if static_t0 { 0x400 } else { 0 }) | (if implicit_guards64 { 0x200 } else { 0 }) | (if baseline { 0x100 } else { 0 }) | (if implicit_guards { 0x80 } else { 0 }) | (if options.small { 0x40 } else { 0 }) | (if options.cdylib { 0x20 } else { 0 }) | ((isa as i64) << 1) | (if grow_guards { 1 } else { 0 })
        | (if registers { X64_TAG_REGISTERS } else { 0 });
    x64_compute_canon_raw(raw, m_out, blobs.live, blobs.canon);
    var owner: i32[>..] = [];
    let pieces = x64_piece_count(m_out, blobs.live, blobs.canon, graphs);
    x64_contiguous_assign(m_out, pieces, owner, blobs.live, blobs.canon, graphs);
    var order: u32[>..] = [];
    x64_piece_order(m_out, owner, pieces, blobs.live, blobs.canon, graphs, order);
    if lanes > pieces { lanes = pieces; }
    var guard_funcs: GuardFuncInfo[>..] = [];
    var dummy_a = X64Asm { isa: isa, small: options.small, native_program: !options.cdylib, .. };
    var main_vectors: u32[>..] = [];
    let scalar_end = segment_base(dummy_a, m_out) + ((m_out.elements.len + m_out.data.len) as u32);
    let _ = x64_global_layout(m_out, if options.cdylib { 128 } else { CTX_BYTES as u32 }, scalar_end, main_vectors);
    x64_scan_guard_funcs_streaming(raw, feats, lims, m_out, main_vectors, guard_funcs);
    let meta_start = m_out.bytes.len;
    m_out.bytes.append(blobs.live);
    for c in blobs.canon { binary::write_u32le(m_out.bytes, c as! u32); }
    for o in owner { binary::write_u32le(m_out.bytes, o as! u32); }
    var nguards: u32 = 0;
    for gf in guard_funcs { if gf.global_idx >= 0 { nguards += 1; } }
    binary::write_u32le(m_out.bytes, nguards);
    for gf, fidx in guard_funcs {
        if gf.global_idx >= 0 {
            binary::write_u32le(m_out.bytes, fidx as u32);
            binary::write_u32le(m_out.bytes, gf.global_idx as! u32);
            let gfl: u32 = (if gf.is64 { 1 } else { 0 }) | (if gf.is_void { 2 } else { 0 });
            binary::write_u32le(m_out.bytes, gfl);
        }
    }
    if options.cdylib && !baseline {
        let total_funcs = wdec::mod_total_funcs(m_out);
        var main_fast: i64[>..] = [];
        main_fast.resize(total_funcs, -1);
        x64_scan_library_leaves(dummy_a, raw, feats, m_out, main_fast);
        var n_fast: u32 = 0;
        for fl in main_fast { if fl >= 0 { n_fast += 1; } }
        binary::write_u32le(m_out.bytes, n_fast);
        for fl, fidx in main_fast { if fl >= 0 { binary::write_u32le(m_out.bytes, fidx as u32); } }
        var n_stable: u32 = 0;
        for sp_v in dummy_a.stable_pairs { if sp_v { n_stable += 1; } }
        binary::write_u32le(m_out.bytes, n_stable);
        for sp_v, fidx in dummy_a.stable_pairs { if sp_v { binary::write_u32le(m_out.bytes, fidx as u32); } }
        var n_checked: u32 = 0;
        for ck_v in dummy_a.checked_leaves { if ck_v { n_checked += 1; } }
        binary::write_u32le(m_out.bytes, n_checked);
        for ck_v, fidx in dummy_a.checked_leaves { if ck_v { binary::write_u32le(m_out.bytes, fidx as u32); } }
        var n_num: u32 = 0;
        for nl in dummy_a.numeric_leaves {
            if nl.len > 0 || nl.preserves_high_xmm { n_num += 1; }
        }
        binary::write_u32le(m_out.bytes, n_num);
        for nl, fidx in dummy_a.numeric_leaves {
            if nl.len > 0 || nl.preserves_high_xmm {
                binary::write_u32le(m_out.bytes, fidx as u32);
                binary::write_u32le(m_out.bytes, nl.start);
                binary::write_u16le(m_out.bytes, nl.len);
                binary::write_u16le(m_out.bytes, nl.reserve);
                binary::write_u16le(m_out.bytes, nl.xmm_len);
                m_out.bytes.push(nl.pair_len);
                let nfl: u8 = (if nl.clamp_f64 { 1 } else { 0 })
                    | (if nl.sum_squares { 2 } else { 0 })
                    | (if nl.preserves_high_xmm { 4 } else { 0 });
                m_out.bytes.push(nfl);
            }
        }
        binary::write_u32le(m_out.bytes, dummy_a.numeric_code.len as u32);
        if dummy_a.numeric_code.len > 0 { m_out.bytes.append(dummy_a.numeric_code); }
    }
    if !options.cdylib {
        var slow: u32[>..] = [];
        x64_slow_tail_bodies(m_out, tails, !baseline && !has_imp_ref, slow);
        binary::write_u32le(m_out.bytes, if tails_known { slow.len as u32 } else { TAILS_UNKNOWN });
        if tails_known { for bi in slow { binary::write_u32le(m_out.bytes, bi); } }
    }
    for piece in order { binary::write_u32le(m_out.bytes, piece); }
    if lanes > 1 {
        blobs.queue = wtype::map_open([], pieces, 1);
        if blobs.queue <= 0 { lanes = 1; }
    }
    binary::write_u32le(m_out.bytes, pieces as u32);
    binary::write_u64le(m_out.bytes, blobs.queue as! u64);
    let meta_len = (m_out.bytes.len - meta_start) as u32;
    binary::write_u32le(m_out.bytes, meta_len);

    blobs.pieces = pieces;
    blobs.tag = tag;
    if lanes > 1 {
        blobs.lanes = lanes;
        blobs.handle = wtype::spawn_blob_workers(m_out.bytes, tag, lanes, blobs.workers, X64_LANES + pieces - lanes);
    }
    // An executable links its support code first, see x64_finish_pieces. A library reports errors in functions before others.
    // So does an executable without an entry, which cannot be linked.
    var entry = m_out.has_start;
    for ex in m_out.exports { if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(m_out, ex.name) == "_start" { entry = true; } }
    if (options.cdylib || !entry) && !x64_finish_pieces(m_out, &blobs) { return false, wtype::err_ok(); }

    // Run standard native module/export/entry admission checks.
    check_native_module(options, m_out);
    if options.cdylib {
        var msg: u8[>..] = [];
        if callback_error(options,m_out,msg) { return false, wtype::err_ok(); }
    } else { check_standalone_imports(options, m_out, process_lib); }
    for ex in m_out.exports {
        if ex.kind == wtype::ExternalKind.Memory && library_role(wdec::mod_slice(m_out, ex.name)) == VIEW_RW {
            return false, wtype::err_ok();
        }
        if ex.kind == wtype::ExternalKind.Table || ex.kind == wtype::ExternalKind.Tag {
            return false, wtype::err_ok();
        }
    }
    if !options.cdylib { check_entry(options, m_out); }

    let ce = compile_x64_elf_parallel(m_out, guards, support, process_lib, blobs, out, isa, options.cdylib, options.small, options.compress, options.typed_callbacks, baseline);
    if !x64_finish_pieces(m_out, &blobs) { out.clear(); return false, wtype::err_ok(); }
    m_out.bytes.resize(raw.len, 0);

    // The module-wide budgets cover all pieces.
    var total_params: i64 = 0;
    for bi in 0..m_out.bodies.len {
        total_params += m_out.subtypes[m_out.functions[bi]].len1;
    }
    if options.cdylib && st.type_work_left < blobs.type_work { return false, wtype::err_ok(); }
    if total_params + blobs.locals > lims.max_total_locals || m_out.budget.instructions + blobs.instructions > lims.max_instructions {
        out.clear();
        return false, wtype::err_ok();
    }
    return true, ce;
}

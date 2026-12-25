namespace waot;

import std;
import binary;
import types.error;
import types.features;
import types.types;
import types.parallel;
import decode.module;
import decode.decoder;
import validate.validator;
import validate.streaming;
import aot.native_guards;
import aot.options;
import aot.standalone_imports;
import aot.library;
import aot.pgo;
import aot.guest_dwarf;
import aot.a64_asm;
import aot.a64_codegen;
import aot.x64_dce;
import aot.x64_inline;
import aot.x64_parallel;

const A64_JOB: i64 = 0x20000;

fn a64_patch_word_local(a: A64Asm&, fx: A64Fixup, target: i64) -> bool {
    let range: i64 = if fx.kind >= 2 { 262144 } else { 33554432 };
    let diff = target - fx.word_idx;
    if diff < -range || diff >= range { return false; }
    let d32 = (diff as! i32) as! u32;
    if fx.kind == 0 {
        a.words[fx.word_idx] = 0x14000000 | (d32 & 0x03FFFFFF);
    } else if fx.kind == 1 {
        a.words[fx.word_idx] = 0x94000000 | (d32 & 0x03FFFFFF);
    } else if fx.kind == 2 {
        a.words[fx.word_idx] = 0x54000000 | ((d32 & 0x7FFFF) << 5) | (fx.cond as u32);
    } else {
        a.words[fx.word_idx] = (a.words[fx.word_idx] & 0xFF00001F) | ((d32 & 0x7FFFF) << 5);
    }
    return true;
}

// Worker routine: take pieces of the module until none is left, validate and
// decode their bodies one by one, compile them for AArch64, patch the fixups
// within a body, and serialize everything into one chunk. The merge puts the
// bodies in module order, so who compiled which piece changes nothing.
fn a64_aot_worker(slot: i64, total_slots: i64, input: const u8[:], tag: i64, out: u8[>..]&) -> bool {
    out.clear();
    if input.len < 8 { out.push(0); return true; }
    let meta_len = binary::u32le(input, input.len - 4) as i64;
    if meta_len < 4 || meta_len + 4 > input.len { out.push(0); return true; }
    let split = input.len - 4 - meta_len;
    let raw = input[..split];
    // The metadata ends with the order of the pieces, their number and the
    // queue that the lanes share.
    if meta_len < 12 { out.push(0); return true; }
    let pieces = binary::u32le(input, input.len - 16) as i64;
    let queue = binary::u64le(input, input.len - 12) as! i64;
    if meta_len < 12 + pieces * 4 { out.push(0); return true; }
    let order = input[input.len - 16 - pieces * 4..input.len - 16];
    let meta = input[split..input.len - 16 - pieces * 4];

    let library = (tag & 1) != 0;
    let small = (tag & 2) != 0;
    let compress = (tag & 4) != 0;
    let implicit_g32 = (tag & 8) != 0;
    let implicit_g64 = (tag & 16) != 0;
    let macos = (tag & 32) != 0;
    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    var m = wdec::Module {};
    let ed_mod = wdec::decode_module_opt(raw, feats, lims, m, true);
    if !wtype::err_is_ok(ed_mod) { out.push(0); return true; }
    let nb = m.bodies.len;
    let need_meta = nb + nb * 4 + nb * 4 + 4;
    if meta.len < need_meta { out.push(0); return true; }
    let live_funcs = meta[0..nb];
    let canon_off = nb;
    let owner_off = canon_off + nb * 4;
    let guards_off = owner_off + nb * 4;
    let nguards = binary::u32le(meta, guards_off) as i64;
    if guards_off + 4 + nguards * 12 > meta.len { out.push(0); return true; }

    var canon: i32[>..] = [];
    canon.resize(nb, 0);
    var owner: i32[>..] = [];
    owner.resize(nb, 0);
    for bi in 0..nb {
        canon[bi] = binary::u32le(meta, canon_off + bi * 4) as! i32;
        owner[bi] = binary::u32le(meta, owner_off + bi * 4) as! i32;
    }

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

    var ctx = wval::FastValCtx {};
    var state = wval::ValState { collect_bounds: true, record_codegen: true, native_boxes: false, .. };
    if library {
        let sections = wval::validate_module_sections(m, feats, raw, state, lims);
        if !wtype::err_is_ok(sections) { out.push(0); return true; }
    } else {
        wval::sv_init_tables(m, ctx);
        ctx.vstack.resize(2048, 0);
    }
    let initial_work = state.type_work_left;

    var local_a = A64Asm { implicit_guards32: implicit_g32, implicit_guards64: implicit_g64, compress: compress, macos: macos, streaming: true, .. };
    if !library { local_a.extra_base = 8192; }
    if library { local_a.profile_base = 72; }

    // Pre-allocate global symbol IDs shared with a64_merge_parallel_chunks:
    //   0 .. total_funcs-1:                func_lbls
    //   total_funcs .. 2*total_funcs-1:    fast_lbls
    //   base_sym + 0..19:                  global_traps[0..19]
    //   base_sym + 20:                     global_mem_trap
    //   base_sym + 21:                     copy_sym
    //   base_sym + 22:                     fill_sym
    //   base_sym + 23 .. +25:              copy_mem0, fill_mem0, stack_chk
    //   base_sym + 26 .. +26+ntypes-1:     dispatch[ty]
    //   base_sym + 26+ntypes:              platform_call (macOS programs only)
    var func_lbls: i64[>..] = [];
    for _ in 0..total_funcs { func_lbls.push(a64_new_label(local_a)); }
    var fast_lbls: i64[>..] = [];
    for _ in 0..total_funcs { let _ = a64_new_label(local_a); }
    fast_lbls.resize(total_funcs, -1);
    for bi in 0..nb {
        let fidx = (m.imported_funcs as i64) + bi;
        let ft = m.subtypes[m.functions[bi]];
        if ft.len1 <= 8 && ft.len2 <= 1
            && a64_slots(m, ft.start1, ft.len1) == ft.len1
            && a64_slots(m, ft.start2, ft.len2) == ft.len2 {
            fast_lbls[fidx] = total_funcs + fidx;
        }
    }
    var global_traps: i64[20] = [0; 20];
    for ti in 0..20 { global_traps[ti] = a64_new_label(local_a); }
    let global_mem_trap = a64_new_label(local_a);
    var copy_sym = a64_new_label(local_a);
    var fill_sym = a64_new_label(local_a);
    var copy_mem0_sym = a64_new_label(local_a);
    var fill_mem0_sym = a64_new_label(local_a);
    var stack_chk_sym = a64_new_label(local_a);
    var dispatch: i64[>..] = [];
    for _ in 0..m.subtypes.len { dispatch.push(a64_new_label(local_a)); }
    if macos { local_a.platform_call = a64_new_label(local_a); }

    // Always emit traps via long `b.inv +8; b global_trap` (±128 MiB) so every
    // compiled body is self-contained and relocatable into canonical `0..nb-1`
    // order, guaranteeing bit-exact identical output for any `--jobs` / core count.
    for ti in 0..20 {
        local_a.traps[ti] = global_traps[ti];
    }
    local_a.memory_trap = global_mem_trap;
    local_a.long_traps_end = global_mem_trap + 1;

    var tail_dispatch: i64 = -1;
    var ignored_dbg = GuestDebug {};
    var empty_pgo = Pgo { small: small, .. };
    var chunk_locals: i64 = 0;
    var chunk_insns: i64 = 0;
    var body_ids: u32[>..] = [];
    var body_w_start: u32[>..] = [];
    var body_w_len: u32[>..] = [];
    var body_fn_rel: u32[>..] = [];
    var body_fast_rel: u32[>..] = [];
    var body_fx_start: u32[>..] = [];
    var body_fx_len: u32[>..] = [];
    var ext_widx: u32[>..] = [];
    var ext_sym: u32[>..] = [];
    var ext_kind: u32[>..] = [];

    var taken: i64 = 0;
    loop {
        var none: u64[0] = [];
        let next = if queue > 0 { wtype::map_next(none[..], queue, -1) } else if taken < pieces { taken } else { -1 };
        if next < 0 { break; }
        taken += 1;
        let piece = binary::u32le(order, next * 4) as i64;
        for bi in 0..nb {
            if (owner[bi] as i64) != piece { continue; }
            m.saw_data_count_op = false;
            m.local_types.clear();
            m.insns.clear();
            m.insn_offsets.clear();
            m.u32_pool.clear();
            m.catches.clear();
            m.resume_handlers.clear();
            m.budget = wdec::DecodeBudget {};
            m.saw_gc_op = false;
            m.saw_cont_op = false;
            m.saw_host_tail = false;
            if !library {
                let locals_before = chunk_locals;
                let want = live_funcs[bi] != 0 && canon[bi] == (bi as i32);
                // Decoding along the way keeps the width of dropped and selected values.
                let status = if want { wval::sv_validate_and_decode_body(raw, m, feats, lims, bi, ctx, chunk_locals, chunk_insns) }
                    else { wval::sv_validate_body(raw, m, feats, lims, bi, ctx, chunk_locals, chunk_insns) };
                if status != wval::SV_OK || ctx.saw_tail || m.saw_data_count_op {
                    out.push(0);
                    return true;
                }
                let nparams = m.subtypes[m.functions[bi]].len1;
                if nparams + (chunk_locals - locals_before) > lims.max_locals {
                    out.push(0);
                    return true;
                }
                m.bodies[bi].needs_stack_restore = ctx.needs_stack_restore;
                m.bodies[bi].maximum_nesting = ctx.maximum_nesting;
                m.bodies[bi].stack_peak = ctx.stack_peak;
                if live_funcs[bi] == 0 || canon[bi] != (bi as i32) { continue; }
            }
            if library {
                var tmp_locs: i64 = 0;
                let eb = wdec::decode_single_body_into(raw, feats, lims, m, bi, tmp_locs);
                let berr = wdec::budget_error(m.budget);
                if !wtype::err_is_ok(eb) || !wtype::err_is_ok(berr)
                    || m.saw_gc_op || m.saw_cont_op || m.saw_host_tail {
                    out.push(0);
                    return true;
                }
                let nparams = m.subtypes[m.functions[bi]].len1;
                if nparams + tmp_locs > lims.max_locals || m.saw_data_count_op {
                    out.push(0);
                    return true;
                }
                // Reject tail calls on 1-result functions in parallel cdylib so fast_lbls matches sequential.
                if m.subtypes[m.functions[bi]].len2 == 1 {
                    for ins in m.insns {
                        if ins.opcode == 0x12 || ins.opcode == 0x13 || ins.opcode == 0x15 {
                            out.push(0);
                            return true;
                        }
                    }
                }
                for ins in m.insns {
                    if (ins.opcode >> 8) == 0xFE || (ins.opcode >> 8) == 0xFB {
                        out.push(0);
                        return true;
                    }
                }
                state.vector_ops.clear();
                let checked = wval::validate_function_body(m, feats, lims, bi, state);
                if !wtype::err_is_ok(checked) { out.push(0); return true; }
                for ip in state.vector_ops { m.insns[ip].aux = 1; }
                m.bodies[bi].needs_stack_restore = state.needs_stack_restore;
                m.bodies[bi].maximum_nesting = state.current.maximum_nesting;
                m.bodies[bi].stack_peak = state.current.stack_peak;
                chunk_locals += tmp_locs;
                chunk_insns += m.budget.instructions;
                if live_funcs[bi] == 0 || canon[bi] != (bi as i32) { continue; }
            }
            // Check for GC/atomic/thread ops in standalone too.
            for ins in m.insns {
                if (ins.opcode >> 8) == 0xFE || (ins.opcode >> 8) == 0xFB {
                    out.push(0);
                    return true;
                }
            }
            let _ = x64_scalarize_body(m, bi);
            let w0 = local_a.words.len;
            let fx_begin = local_a.fixups.len;
            let ce = a64_compile_one_body(local_a, m, bi, func_lbls, fast_lbls, guard_funcs,
                dispatch, tail_dispatch, copy_sym, fill_sym, copy_mem0_sym, fill_mem0_sym, stack_chk_sym, 0, true, library, small,
                ignored_dbg, false, empty_pgo, null);
            if !wtype::err_is_ok(ce) || local_a.rodata.len != 0 || local_a.ro_refs.len != 0 {
                out.push(0);
                return true;
            }
            let wlen = local_a.words.len - w0;
            let fidx = (m.imported_funcs as i64) + bi;
            let fn_rel = (local_a.labels[func_lbls[fidx]] - w0) as u32;
            let fl = fast_lbls[fidx];
            let fast_rel = if fl >= 0 { (local_a.labels[fl] - w0) as u32 } else { 0xFFFFFFFF };
            // Patch intra-body fixups immediately (PC-relative, shift-invariant); export cross-body B/BL
            // fixups relative to `w0` so bodies can be reassembled in canonical `0..nb-1` order!
            let ext_start = ext_widx.len as u32;
            for fi in fx_begin..local_a.fixups.len {
                let fx = local_a.fixups[fi];
                let target = local_a.labels[fx.label];
                if target >= w0 {
                    if !a64_patch_word_local(local_a, fx, target) {
                        out.push(0);
                        return true;
                    }
                } else {
                    if fx.kind >= 2 {
                        out.push(0);
                        return true;
                    }
                    ext_widx.push((fx.word_idx - w0) as u32);
                    ext_sym.push(fx.label as u32);
                    ext_kind.push(fx.kind as u32);
                }
            }
            local_a.fixups.resize(fx_begin, A64Fixup {});
            // Clear func/fast label bindings so subsequent bodies in this worker never patch cross-body locally.
            local_a.labels[func_lbls[fidx]] = -1;
            if fl >= 0 { local_a.labels[fl] = -1; }

            body_ids.push(bi as u32);
            body_w_start.push(w0 as u32);
            body_w_len.push(wlen as u32);
            body_fn_rel.push(fn_rel);
            body_fast_rel.push(fast_rel);
            body_fx_start.push(ext_start);
            body_fx_len.push((ext_widx.len as u32) - ext_start);
        }
    }

    // Serialize chunk (41B header; per-body 28B records for canonical-order merge).
    out.push(1);
    binary::write_u64le(out, chunk_locals as u64);
    binary::write_u64le(out, chunk_insns as u64);
    binary::write_u32le(out, 0);
    binary::write_u32le(out, body_ids.len as u32);
    binary::write_u32le(out, local_a.words.len as u32);
    binary::write_u32le(out, 0);
    binary::write_u32le(out, ext_widx.len as u32);
    binary::write_u32le(out, 0);
    for i in 0..body_ids.len {
        binary::write_u32le(out, body_ids[i]);
        binary::write_u32le(out, body_w_start[i]);
        binary::write_u32le(out, body_w_len[i]);
        binary::write_u32le(out, body_fn_rel[i]);
        binary::write_u32le(out, body_fast_rel[i]);
        binary::write_u32le(out, body_fx_start[i]);
        binary::write_u32le(out, body_fx_len[i]);
    }
    for i in 0..ext_widx.len {
        binary::write_u32le(out, ext_widx[i]);
        binary::write_u32le(out, ext_sym[i]);
        binary::write_u32le(out, ext_kind[i]);
    }
    for w in local_a.words { binary::write_u32le(out, w); }
    if library { binary::write_u64le(out, (initial_work - state.type_work_left) as u64); }
    return true;
}

// Fast parallel validate + decode + AArch64 emit for large modules.
fn try_compile_a64_parallel(
    raw: const u8[:],
    options: const Options&,
    argv: u8[:][:],
    init_export: const u8[:],
    support: const u8[:],
    process_lib: const u8[:],
    out: u8[>..]&,
    m_out: wdec::Module&,
    platform: const u32[:] = [],
) -> bool, wtype::Error {
    if options.debug || options.spectre
        || options.generate != 0 || options.profile != 0 || raw.len < parallel_bytes(options, false) {
        return false, wtype::err_ok();
    }
    var avail = wtype::map_available();
    var lanes: i64 = if avail > 0 { avail } else { 1 };
    let req = if options.jobs != 0 { x64_parse_jobs(argv[options.jobs]) } else { 0 };
    if req > 0 {
        if req < lanes { lanes = req; }
    } else {
        let cap = if avail > 8 { (avail * 3) / 4 } else { avail };
        var target = raw.len / 131072;
        if target < 2 { target = 2; }
        if target > cap { target = cap; }
        if target < lanes { lanes = target; }
    }
    if lanes > 16 { lanes = 16; }

    let feats = wtype::features_all_phase3_core();
    let lims = wtype::limits_default();
    let ed = wdec::decode_module_opt(raw, feats, lims, m_out, true);
    if !wtype::err_is_ok(ed) { return false, wtype::err_ok(); }
    if m_out.tags.len != 0 || m_out.imported_tags != 0 || m_out.bodies.len < 16 {
        return false, wtype::err_ok();
    }
    if m_out.imported_funcs != (m_out.imports.len as u32) || m_out.memories.len > 65 || m_out.globals.len > 4096 {
        return false, wtype::err_ok();
    }
    if a64_needs_gc(m_out) || a64_needs_threads(m_out) { return false, wtype::err_ok(); }
    if options.cdylib && lanes < 2 { return false, wtype::err_ok(); }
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

    // Precompute live, canon, owner, and guard_funcs ONCE on main thread!
    var blobs = A64ParallelBlobs {};
    x64_compute_live_raw(raw, m_out, blobs.live);
    x64_compute_canon_raw(raw, m_out, blobs.live, blobs.canon);
    var owner: i32[>..] = [];
    let pieces = x64_piece_count(m_out, blobs.live, blobs.canon, false);
    x64_contiguous_assign(m_out, pieces, owner, blobs.live, blobs.canon);
    var order: u32[>..] = [];
    x64_piece_order(m_out, owner, pieces, blobs.live, blobs.canon, false, order);
    if lanes > pieces { lanes = pieces; }
    var guard_funcs: GuardFuncInfo[>..] = [];
    x64_scan_guard_funcs_streaming(raw, feats, lims, m_out, [], guard_funcs);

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
            binary::write_u32le(m_out.bytes, (gf.global_idx as i32) as! u32);
            let gfl: u32 = (if gf.is64 { 1 } else { 0 }) | (if gf.is_void { 2 } else { 0 });
            binary::write_u32le(m_out.bytes, gfl);
        }
    }
    var queue: i64 = 0;
    if lanes > 1 {
        queue = wtype::map_open([], pieces, 1);
        if queue <= 0 { lanes = 1; queue = 0; }
    }
    defer if queue > 0 {
        var none: u64[0] = [];
        let _ = wtype::map_close(none[..], queue);
    }
    for piece in order { binary::write_u32le(m_out.bytes, piece); }
    binary::write_u32le(m_out.bytes, pieces as u32);
    binary::write_u64le(m_out.bytes, queue as! u64);
    let meta_len = (m_out.bytes.len - meta_start) as u32;
    binary::write_u32le(m_out.bytes, meta_len);

    let can_guards = !options.cdylib && !options.spectre && m_out.imported_memories == 0
        && m_out.memories.len > 0 && !m_out.memories[0].shared && m_out.memories[0].page_size_log2 == 16;
    let g32_bit: i64 = if can_guards && m_out.memories[0].index_type == wtype::IndexType.I32 { 8 } else { 0 };
    let g64_bit: i64 = if can_guards && m_out.memories[0].index_type == wtype::IndexType.I64 { 16 } else { 0 };
    let tag = A64_JOB | g32_bit | g64_bit | (if options.cdylib { 1 } else { 0 }) | (if options.small { 2 } else { 0 }) | (if options.compress { 4 } else { 0 })
        | (if options.macos { 32 } else { 0 });
    var workers: i64[>..] = [];
    var handle: i64 = -1;
    if lanes > 1 {
        handle = wtype::spawn_blob_workers(m_out.bytes, tag, lanes, workers);
        if handle <= 0 { lanes = 1; }
    }

    let ok0 = a64_aot_worker(0, lanes, m_out.bytes, tag, blobs.data);
    m_out.bytes.resize(raw.len, 0);
    blobs.starts.push(0);
    blobs.ends.push(blobs.data.len);
    var ok_all = ok0 && blobs.data.len >= 41 && blobs.data[0] == 1;
    if handle > 0 {
        let ok_join = wtype::join_blob_workers(workers);
        ok_all = ok_all && ok_join;
        for slot in 1..lanes {
            if !ok_all { break; }
            let s = blobs.data.len;
            let sz = wtype::blob_take(blobs.data, handle, slot);
            if sz < 41 || blobs.data[s] != 1 {
                ok_all = false;
                break;
            }
            blobs.starts.push(s);
            blobs.ends.push(blobs.data.len);
        }
        let _ = wtype::blob_close(handle);
    }
    if !ok_all { return false, wtype::err_ok(); }

    // Fold module-wide local and instruction budgets across all chunks.
    var total_locals: i64 = 0;
    var total_insns: i64 = m_out.budget.instructions;
    var total_params: i64 = 0;
    for bi in 0..m_out.bodies.len {
        total_params += m_out.subtypes[m_out.functions[bi]].len1;
    }
    for ci in 0..blobs.starts.len {
        let s = blobs.starts[ci];
        if options.cdylib {
            let end = blobs.ends[ci];
            if end - s < 49 { return false, wtype::err_ok(); }
            st.type_work_left -= binary::u64le(blobs.data, end - 8) as i64;
            if st.type_work_left < 0 { return false, wtype::err_ok(); }
        }
        total_locals += binary::u64le(blobs.data, s + 1) as i64;
        total_insns += binary::u64le(blobs.data, s + 9) as i64;
    }
    if total_params + total_locals > lims.max_total_locals || total_insns > lims.max_instructions {
        return false, wtype::err_ok();
    }

    // Standard native module/export/entry admission checks.
    check_native_module(options, m_out);
    if options.cdylib {
        var msg: u8[>..] = [];
        if callback_error(options, m_out, msg) { return false, wtype::err_ok(); }
    } else {
        check_standalone_imports(options, m_out, process_lib);
    }
    for ex in m_out.exports {
        if !options.cdylib && ex.kind == wtype::ExternalKind.Memory
            && library_role(wdec::mod_slice(m_out, ex.name)) == VIEW_RW {
            return false, wtype::err_ok();
        }
        if ex.kind == wtype::ExternalKind.Table || ex.kind == wtype::ExternalKind.Tag {
            return false, wtype::err_ok();
        }
    }
    if !options.cdylib { check_entry(options, m_out); }

    var empty_pgo = Pgo { small: options.small, .. };
    let ce = compile_aarch64_elf(m_out, options.cdylib, support, process_lib, empty_pgo, out, false, options.small, false, platform, options.compress, &blobs, options.macos);
    if ce.kind == wtype::ErrorKind.ResourceLimit {
        // A branch in the shared code can be out of reach. Only the sequential
        // compiler can widen it, and it reports any other limit itself.
        out.clear();
        return false, wtype::err_ok();
    }
    return true, ce;
}

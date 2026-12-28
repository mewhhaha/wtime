namespace waot;

import std;
import binary;
import types.error;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.x64_dce;
import aot.table_refs;

// Tables use a single mapping independent of linear memory. Null is zero,
// and function references hold a module index plus one, never a code address.

// A length array precedes the reserved slot ranges. No pointer in this
// mapping depends on its address, so worker snapshots can relocate it.
fn table_offset(m: const wdec::Module&, index: i64) -> u64 {
    var offset = (m.tables.len as u64)*8;
    for i in index { offset += native_table_capacity(m,i)*8; }
    return offset;
}

fn x64_table_base(a: X64Asm&, m: const wdec::Module&, index: i64) {
    x64_mov_rm(a,true,RDI,R15,TABLE_BASE);
    x64_mov_ri64(a,RDX,table_offset(m,index));
    x64_add_rr(a,true,RDI,RDX);
}

fn x64_init_tables(a: X64Asm&, m: const wdec::Module&, trap: i64) -> wtype::Error {
    if m.tables.len == 0 { return wtype::err_ok(); }
    for table in m.tables {
        if table.ty.limits.min > 1048576 {
            return wtype::err_new(wtype::ErrorKind.ResourceLimit, "x64 table allocation too large");
        }
    }
    let size = table_offset(m,m.tables.len);
    x64_mov_ri32(a, RAX, 9);
    x64_xor_rr(a, false, RDI, RDI);
    x64_mov_ri64(a, RSI, if size == 0 { 1 } else { size });
    x64_mov_ri32(a, RDX, 3);
    x64_mov_ri32(a, R10, 0x4022);
    x64_mov_ri64(a, R8, 0xffffffffffffffff);
    x64_xor_rr(a, false, R9, R9);
    x64_syscall(a);
    x64_cmp_ri(a, true, RAX, -4095);
    x64_jcc(a, CC_AE, trap);
    x64_mov_mr(a, true, R15, TABLE_BASE, RAX);
    x64_mov_rr(a, true, RDX, RAX);
    for table, i in m.tables {
        x64_mov_ri64(a,RAX,table.ty.limits.min);
        x64_mov_mr(a,true,RDX,(i*8) as i32,RAX);
        if a.native_gc || !table.has_init { continue; }
        let value, ok = table_ref(m, table.init);
        if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 table initializer"); }
        if value == 0 { continue; }
        x64_mov_ri64(a, RDI, table_offset(m, i));
        x64_add_rr(a, true, RDI, RDX);
        x64_mov_ri64(a, RAX, value);
        x64_mov_ri64(a, RCX, table.ty.limits.min);
        a.code.push(0xf3); a.code.push(0x48); a.code.push(0xab); // rep stosq
    }
    if a.native_gc { return wtype::err_ok(); }
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active { continue; }
        let ins = m.insns[el.offset_expr.start];
        if el.offset_expr.len != 2 || (ins.opcode != 0x41 && ins.opcode != 0x42) {
            return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 element offset");
        }
        let offset = if ins.opcode == 0x41 { ins.a as u64 } else { ins.u64_val };
        let limit = m.tables[el.table_idx].ty.limits.min;
        if offset > limit || (el.items_len as u64) > limit - offset {
            x64_jmp(a, trap);
            continue;
        }
        x64_mov_ri64(a, RDI, table_offset(m, el.table_idx) + offset * 8);
        x64_add_rr(a, true, RDI, RDX);
        var i: i64 = 0;
        while i < el.items_len {
            let value, ok = table_ref(m,m.elem_exprs[el.items_start+i]);
            if !ok { return wtype::err_new(wtype::ErrorKind.DisabledFeature, "unsupported x64 element expression"); }
            var end = i+1;
            while end < el.items_len {
                let v,valid = table_ref(m,m.elem_exprs[el.items_start+end]);
                if !valid || v != value { break; }
                end += 1;
            }
            x64_mov_ri64(a,RAX,value);
            // Four stores cost as much as loading a count and using rep stosq.
            if end-i >= 4 {
                x64_mov_ri32(a,RCX,(end-i) as u32);
                a.code.append([0xf3,0x48,0xab]);
            } else {
                for j in end-i { a.code.append([0x48,0xab]); }
            }
            i = end;
        }
    }
    return wtype::err_ok();
}

fn x64_table_access(a: X64Asm&, m: const wdec::Module&, idx: u32, store: bool, trap: i64) {
    let table = m.tables[idx].ty;
    if store { x64_pop(a, RCX); }
    x64_pop(a, RAX);
    if table.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, RAX, RAX); }
    x64_table_len(a,idx,RDX);
    x64_cmp_rr(a, true, RAX, RDX);
    x64_jcc(a, CC_AE, trap);
    x64_shift_imm(a, true, 4, RAX, 3);
    x64_mov_ri64(a, RDX, table_offset(m, idx));
    x64_add_rr(a, true, RAX, RDX);
    x64_mov_rm(a, true, RDX, R15, TABLE_BASE);
    if store { x64_store_idx64(a, RDX, RAX, RCX); }
    else { x64_load_idx64(a, RAX, RDX, RAX); }
}

fn x64_table_len(a: X64Asm&, idx: u32, dst: u8) {
    x64_mov_rm(a,true,dst,R15,TABLE_BASE);
    x64_mov_rm(a,true,dst,dst,(idx*8) as i32);
}

// RCX is the count, RDI or RSI the slot index. Prove the whole span
// before either table is modified, including overflow and empty spans.
fn x64_table_range(a: X64Asm&, m: const wdec::Module&, idx: u32, reg: u8, trap: i64) {
    if m.tables[idx].ty.index_type == wtype::IndexType.I32 { x64_mov_rr(a,false,reg,reg); }
    x64_mov_rm(a,true,R8,R15,TABLE_BASE);
    x64_mov_rm(a,true,R9,R8,(idx*8) as i32);
    x64_sub_rr(a,true,R9,reg);
    x64_jcc(a,CC_B,trap);
    x64_cmp_rr(a,true,RCX,R9);
    x64_jcc(a,CC_A,trap);
    x64_mov_ri64(a,R9,table_offset(m,idx));
    x64_add_rr(a,true,R8,R9);
    x64_shift_imm(a,true,4,reg,3);
    x64_add_rr(a,true,reg,R8);
}

fn x64_table_grow(a: X64Asm&, m: const wdec::Module&, idx: u32) {
    let wide = m.tables[idx].ty.index_type == wtype::IndexType.I64;
    let failed = x64_new_label(a);
    let done = x64_new_label(a);
    x64_pop(a,RCX);
    if !wide { x64_mov_rr(a,false,RCX,RCX); }
    x64_pop(a,RAX);
    x64_mov_rm(a,true,RDX,R15,TABLE_BASE);
    x64_mov_rm(a,true,R8,RDX,(idx*8) as i32);
    x64_mov_ri64(a,R9,native_table_capacity(m,idx));
    x64_sub_rr(a,true,R9,R8);
    x64_cmp_rr(a,true,RCX,R9);
    x64_jcc(a,CC_A,failed);
    x64_push(a,R8);
    x64_mov_ri64(a,RDI,table_offset(m,idx));
    x64_add_rr(a,true,RDI,RDX);
    x64_mov_rr(a,true,R9,R8);
    x64_shift_imm(a,true,4,R9,3);
    x64_add_rr(a,true,RDI,R9);
    x64_add_rr(a,true,R8,RCX);
    a.code.append("\xf3\x48\xab"); // rep stosq
    x64_mov_mr(a,true,RDX,(idx*8) as i32,R8);
    x64_jmp(a,done);
    x64_bind(a,failed);
    x64_mov_ri64(a,RAX,if wide { 0xffffffffffffffff } else { 0xffffffff });
    x64_push(a,RAX);
    x64_bind(a,done);
}

fn x64_segments(a: X64Asm&, m: const wdec::Module&, offsets: i64[>..]&, elements: const i64[:]) -> bool {
    for el,i in m.elements {
        if a.native_gc && elements[i] >= 0 { offsets.push(-1-elements[i]); continue; }
        offsets.push(a.rodata.len);
        if el.mode != wdec::SegmentModeKind.Passive { continue; }
        for j in el.items_len {
            let v,ok = table_ref(m,m.elem_exprs[el.items_start+j]);
            if !ok { return false; }
            binary::write_u64le(a.rodata,v);
        }
    }
    for d in m.data {
        offsets.push(a.rodata.len);
        if d.mode == wdec::SegmentModeKind.Passive { a.rodata.append(wdec::mod_slice(m,d.bytes)); }
    }
    return true;
}

// Which functions a table can hold: those that a segment, a global or an instruction refers to, the exported ones, which
// a host can put anywhere, and the imported ones if the host can give the module references.
fn x64_referenced(m: const wdec::Module&, count: i64) -> bool[>..] {
    var found: bool[>..] = [];
    found.resize(count, false);
    if count == 0 { return found; }
    if x64_host_gives_imports(m) { for f in 0..min(m.imported_funcs as i64, count) { found[f] = true; } }
    for ins in m.insns { if ins.opcode == 0xD2 && (ins.a as i64) < count { found[ins.a] = true; } }
    for ex in m.exports { if ex.kind == wtype::ExternalKind.Func && (ex.index as i64) < count { found[ex.index] = true; } }
    return found;
}

// Jumps to the label of the function whose reference is in `reg`, one of `matches` in their order. Halving them takes a few
// comparisons where one after the other would take hundreds.
recursive fn x64_search_target(a: X64Asm&, reg: u8, matches: const i64[:], labels: const i64[:], trap: i64) {
    if matches.len <= 4 {
        for f in matches {
            x64_cmp_ri(a, true, reg, (f + 1) as! i32);
            x64_jcc(a, CC_E, labels[f]);
        }
        x64_jmp(a, trap);
        return;
    }
    let half = matches.len / 2;
    let low = x64_new_label(a);
    x64_cmp_ri(a, true, reg, (matches[half] + 1) as! i32);
    x64_jcc(a, CC_B, low);
    x64_search_target(a, reg, matches[half..], labels, trap);
    x64_bind(a, low);
    x64_search_target(a, reg, matches[..half], labels, trap);
}

// A call to a shared signature dispatcher has exactly the callee's stack
// layout. Jump only to compatible functions and let them return to the caller.
fn x64_dispatch(a: X64Asm&, m: const wdec::Module&, ty: u32, labels: const i64[:], referenced: const bool[:], trap: i64, spectre: bool) {
    var matches: i64[>..] = [];
    for _, i in labels {
        if !referenced[i] { continue; }
        let tid, ok = wdec::mod_func_type_idx(m, i as u32);
        if ok && wval::defined_subtype(m, 0, tid, 0, ty) { matches.push(i); }
    }
    // Function references are one-based. Subtract the smallest matching
    // reference before the unsigned bounds check, so null and smaller
    // references trap too. Cap the space spent on holes in sparse groups.
    if !spectre && matches.len >= 24 {
        let first = matches[0];
        let span = matches[matches.len-1] - first + 1;
        if span <= matches.len * 16 {
            var targets: i64[>..] = [];
            targets.resize(span, trap);
            for i in matches { targets[i-first] = labels[i]; }
            x64_sub_ri(a, true, RAX, (first+1) as i32);
            x64_emit_br_table_pic(a, targets, trap, false, false, true);
            return;
        }
    }
    x64_search_target(a, RAX, matches, labels, trap);
}

// Populate `a.static_table0` and `a.static_table0_slots` when table 0 is a small
// immutable internal funcref table initialized purely by static init + active segments.
fn x64_init_static_table0(a: X64Asm&, m: const wdec::Module&, immutable: bool) {
    a.static_table0 = false;
    a.static_table0_slots.clear();
    if !immutable || a.native_gc || m.tables.len == 0 || m.imported_tables > 0 { return; }
    let t0 = m.tables[0];
    let hk = t0.ty.element.heap.kind;
    if hk != wtype::HeapKind.Func && hk != wtype::HeapKind.Defined && hk != wtype::HeapKind.ExactDefined { return; }
    if t0.ty.limits.min == 0 || t0.ty.limits.min > 64 { return; }
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Table && ex.index == 0 { return; }
    }
    var init_slot: i32 = -1;
    if t0.has_init {
        let v, ok = table_ref(m, t0.init);
        if !ok { return; }
        init_slot = if v == 0 { -1 } else { (v - 1) as! i32 };
    }
    let tlen = t0.ty.limits.min as i64;
    var slots: i32[>..] = [];
    slots.resize(tlen, init_slot);
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active || el.table_idx != 0 { continue; }
        if el.offset_expr.len != 2 { return; }
        let ins = m.insns[el.offset_expr.start];
        if ins.opcode != 0x41 && ins.opcode != 0x42 { return; }
        let off = if ins.opcode == 0x41 { ins.a as u64 } else { ins.u64_val };
        if off > (tlen as u64) || (el.items_len as u64) > (tlen as u64) - off { return; }
        for i in 0..el.items_len {
            let v, ok = table_ref(m, m.elem_exprs[el.items_start + i]);
            if !ok { return; }
            slots[(off as i64) + i] = if v == 0 { -1 } else { (v - 1) as! i32 };
        }
    }
    a.static_table0 = true;
    a.static_table0_slots.append(slots);
}

// Fast-ABI indirect dispatcher for table 0 (<= 5 scalar args, <= 4 v128 args).
// Caller stores table-0 index at [R15 + FAST_DISP_SLOT] before `call` (0x11) or `jmp` (0x13)
// to fast_dispatch[ty], with scalar args in VS_FAST_ARGS[0..ns-1] and v128 args in XMM0..XMM(nv-1).
// Jumps straight to fast_lbl[f] (or an RBP-framed adapter), returning directly to caller.
fn x64_emit_fast_dispatch(
    a: X64Asm&,
    m: const wdec::Module&,
    ty: u32,
    func_lbls: const i64[:],
    fast_lbls: const i64[:],
    referenced: const bool[:],
    traps: X64Traps,
) {
    let table0 = m.tables[0].ty;
    let fn_ty = m.subtypes[ty];
    var res_slots: i64 = 0;
    for ri in 0..fn_ty.len2 {
        res_slots += if m.val_types[fn_ty.start2 + ri].kind == wtype::ValKind.V128 { 2 } else { 1 };
    }
    let fast_ret_kind: u8 = if fn_ty.len2 == 0 { 1 }
        else if fn_ty.len2 == 2 { 4 }
        else if res_slots == 1 { 2 }
        else { 3 };

    let use_r11_idx = !a.native_program;
    if a.static_table0 && a.static_table0_slots.len > 0 && a.static_table0_slots.len <= 64 {
        let tlen = a.static_table0_slots.len;
        var targets: i64[>..] = [];
        targets.resize(tlen, traps.bad_call);
        var adapt_fidx: i64[>..] = [];
        var adapt_lbls: i64[>..] = [];
        var any_valid = false;
        for k in 0..tlen {
            let fidx = a.static_table0_slots[k] as i64;
            if fidx < 0 || fidx >= func_lbls.len { continue; }
            let tid, ok = wdec::mod_func_type_idx(m, fidx as u32);
            if !ok || !wval::defined_subtype(m, 0, tid, 0, ty) { continue; }
            any_valid = true;
            if fidx < fast_lbls.len && fast_lbls[fidx] >= 0 {
                targets[k] = fast_lbls[fidx];
            } else {
                var albl: i64 = -1;
                for ak in 0..adapt_fidx.len {
                    if adapt_fidx[ak] == fidx { albl = adapt_lbls[ak]; break; }
                }
                if albl < 0 {
                    albl = x64_new_label(a);
                    adapt_fidx.push(fidx);
                    adapt_lbls.push(albl);
                }
                targets[k] = albl;
            }
        }
        if use_r11_idx {
            if table0.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, R11, R11); }
            x64_cmp_ri(a, true, R11, tlen as! i32);
            x64_jcc(a, CC_AE, traps.table_bounds);
            if !any_valid {
                x64_jmp(a, traps.bad_call);
                return;
            }
            let tbl_lbl = x64_new_label(a);
            x64_push(a, RCX);
            x64_lea_rip(a, RCX, 0, tbl_lbl);
            x64_rex(a, true, R11, R11, RCX);
            a.code.push(0x8D);
            x64_modrm_sib_disp(a, R11, RCX, R11, 0, 2); // lea r11, [rcx + r11*4]
            x64_rex(a, true, RCX, 0, R11);
            a.code.push(0x63);
            x64_modrm_disp(a, RCX, R11, 0);             // movsxd rcx, dword [r11]
            x64_add_rr(a, true, R11, RCX);
            x64_pop(a, RCX);
            a.code.append([0x41, 0xFF, 0xE3]);           // jmp r11
            x64_bind(a, tbl_lbl);
            for t in targets {
                a.fixups.push(X64Fixup { pos: a.code.len, label: t, kind: 4 });
                binary::write_i32le(a.code, 0);
            }
        } else {
            x64_push(a, RAX);
            x64_push(a, RCX);
            x64_push(a, RDX);
            x64_mov_rm(a, true, RAX, R15, FAST_DISP_SLOT);
            if table0.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, RAX, RAX); }
            x64_cmp_ri(a, true, RAX, tlen as! i32);
            x64_jcc(a, CC_AE, traps.table_bounds);
            if !any_valid {
                x64_jmp(a, traps.bad_call);
                return;
            }
            let tbl_lbl = x64_new_label(a);
            x64_lea_rip(a, RCX, 0, tbl_lbl);
            a.code.append([0x48, 0x8D, 0x0C, 0x81]);     // lea rcx, [rcx + rax*4]
            a.code.append([0x48, 0x63, 0x11]);           // movsxd rdx, dword [rcx]
            x64_add_rr(a, true, RCX, RDX);
            x64_mov_mr(a, true, R15, FAST_DISP_SLOT, RCX);
            x64_pop(a, RDX);
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            x64_rex(a, false, 0, 0, R15);
            a.code.push(0xFF);
            x64_modrm_disp(a, 4, R15, FAST_DISP_SLOT);
            x64_bind(a, tbl_lbl);
            for t in targets {
                a.fixups.push(X64Fixup { pos: a.code.len, label: t, kind: 4 });
                binary::write_i32le(a.code, 0);
            }
        }
        for k in 0..adapt_fidx.len {
            x64_bind(a, adapt_lbls[k]);
            x64_push(a, RBP);
            x64_mov_rr(a, true, RBP, RSP);
            var si: i64 = 0;
            var vi: i64 = 0;
            for pi in 0..fn_ty.len1 {
                if m.val_types[fn_ty.start1 + pi].kind == wtype::ValKind.V128 {
                    x64_sub_ri(a, true, RSP, 16);
                    x64_movdqu_mr(a, RSP, 0, vi as! u8);
                    vi += 1;
                } else {
                    x64_push(a, VS_FAST_ARGS[si]);
                    si += 1;
                }
            }
            x64_call(a, func_lbls[adapt_fidx[k]]);
            if a.exceptions {
                let ok = x64_new_label(a);
                x64_test_rr(a, false, R11, R11);
                x64_jcc(a, CC_E, ok);
                a.code.push(0xc9);
                x64_ret(a);
                x64_bind(a, ok);
            }
            if fast_ret_kind == 2 {
                x64_pop(a, RAX);
                if fn_ty.len2 == 1 && m.val_types[fn_ty.start2].kind == wtype::ValKind.I32 {
                    x64_mov_rr(a, false, RAX, RAX);
                }
            }
            else if fast_ret_kind == 3 { x64_movdqu_rm(a, 0, RSP, 0); x64_add_ri(a, true, RSP, 16); }
            else if fast_ret_kind == 4 { x64_pop(a, RDX); x64_pop(a, RAX); }
            a.code.push(0xc9);
            if a.exceptions { x64_xor_rr(a, false, R11, R11); }
            x64_ret(a);
        }
        return;
    }
    if use_r11_idx {
        x64_push(a, RAX);
        x64_push(a, RCX);
        if table0.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, R11, R11); }
        x64_mov_rm(a, true, RCX, R15, TABLE_BASE);
        x64_alu_rm(a, true, 0x3B, R11, RCX, 0);
        x64_jcc(a, CC_AE, traps.table_bounds);
        let t0_off = table_offset(m, 0);
        x64_rex(a, true, RAX, R11, RCX);
        a.code.push(0x8B);
        x64_modrm_sib_disp(a, RAX, RCX, R11, t0_off as! i32, 3);
    } else {
        x64_push(a, RAX);
        x64_push(a, RCX);
        x64_push(a, RDX);
        x64_mov_rm(a, true, RAX, R15, FAST_DISP_SLOT); // table-0 index
        if table0.index_type == wtype::IndexType.I32 { x64_mov_rr(a, false, RAX, RAX); }
        x64_mov_rm(a, true, RDX, R15, TABLE_BASE);
        x64_alu_rm(a, true, 0x3B, RAX, RDX, 0); // cmp rax, [rdx + 0] (table 0 len)
        x64_jcc(a, CC_AE, traps.table_bounds);
        let t0_off = table_offset(m, 0);
        // Load 1-based function reference: mov rax, [rdx + rax*8 + t0_off]
        x64_rex(a, true, RAX, RAX, RDX);
        a.code.push(0x8B);
        x64_modrm_sib_disp(a, RAX, RDX, RAX, t0_off as! i32, 3);
    }

    var matches: i64[>..] = [];
    var target_lbls: i64[>..] = [];
    var adapt_fidx: i64[>..] = [];
    var adapt_lbls: i64[>..] = [];
    for _, i in func_lbls {
        if !referenced[i] { continue; }
        let tid, ok = wdec::mod_func_type_idx(m, i as u32);
        if ok && wval::defined_subtype(m, 0, tid, 0, ty) {
            matches.push(i);
            if i < fast_lbls.len && fast_lbls[i] >= 0 {
                target_lbls.push(fast_lbls[i]);
            } else {
                let albl = x64_new_label(a);
                target_lbls.push(albl);
                adapt_fidx.push(i);
                adapt_lbls.push(albl);
            }
        }
    }
    if matches.len == 0 {
        x64_jmp(a, traps.bad_call);
        return;
    }
    var used_table = false;
    let tbl_min: i64 = if use_r11_idx { 4 } else { 24 };
    if matches.len >= tbl_min {
        let first = matches[0];
        let span = matches[matches.len - 1] - first + 1;
        if span <= matches.len * 16 {
            used_table = true;
            var targets: i64[>..] = [];
            targets.resize(span, traps.bad_call);
            for k in 0..matches.len { targets[matches[k] - first] = target_lbls[k]; }
            let tbl_lbl = x64_new_label(a);
            x64_sub_ri(a, true, RAX, (first + 1) as! i32);
            x64_cmp_ri(a, true, RAX, span as! i32);
            x64_jcc(a, CC_AE, traps.bad_call);
            x64_mov_rr(a, false, RAX, RAX);
            if use_r11_idx {
                x64_lea_rip(a, R11, 0, tbl_lbl);
                x64_rex(a, true, R11, RAX, R11);
                a.code.push(0x8D);
                x64_modrm_sib_disp(a, R11, R11, RAX, 0, 2);
                x64_rex(a, true, RCX, 0, R11);
                a.code.push(0x63);
                x64_modrm_disp(a, RCX, R11, 0);
                x64_add_rr(a, true, R11, RCX);
                x64_pop(a, RCX);
                x64_pop(a, RAX);
                a.code.append([0x41, 0xFF, 0xE3]); // jmp r11
            } else {
                x64_lea_rip(a, RCX, 0, tbl_lbl);
                a.code.append([0x48, 0x8D, 0x0C, 0x81]); // lea rcx, [rcx + rax*4]
                a.code.append([0x48, 0x63, 0x11]);       // movsxd rdx, dword [rcx]
                x64_add_rr(a, true, RCX, RDX);
                x64_mov_mr(a, true, R15, FAST_DISP_SLOT, RCX);
                x64_pop(a, RDX);
                x64_pop(a, RCX);
                x64_pop(a, RAX);
                x64_rex(a, false, 0, 0, R15);
                a.code.push(0xFF);
                x64_modrm_disp(a, 4, R15, FAST_DISP_SLOT); // jmp qword [r15 + FAST_DISP_SLOT]
            }
            x64_bind(a, tbl_lbl);
            for t in targets {
                a.fixups.push(X64Fixup { pos: a.code.len, label: t, kind: 4 });
                binary::write_i32le(a.code, 0);
            }
        }
    }
    if !used_table {
        let go_lbl = x64_new_label(a);
        var found: i64[>..] = [];
        found.resize(func_lbls.len, -1);
        for f in matches { found[f] = x64_new_label(a); }
        x64_search_target(a, RAX, matches, found, traps.bad_call);
        for f, k in matches {
            x64_bind(a, found[f]);
            x64_lea_rip(a, if use_r11_idx { R11 } else { RCX }, 0, target_lbls[k]);
            x64_jmp(a, go_lbl);
        }
        x64_bind(a, go_lbl);
        if use_r11_idx {
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            a.code.append([0x41, 0xFF, 0xE3]); // jmp r11
        } else {
            x64_mov_mr(a, true, R15, FAST_DISP_SLOT, RCX);
            x64_pop(a, RDX);
            x64_pop(a, RCX);
            x64_pop(a, RAX);
            x64_rex(a, false, 0, 0, R15);
            a.code.push(0xFF);
            x64_modrm_disp(a, 4, R15, FAST_DISP_SLOT); // jmp qword [r15 + FAST_DISP_SLOT]
        }
    }
    // Emit RBP-framed fast-to-stack adapters for any matching functions without fast_lbl (e.g. tail-callers).
    for k in 0..adapt_fidx.len {
        x64_bind(a, adapt_lbls[k]);
        x64_push(a, RBP);
        x64_mov_rr(a, true, RBP, RSP);
        var si: i64 = 0;
        var vi: i64 = 0;
        for pi in 0..fn_ty.len1 {
            if m.val_types[fn_ty.start1 + pi].kind == wtype::ValKind.V128 {
                x64_sub_ri(a, true, RSP, 16);
                x64_movdqu_mr(a, RSP, 0, vi as! u8);
                vi += 1;
            } else {
                x64_push(a, VS_FAST_ARGS[si]);
                si += 1;
            }
        }
        x64_call(a, func_lbls[adapt_fidx[k]]);
        if a.exceptions {
            let ok = x64_new_label(a);
            x64_test_rr(a, false, R11, R11);
            x64_jcc(a, CC_E, ok);
            a.code.push(0xc9); // leave
            x64_ret(a);
            x64_bind(a, ok);
        }
        if fast_ret_kind == 2 {
            x64_pop(a, RAX);
            if fn_ty.len2 == 1 && m.val_types[fn_ty.start2].kind == wtype::ValKind.I32 {
                x64_mov_rr(a, false, RAX, RAX);
            }
        }
        else if fast_ret_kind == 3 { x64_movdqu_rm(a, 0, RSP, 0); x64_add_ri(a, true, RSP, 16); }
        else if fast_ret_kind == 4 { x64_pop(a, RDX); x64_pop(a, RAX); }
        a.code.push(0xc9); // leave
        if a.exceptions { x64_xor_rr(a, false, R11, R11); }
        x64_ret(a);
    }
}

namespace waot;

import types.types;
import types.error;
import types.features;
import decode.reader;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.store_calls;
import aot.store_layout;

// ABI 5 minor collections revisit old objects whose header card is
// dirty. Mark the object itself even for a write far into a large array.
// RDI still points to the header. Clobbers R9, R10 and R11 only.
fn gc_mark_card(a: X64Asm&) {
    if a.native_gc { return; } // Only the generational Store needs cards.
    let done = x64_new_label(a);
    x64_mov_rm(a,true,R11,R15,a.gc_state);
    x64_mov_rm(a,true,R10,R11,40); // nursery base, zero for fixed heaps
    x64_cmp_rr(a,true,RDI,R10);
    x64_jcc(a,CC_AE,done);
    x64_mov_rm(a,true,R10,R11,16); // old space base
    x64_mov_rr(a,true,R9,RDI);
    x64_sub_rr(a,true,R9,R10);
    x64_shift_imm(a,true,5,R9,9);
    x64_mov_rm(a,true,R10,R11,32); // one byte per 512 bytes
    x64_mov_ri32(a,R11,1);
    x64_store_idx8(a,R10,R9,R11);
    x64_bind(a,done);
}

// The low two bits distinguish aligned heap pointers from immediate
// values. The heap base is aligned to 8 GiB, so dropping bit zero
// leaves the remaining address offset in one u32.
fn gc_compress(a: X64Asm&) {
    a.code.append("\xa8\x03\x75\x03\x48\xd1\xe8"); // test al,3; jnz +3; shr rax,1
}

fn gc_expand(a: X64Asm&, external: bool) {
    let done = x64_new_label(a);
    let heap = x64_new_label(a);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_E,done);
    x64_mov_ri32(a,R10,3);
    x64_test_rr(a,false,RAX,R10);
    x64_jcc(a,CC_E,heap);
    if external {
        let tagged = x64_new_label(a);
        x64_mov_ri64(a,RCX,0x5754493300000000);
        x64_mov_ri32(a,R10,1);
        x64_test_rr(a,false,RAX,R10);
        x64_jcc(a,CC_NE,tagged);
        x64_mov_ri64(a,RCX,0x5754455800000000);
        x64_bind(a,tagged);
        x64_or_rr(a,true,RAX,RCX);
    }
    x64_jmp(a,done);
    x64_bind(a,heap);
    x64_mov_rm(a,true,R10,R15,a.gc_state);
    x64_mov_rm(a,true,R10,R10,16);
    x64_add_rr(a,true,RAX,RAX);
    x64_add_rr(a,true,RAX,R10);
    x64_bind(a,done);
}

// Scalars travel in RAX, both vector halves travel together in XMM0.
fn gc_pop(a: X64Asm&, width: u8) {
    if width == 16 {
        x64_vector_move(a,false,0,RSP,0);
        x64_add_ri(a,true,RSP,16);
    } else { x64_pop(a,RAX); }
}

fn gc_write(a: X64Asm&, width: u8) {
    if width == 1 { x64_store_idx8(a,RDI,RCX,RAX); }
    else if width == 2 { x64_store_idx16(a,RDI,RCX,RAX); }
    else if width == 4 { x64_store_idx32(a,RDI,RCX,RAX); }
    else if width == 16 {
        // movdqu [rdi+rcx],xmm0 preserves the fixed constructor's flags.
        a.code.append("\xf3\x0f\x7f");
        x64_modrm_sib(a,0,RDI,RCX);
    } else { x64_store_idx64(a,RDI,RCX,RAX); }
}

// StoreState.collect(state, requested bytes, address of the return PC).
// The walker expects the five canonical saved registers immediately
// below that PC. Keep the requested size and array length across SysV.
fn store_collect_stub(a: X64Asm&, bridge: i64) {
    x64_bind(a,a.collect);
    // A shared constructor adds a private return address. Move it out
    // of the walker's way before publishing the allocating Wasm PC.
    let common = x64_new_label(a);
    x64_xor_rr(a,false,R9,R9);
    x64_jmp(a,common);
    x64_bind(a,a.collect_nested);
    x64_pop(a,R9);
    x64_bind(a,common);
    x64_mov_rr(a,true,RDX,RSP);
    let regs: u8[8] = [RBX,RBP,R12,R13,R14,RCX,RSI,R9];
    for r in regs { x64_push(a,r); }
    x64_mov_rr(a,true,RBP,RSP);
    x64_mov_rr(a,true,RSI,RCX);
    x64_mov_rr(a,true,RDI,R11);
    a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
    x64_mov_rm(a,true,RAX,RDI,136);
    x64_call(a,bridge);
    x64_mov_rr(a,true,RSP,RBP);
    for i in regs.len { x64_pop(a,regs[regs.len-1-i]); }
    a.code.append("\x4d\x85\xc9\x74\x03\x41\xff\xe1"); // test r9,r9; jz ret; jmp r9
    x64_ret(a);
}

// Reserve RCX aligned bytes. Structs keep the upper header word
// zero while arrays overwrite it with their length.
fn gc_allocate(a: X64Asm&, failed: i64, spectre: bool, mapped: bool = false) {
    x64_mov_rm(a,true,R11,R15,a.gc_state);
    x64_mov_rm(a,true,RDX,R11,0);
    x64_add_rr(a,true,RCX,RDX);
    x64_jcc(a,CC_B,failed);
    x64_mov_rm(a,true,R10,R11,8);
    x64_cmp_rr(a,true,RCX,R10);
    if mapped && a.native_collect >= 0 {
        let fits = x64_new_label(a);
        x64_jcc(a,CC_BE,fits);
        x64_sub_rr(a,true,RCX,RDX);
        x64_call(a,a.native_collect);
        x64_mov_rm(a,true,R11,R15,a.gc_state);
        x64_mov_rm(a,true,RDX,R11,0);
        x64_add_rr(a,true,RCX,RDX);
        x64_jcc(a,CC_B,failed);
        x64_mov_rm(a,true,R10,R11,8);
        x64_cmp_rr(a,true,RCX,R10);
        x64_jcc(a,CC_A,failed);
        x64_bind(a,fits);
    } else if mapped && a.collect >= 0 {
        let fits = x64_new_label(a);
        x64_jcc(a,CC_BE,fits);
        x64_mov_rm(a,true,R10,R11,64);
        x64_test_rr(a,true,R10,R10);
        x64_jcc(a,CC_E,failed);
        x64_sub_rr(a,true,RCX,RDX);
        x64_call(a,a.collect);
        a.collect_return = a.code.len;
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_NE,failed);
        x64_mov_rm(a,true,R11,R15,a.gc_state);
        x64_mov_rm(a,true,RDX,R11,0);
        x64_add_rr(a,true,RCX,RDX);
        x64_jcc(a,CC_B,failed);
        x64_mov_rm(a,true,R10,R11,8);
        x64_cmp_rr(a,true,RCX,R10);
        x64_jcc(a,CC_A,failed);
        x64_bind(a,fits);
    } else { x64_jcc(a,CC_A,failed); }
    if spectre { store_fence(a); }
    x64_mov_mr(a,true,R11,0,RCX);
}

fn gc_reserve(a: X64Asm&, slot: u32, count: u32, failed: i64, spectre: bool) {
    gc_allocate(a,failed,spectre,true);
    gc_header(a,slot,count);
}

fn gc_header(a: X64Asm&, slot: u32, count: u32) {
    if a.native_gc { x64_mov_ri32(a,RAX,slot); }
    else {
        x64_mov_rm(a,true,R10,R15,152);
        x64_mov_rm(a,false,RAX,R10,(4*(count+slot)) as i32);
    }
    x64_mov_mr(a,true,RDX,0,RAX);
}

// RDI points to a payload and RCX is the byte offset into it.
fn gc_read(m: const wdec::Module&, a: X64Asm&, storage: wtype::StorageType, signed: bool) {
    let width = gc_width(m,storage);
    if width == 1 {
        if signed { x64_load_idx8_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx8_zx(a,RAX,RDI,RCX); }
    } else if width == 2 {
        if signed { x64_load_idx16_sx(a,false,RAX,RDI,RCX); }
        else { x64_load_idx16_zx(a,RAX,RDI,RCX); }
    } else if width == 4 {
        x64_load_idx32(a,RAX,RDI,RCX);
        if gc_compressed(m,storage) { gc_expand(a,storage.val_type.ref_type.heap.kind == wtype::HeapKind.Extern); }
    } else if width == 16 {
        x64_add_rr(a,true,RDI,RCX);
        x64_vector_move(a,false,0,RDI,0);
        x64_sub_ri(a,true,RSP,16);
        x64_vector_move(a,true,0,RSP,0);
        return;
    } else { x64_load_idx64(a,RAX,RDI,RCX); }
    x64_push(a,RAX);
}

// ABI 5 aligns fields in declaration order up to eight bytes.
// All offsets are computed once when lowering the type section.
fn store_struct_new(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    offsets: const u32[:], slot: u32, count: u32, failed: i64, null_trap: i64, spectre: bool) {
    let ty = m.subtypes[ins.a];
    if ty.has_descriptor {
        // Leave the descriptor in the recorded stack slot until after
        // gc_reserve. The collecting host may rewrite it during allocation.
        x64_mov_rm(a,true,RAX,RSP,0);
        x64_test_rr(a,true,RAX,RAX);
        x64_jcc(a,CC_E,null_trap);
    }
    let bytes = struct_bytes(m,ty,offsets);
    x64_mov_ri32(a,RCX,bytes);
    gc_reserve(a,slot,count,failed,spectre);
    struct_fields(a,m,ty,offsets,bytes,ins.opcode == 0xfb01 || ins.opcode == 0xfb21);
}

fn struct_bytes(m: const wdec::Module&, ty: wtype::SubTypeRec, offsets: const u32[:]) -> u32 {
    var bytes: u32 = if ty.has_descriptor { 16 } else { 8 };
    if ty.len1 > 0 {
        let last = ty.start1+ty.len1-1;
        bytes = (offsets[last]+gc_width(m,m.fields[last].storage)+7)&0xfffffff8;
    }
    return bytes;
}

fn struct_fields(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, offsets: const u32[:],
                 bytes: u32, defaults: bool) {
    x64_mov_rr(a,true,RDI,RDX);
    if defaults {
        if bytes > 8 {
            x64_add_ri(a,true,RDI,8);
            x64_mov_ri32(a,RCX,(bytes-8)>>3);
            x64_xor_rr(a,false,RAX,RAX);
            a.code.append("\xf3\x48\xab"); // rep stosq
        }
    }
    if ty.has_descriptor {
        x64_pop(a,RAX);
        gc_compress(a);
        x64_mov_mr(a,false,RDX,8,RAX);
    }
    if !defaults {
        for j in ty.len1 {
            let at = ty.start1+ty.len1-1-j;
            let storage = m.fields[at].storage;
            gc_pop(a,gc_width(m,storage));
            if gc_compressed(m,storage) { gc_compress(a); }
            let width = gc_width(m,storage);
            if width == 4 || width == 8 {
                x64_mov_mr(a,width == 8,RDI,offsets[at] as i32,RAX);
            } else {
                x64_mov_ri32(a,RCX,offsets[at]);
                gc_write(a,width);
            }
        }
    }
    x64_mov_rr(a,true,RAX,RDX);
}

fn store_struct_access(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    offsets: const u32[:], null_trap: i64, spectre: bool) {
    let at = m.subtypes[ins.a].start1+ins.b;
    let storage = m.fields[at].storage;
    let write = ins.opcode == 0xfb05;
    if write { gc_pop(a,gc_width(m,storage)); }
    x64_pop(a,RDI);
    x64_test_rr(a,true,RDI,RDI);
    x64_jcc(a,CC_E,null_trap);
    if spectre { store_fence(a); }
    let width = gc_width(m,storage);
    if !write && (width == 4 || width == 8) && !gc_compressed(m,storage) {
        x64_mov_rm(a,width == 8,RAX,RDI,offsets[at] as i32);
        x64_push(a,RAX);
        return;
    }
    x64_mov_ri32(a,RCX,offsets[at]);
    if write {
        if gc_compressed(m,storage) {
            gc_mark_card(a);
            gc_compress(a);
        }
        gc_write(a,gc_width(m,storage));
    } else { gc_read(m,a,storage,ins.opcode == 0xfb03); }
}

// Both conversions preserve null and heap object identity. Internal
// references to opaque host values use an InternalExternBox (kind 4).
fn store_convert_ref(a: X64Asm&, internalize: bool, failed: i64, spectre: bool) {
    let done = x64_new_label(a);
    let integer = x64_new_label(a);
    x64_pop(a,RAX);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,done);
    x64_mov_ri32(a,RCX,1);
    x64_test_rr(a,false,RAX,RCX);
    x64_jcc(a,CC_NE,integer);
    if internalize {
        // Host handles have low bits 010. All heap addresses are aligned.
        x64_mov_ri32(a,RCX,7);
        x64_test_rr(a,false,RAX,RCX);
        x64_jcc(a,CC_E,done);
        x64_mov_ri32(a,RCX,16);
        gc_allocate(a,failed,spectre,a.native_gc);
        x64_mov_ri32(a,RCX,4);
        x64_mov_mr(a,true,RDX,0,RCX);
        x64_mov_mr(a,true,RDX,8,RAX);
        x64_mov_rr(a,true,RAX,RDX);
    } else {
        if spectre { store_fence(a); }
        x64_mov_rm(a,false,RCX,RAX,0);
        x64_cmp_ri(a,false,RCX,4);
        x64_jcc(a,CC_NE,done);
        x64_mov_rm(a,true,RAX,RAX,8);
    }
    x64_jmp(a,done);
    x64_bind(a,integer);
    if internalize { x64_mov_rr(a,false,RAX,RAX); }
    else {
        x64_mov_ri64(a,RCX,0x5754493300000000);
        x64_or_rr(a,true,RAX,RCX);
    }
    x64_bind(a,done);
}

// Within one native module, references to functions are one-based
// indices and object headers carry local type indices. Compare only
// against the closed set accepted by the validator for this cast.
fn native_type_check(a: X64Asm&, m: const wdec::Module&, h: wtype::HeapType,
    function: bool, hit: i64, miss: i64) {
    let count: i64 = if function { wdec::mod_total_funcs(m) as i64 } else { m.subtypes.len };
    for i in count {
        var index = i as u32;
        if function {
            let ty,_ = wdec::mod_func_type_idx(m,index);
            index = ty;
        }
        let matches = if h.kind == wtype::HeapKind.ExactDefined { wval::equivalent_type(m,0,index,0,h.idx) }
            else { wval::defined_subtype(m,0,index,0,h.idx) };
        if !matches { continue; }
        if function { x64_cmp_ri(a,true,RAX,(i+1) as i32); }
        else { x64_cmp_ri(a,false,RDX,i as i32); }
        x64_jcc(a,CC_E,hit);
    }
    x64_jmp(a,miss);
}

// RDX holds the actual Store-global canonical ID. Compare the ancestor
// at the target's depth with the target's ID in the instance's type map.
// This also handles equivalent declarations in separate recursion groups.
fn store_match_type(a: X64Asm&, m: const wdec::Module&, h: wtype::HeapType, slot: u32,
    miss: i64, spectre: bool) {
    if a.native_gc {
        let accepted = x64_new_label(a);
        native_type_check(a,m,h,false,accepted,miss);
        x64_bind(a,accepted);
        return;
    }
    let ty = m.subtypes[h.idx];
    if !ty.final_ && h.kind != wtype::HeapKind.ExactDefined {
        let depth = store_type_depth(m.subtypes,h.idx);
        x64_mov_rm(a,true,R10,R15,a.gc_state);
        x64_mov_rm(a,true,R10,R10,112);
        x64_shift_imm(a,true,4,RDX,6);
        x64_add_rr(a,true,R10,RDX);
        if depth < DISPLAY_LEN {
            x64_mov_rm(a,false,RDX,R10,(16+depth*4) as i32);
        } else {
            x64_mov_rm(a,false,RCX,R10,8);
            x64_cmp_ri(a,false,RCX,depth as i32);
            x64_jcc(a,CC_B,miss);
            if spectre { store_fence(a); }
            x64_mov_rm(a,true,R10,R10,56);
            x64_mov_rm(a,false,RDX,R10,(depth*4) as i32);
        }
    }
    x64_mov_rm(a,true,R10,R15,152);
    x64_mov_rm(a,false,RCX,R10,(4*slot) as i32);
    x64_cmp_rr(a,false,RDX,RCX);
    x64_jcc(a,CC_NE,miss);
}

// Leave the operand in place for casts and for both branch successors.
// The validator has already checked that the hierarchies agree.
fn store_ref_check(a: X64Asm&, m: const wdec::Module&, slots: const u32[:],
    h: wtype::HeapType, nullable: bool, hit: i64, miss: i64, spectre: bool, descriptor_trap: i64 = -1) {
    if descriptor_trap >= 0 {
        // Even a nullable cast traps on a null descriptor. Keep the
        // compressed identity in R8 while checking the object's type.
        x64_pop(a,R8);
        x64_test_rr(a,true,R8,R8);
        x64_jcc(a,CC_E,descriptor_trap);
        x64_shift_imm(a,true,5,R8,1);
    }
    x64_mov_rm(a,true,RAX,RSP,0);
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,if nullable { hit } else { miss });
    let k = h.kind;
    if k == wtype::HeapKind.Any || k == wtype::HeapKind.Extern || k == wtype::HeapKind.Func || k == wtype::HeapKind.Exn {
        x64_jmp(a,hit);
        return;
    }
    if k == wtype::HeapKind.None || k == wtype::HeapKind.NoExtern || k == wtype::HeapKind.NoFunc || k == wtype::HeapKind.NoExn {
        x64_jmp(a,miss);
        return;
    }
    let defined = store_indexed(k);
    if defined && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Func {
        if a.native_gc { native_type_check(a,m,h,true,hit,miss); return; }
        if spectre { store_fence(a); }
        x64_mov_rm(a,false,RDX,RAX,16);
        store_match_type(a,m,h,slots[h.idx],miss,spectre);
        x64_jmp(a,hit);
        return;
    }
    x64_mov_ri32(a,RCX,1);
    x64_test_rr(a,false,RAX,RCX);
    if k == wtype::HeapKind.I31 {
        x64_jcc(a,CC_NE,hit);
        x64_jmp(a,miss);
        return;
    }
    x64_jcc(a,CC_NE,if k == wtype::HeapKind.Eq { hit } else { miss });
    if spectre { store_fence(a); }
    x64_mov_rm(a,false,RDX,RAX,0);
    x64_mov_ri32(a,RCX,6);
    x64_and_rr(a,false,RCX,RDX);
    if k == wtype::HeapKind.Eq {
        x64_cmp_ri(a,false,RCX,4);
        x64_jcc(a,CC_E,miss);
    } else {
        let array = k == wtype::HeapKind.Array || (defined && m.subtypes[h.idx].comp_kind == wtype::CompositeKind.Array);
        x64_cmp_ri(a,false,RCX,if array { 2 } else { 0 });
        x64_jcc(a,CC_NE,miss);
        if defined {
            x64_shift_imm(a,false,5,RDX,3);
            store_match_type(a,m,h,slots[h.idx],miss,spectre);
            if descriptor_trap >= 0 {
                if spectre { store_fence(a); }
                x64_mov_rm(a,false,RDX,RAX,8);
                x64_cmp_rr(a,false,RDX,R8);
                x64_jcc(a,CC_NE,miss);
            }
        }
    }
    x64_jmp(a,hit);
}

// A malformed optional section contributes no hints, including any
// valid prefix before a truncated index. Indices include imports.
fn store_cold_functions(m: const wdec::Module&, cold: u8[>..]&) {
    for section in m.customs {
        if wdec::mod_slice(m,section.name) != "squid:cold" { continue; }
        let data = wdec::mod_slice(m,section.data);
        if data.len < 2 || data[0] != 1 { continue; }
        var r = wdec::reader_new(data,wtype::features_all_phase3_core());
        r.pos = 1;
        let count,err = wdec::r_u64(r);
        if !wtype::err_is_ok(err) || count > ((data.len-r.pos) as u64) { continue; }
        var indices: u32[>..] = [];
        var valid = true;
        for i in (count as i64) {
            let idx,e = wdec::r_u64(r);
            if !wtype::err_is_ok(e) { valid = false; break; }
            if idx >= m.imported_funcs && idx < wdec::mod_total_funcs(m) {
                indices.push((idx as u32)-m.imported_funcs);
            }
        }
        if valid && indices.len > 0 {
            if cold.len == 0 { cold.resize(m.functions.len,0); }
            for idx in indices { cold[idx] = 1; }
        }
    }
}

fn many_fixed_sites(m: const wdec::Module&, bi: i64, threshold: i64) -> bool {
    let b = m.bodies[bi];
    var sites: i64 = 0;
    var depth: i64 = 0;
    for ip in b.insns_start..b.insns_start+b.insns_len {
        let op = m.insns[ip].opcode;
        if depth != 0 {
            if (op >= 2 && op <= 4) || op == 0x1f { depth += 1; }
            if op == 0x0b { depth -= 1; }
        } else if op == 3 { depth = 1; }
        else if op == 0xfb00 || op == 0xfb01 {
            sites += 1;
            if sites >= threshold { return true; }
        }
    }
    return false;
}

// R10 starts with the aligned allocation size. Keep the arguments on
// the operand stack until after a possible collection, exactly as at an
// inline site. Each caller has its own return PC and its own root map.
fn fixed_constructor(a: X64Asm&, m: const wdec::Module&, id: i64, offsets: const u32[:],
                     slot: u32, count: u32, failed: i64, spectre: bool, defaults: bool) {
    let ty = m.subtypes[id];
    let bytes = struct_bytes(m,ty,offsets);
    let fits = x64_new_label(a);
    x64_mov_rm(a,true,R11,R15,a.gc_state);
    a.code.append("\x4d\x03\x13"); // add r10,[r11]
    x64_jcc(a,CC_B,failed);
    a.code.append("\x4d\x3b\x53\x08"); // cmp r10,[r11+8]
    x64_jcc(a,CC_BE,fits);
    a.code.append("\x49\x83\x7b\x40\x00"); // cmp qword [r11+64],0
    x64_jcc(a,CC_E,failed);
    x64_mov_ri32(a,RCX,bytes);
    x64_call(a,a.collect_nested);
    x64_test_rr(a,false,RAX,RAX);
    x64_jcc(a,CC_NE,failed);
    x64_mov_rm(a,true,R11,R15,a.gc_state);
    x64_mov_rm(a,true,R10,R11,0);
    x64_add_rr(a,true,R10,RCX);
    x64_jcc(a,CC_B,failed);
    a.code.append("\x4d\x3b\x53\x08");
    x64_jcc(a,CC_A,failed);
    x64_bind(a,fits);
    if spectre { store_fence(a); }
    x64_mov_rm(a,true,RDX,R11,0);
    x64_mov_mr(a,true,R11,0,R10);
    gc_header(a,slot,count);
    x64_pop(a,R11);
    struct_fields(a,m,ty,offsets,bytes,defaults);
    x64_push(a,R11);
    x64_ret(a);
}

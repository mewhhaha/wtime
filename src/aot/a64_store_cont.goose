namespace waot;

import binary;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.store_cont_layout;

// The private operand stack sits above the locals. Keep an additional
// return slot immediately below the caller's SP for the Store walker.
fn arm_return_site(a: A64Asm&, frame: u32, padding: u32 = 0) {
    if !a.store_mapped { return; }
    let count = a.store_locals.len+a.store_operands.len;
    if a.store_roots.len+count > 16777216 {
        a.store_map_failed = true;
        return;
    }
    binary::write_u32le(a.store_maps,(a.words.len*4) as u32);
    binary::write_u32le(a.store_maps,frame+padding-8);
    binary::write_u32le(a.store_maps,a.store_roots.len as u32);
    binary::write_u32le(a.store_maps,count as u32);
    for off in a.store_locals { a.store_roots.push(padding+off); }
    for off in a.store_operands { a.store_roots.push(padding+off); }
}

fn arm_operand_map(a: A64Asm&, m: const wdec::Module&, ip: i64, frame: u32) {
    a.store_operands.clear();
    if !a.store_mapped || ip < 0 { return; }
    var lo: i64 = 0;
    var hi = m.root_maps.len;
    while lo < hi {
        let mid = (lo+hi)/2;
        if m.root_maps[mid].instruction < ip { lo = mid+1; }
        else { hi = mid; }
    }
    if lo >= m.root_maps.len || m.root_maps[lo].instruction != ip {
        a.store_map_failed = true;
        return;
    }
    let layout = m.root_maps[lo];
    for word in m.root_words[layout.start..layout.end] {
        a.store_operands.push(frame-16-8*(layout.words-word));
    }
}

fn arm_cont_result(a: A64Asm&, m: const wdec::Module&, at: i64, count: i64, extra: bool) {
    var off: u32 = 8;
    for i in count {
        let low = off;
        if m.val_types[at+i].kind == wtype::ValKind.V128 {
            a64_ldr64_uoff(a,9,31,off+8);
            a64_push_x22(a,9);
            off += 8;
        }
        a64_ldr64_uoff(a,9,31,low);
        a64_push_x22(a,9);
        off += 8;
    }
    if extra {
        a64_ldr64_uoff(a,9,31,off);
        a64_push_x22(a,9);
    }
}

fn arm_cont_tag(a: A64Asm&, tag: u32, dst: u32) {
    a64_ldr64_uoff(a,9,28,176);
    a64_emit(a,0xb9400120|dst|(tag<<10));
}

fn arm_cont_call(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction, frame: u32,
                 handler: i64, failed: i64, targets: const i64[:]) -> bool {
    let l = cont_layout(m,ins);
    if l.words > 4096 || l.handle+l.inputs > 511 { return false; }
    let bytes = ((l.words*8+15)& -16) as u32;
    if bytes > 256 {
        a64_ldr64_uoff(a,9,28,40);
        a64_mov_imm64(a,10,(bytes as u64)+512);
        a64_add_rr(a,true,9,9,10);
        a64_get_sp(a,10);
        a64_cmp(a,10,9,3,a.traps[8]);
    }
    a64_frame(a,bytes,true);
    if l.handle != 0 {
        a64_ldr64_uoff(a,9,22,0);
        a64_str64_uoff(a,9,31,8);
    }
    let op = ins.opcode;
    if op >= 0xe3 && op <= 0xe5 {
        a64_mov_imm64(a,9,targets.len as u64);
        a64_str64_uoff(a,9,31,16);
        for target,i in targets {
            let at = (24+i*16) as u32;
            arm_cont_tag(a,m.resume_handlers[ins.pool_start+i].tag,10);
            a64_str64_uoff(a,10,31,at);
            a64_mov_imm64(a,10,if target < 0 { 1 } else { 0 });
            a64_str64_uoff(a,10,31,at+8);
        }
    }
    var cursor = ((l.inputs+l.handle)*8) as u32;
    var dest = (l.first*8) as u32;
    if op == 0xe5 {
        a64_ldr64_uoff(a,9,22,8);
        a64_str64_uoff(a,9,31,dest);
    }
    for i in l.n {
        let kind = m.val_types[l.at+i].kind;
        let size: u32 = if kind == wtype::ValKind.V128 { 16 } else { 8 };
        cursor -= size;
        a64_ldr64_uoff(a,9,22,cursor);
        if kind == wtype::ValKind.I32 || kind == wtype::ValKind.F32 { a64_mov_rr(a,false,9,9); }
        a64_str64_uoff(a,9,31,dest);
        if size == 16 {
            a64_ldr64_uoff(a,9,22,cursor+8);
            a64_str64_uoff(a,9,31,dest+8);
        }
        dest += size;
    }
    let kinds: u64[7] = [0,1,5,2,3,4,6];
    a64_mov_imm64(a,2,kinds[op-0xe0]);
    if op == 0xe2 { arm_cont_tag(a,ins.a,3); }
    else if op == 0xe4 || op == 0xe6 {
        arm_cont_tag(a,ins.b,3);
        a64_mov_imm64(a,10,32);
        a64_lslv(a,true,3,3,10);
        a64_mov_imm64(a,10,ins.a);
        a64_orr(a,true,3,3,10);
    } else if op == 0xe1 { a64_mov_imm64(a,3,(ins.a as u64)|((ins.b as u64)<<32)); }
    else { a64_mov_imm64(a,3,ins.a); }

    a64_ldr64_uoff(a,0,28,144);
    a64_mov_rr(a,true,1,28);
    a64_get_sp(a,4);
    a64_mov_imm64(a,5,l.words as u64);
    a64_ldr64_uoff(a,9,0,240);
    a64_cmp(a,9,31,0,a.traps[4]);
    // The host may keep this payload and resume it in a later invocation.
    // Publish a stable LR slot below it, outside the host callback frame.
    a64_frame(a,64,true);
    a64_add_imm(a,true,10,31,56);
    a64_str64_uoff(a,10,4,0);
    a64_emit(a,0x1000006b); // adr x11, .+12
    a64_str64_uoff(a,11,10,0);
    a64_emit(a,0xd63f0120); // blr x9
    arm_return_site(a,frame,bytes);
    a64_frame(a,64,false);
    a64_mov_rr(a,false,16,0);
    let no_throw = a64_new_label(a);
    a64_mov_imm64(a,15,255);
    a64_cmp(a,16,15,1,no_throw);
    a64_frame(a,bytes,false);
    a64_b(a,handler);
    a64_bind(a,no_throw);
    a64_cmp(a,16,31,1,failed);
    a64_mov_imm64(a,15,0);
    a64_add_imm(a,true,22,22,((l.inputs+l.handle)*8) as u32);
    if targets.len > 0 {
        a64_mov_imm64(a,10,32);
        a64_lsrv(a,true,0,0,10);
        for target,i in targets {
            if target < 0 { continue; }
            let next = a64_new_label(a);
            a64_mov_imm64(a,10,(1+i) as u64);
            a64_cmp(a,0,10,1,next);
            let tag,_ = wdec::mod_tag_type(m,m.resume_handlers[ins.pool_start+i].tag);
            let t = m.subtypes[tag.function];
            arm_cont_result(a,m,t.start1,t.len1,true);
            a64_frame(a,bytes,false);
            a64_b(a,target);
            a64_bind(a,next);
        }
    }
    arm_cont_result(a,m,l.out,l.count,op <= 0xe1);
    a64_frame(a,bytes,false);
    return true;
}

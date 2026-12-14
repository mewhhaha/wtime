namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.store_calls;

fn x64_value_slots(m: const wdec::Module&, start: i64, count: i64) -> i64 {
    var slots = count;
    for j in count {
        if m.val_types[start+j].kind == wtype::ValKind.V128 { slots += 1; }
    }
    return slots;
}

// ABI 5 callback. Word zero points at the guest return PC. The collector
// walks suspended stacks from that slot and the five GP saves below it.
fn store_suspend_stub(a: X64Asm&, label: i64, missing: i64, fuel: bool) {
    x64_bind(a,label);
    x64_mov_rr(a,true,RSI,R15);
    x64_mov_rm(a,true,RDI,R15,144);
    x64_mov_rm(a,true,RAX,RDI,if fuel { 224 } else { 240 });
    x64_test_rr(a,true,RAX,RAX);
    x64_jcc(a,CC_E,missing);
    if fuel { x64_mov_rr(a,true,RDX,RSP); }
    else { x64_mov_mr(a,true,R8,0,RSP); }
    let regs: u8[6] = [RBX,RBP,R12,R13,R14,R15];
    for r in regs { x64_push(a,r); }
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0");
    x64_sub_ri(a,true,RSP,96);
    store_host_xmm(a,0,true);
    a.code.append("\xff\xd0");
    store_host_xmm(a,0,false);
    x64_mov_rr(a,true,RSP,RBP);
    for i in regs.len { x64_pop(a,regs[regs.len-1-i]); }
    x64_mov_rr(a,false,R11,RAX);
    x64_shift_imm(a,true,5,RAX,32);
    x64_ret(a);
}

fn cont_tag(a: X64Asm&, tag: u32, dst: u8) {
    x64_mov_rm(a,true,dst,R15,176);
    x64_mov_rm(a,false,dst,dst,(4*tag) as i32);
}

// The operand stack grows down while the callback payload grows up.
// Reverse values, keeping the two words of each v128 in low/high order.
fn cont_results(a: X64Asm&, m: const wdec::Module&, at: i64, count: i64) -> i32 {
    var offset: i32 = 8;
    for i in count {
        let low = offset;
        if m.val_types[at+i].kind == wtype::ValKind.V128 {
            x64_mov_rm(a,true,RCX,R8,offset+8);
            x64_push(a,RCX);
            offset += 8;
        }
        x64_mov_rm(a,true,RCX,R8,low);
        x64_push(a,RCX);
        offset += 8;
    }
    return offset;
}

fn store_cont_call(a: X64Asm&, m: const wdec::Module&, ins: wdec::Instruction,
    targets: const i64[:], handler: i64, failed: i64, overflow: i64) -> i32 {
    let op = ins.opcode;
    let resume = op >= 0xe3 && op <= 0xe5;
    let suspend = op == 0xe2;
    let handle = if suspend { 0 } else { 1 };
    let first = 1+handle+(if resume { 1+2*targets.len } else { 0 });
    var at: i64 = 0;
    var n: i64 = 0;
    var out: i64 = 0;
    var count: i64 = 0;
    if suspend {
        let tag,_ = wdec::mod_tag_type(m,ins.a);
        let t = m.subtypes[tag.function];
        at = t.start1;
        n = t.len1;
        out = t.start2;
        count = t.len2;
    } else {
        let ft = m.subtypes[m.subtypes[ins.a].cont_func];
        at = ft.start1;
        if op == 0xe1 {
            n = ft.len1-m.subtypes[m.subtypes[ins.b].cont_func].len1;
        } else if op == 0xe6 {
            n = ft.len1-1;
            let peer = m.val_types[at+n].ref_type.heap.idx;
            let reply = m.subtypes[m.subtypes[peer].cont_func];
            out = reply.start1;
            count = reply.len1;
        } else if resume {
            out = ft.start2;
            count = ft.len2;
            if op == 0xe3 { n = ft.len1; }
            if op == 0xe4 {
                let tag,_ = wdec::mod_tag_type(m,ins.b);
                let exn = m.subtypes[tag.function];
                at = exn.start1;
                n = exn.len1;
            }
        }
    }
    let inputs = if op == 0xe5 { 1 } else { x64_value_slots(m,at,n) };
    var outputs = if op <= 0xe1 { 1 } else { x64_value_slots(m,out,count) };
    for target,i in targets {
        if target < 0 { continue; }
        let tag,_ = wdec::mod_tag_type(m,m.resume_handlers[ins.pool_start+i].tag);
        let t = m.subtypes[tag.function];
        let words = 1+x64_value_slots(m,t.start1,t.len1);
        if words > outputs { outputs = words; }
    }
    let words = if first+inputs > 1+outputs { first+inputs } else { 1+outputs };
    // Leave the original operands live for collection during the callback.
    // Extra space above the payload keeps results disjoint during unpacking.
    let bytes = (8*(words+outputs)) as i32;
    x64_mov_rr(a,true,R10,RSP);
    if bytes > 2048 {
        x64_mov_rr(a,true,RAX,RSP);
        x64_sub_ri(a,true,RAX,bytes+512);
        x64_mov_rm(a,true,RCX,R15,40);
        x64_cmp_rr(a,true,RAX,RCX);
        x64_jcc(a,CC_B,overflow);
    }
    x64_sub_ri(a,true,RSP,bytes);
    x64_mov_rr(a,true,R8,RSP);
    if !suspend {
        x64_mov_rm(a,true,RAX,R10,0);
        x64_mov_mr(a,true,R8,8,RAX);
    }
    if resume {
        x64_mov_ri64(a,RAX,targets.len as u64);
        x64_mov_mr(a,true,R8,16,RAX);
        for target,i in targets {
            let off = (24+16*i) as i32;
            cont_tag(a,m.resume_handlers[ins.pool_start+i].tag,RAX);
            x64_mov_mr(a,true,R8,off,RAX);
            x64_mov_ri32(a,RAX,if target < 0 { 1 } else { 0 });
            x64_mov_mr(a,true,R8,off+8,RAX);
        }
    }
    var cursor = (8*(inputs+handle)) as i32;
    var dest = (8*first) as i32;
    if op == 0xe5 {
        x64_mov_rm(a,true,RAX,R10,8);
        x64_mov_mr(a,true,R8,dest,RAX);
    }
    for i in n {
        let k = m.val_types[at+i].kind;
        let size: i32 = if k == wtype::ValKind.V128 { 16 } else { 8 };
        cursor -= size;
        x64_mov_rm(a,k != wtype::ValKind.I32 && k != wtype::ValKind.F32,RAX,R10,cursor);
        x64_mov_mr(a,true,R8,dest,RAX);
        if size == 16 {
            x64_mov_rm(a,true,RAX,R10,cursor+8);
            x64_mov_mr(a,true,R8,dest+8,RAX);
        }
        dest += size;
    }
    let kinds: u32[7] = [0,1,5,2,3,4,6];
    x64_mov_ri32(a,RDX,kinds[op-0xe0]);
    if suspend { cont_tag(a,ins.a,RCX); }
    else if op == 0xe4 || op == 0xe6 {
        cont_tag(a,ins.b,RCX);
        x64_shift_imm(a,true,4,RCX,32);
        x64_mov_ri32(a,RAX,ins.a);
        x64_or_rr(a,true,RCX,RAX);
    } else if op == 0xe1 { x64_mov_ri64(a,RCX,(ins.a as u64)|((ins.b as u64)<<32)); }
    else { x64_mov_ri32(a,RCX,ins.a); }
    x64_mov_ri64(a,R9,words as u64);
    x64_call(a,a.cont_op);
    a.collect_return = a.code.len;
    store_mem_regs(a);
    if handler >= 0 {
        x64_cmp_ri(a,false,R11,255);
        x64_jcc(a,CC_E,handler);
    }
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_NE,failed);
    x64_mov_rr(a,true,R8,RSP);
    x64_add_ri(a,true,RSP,bytes+(8*(inputs+handle)) as i32);
    for target,i in targets {
        if target < 0 { continue; }
        let next = x64_new_label(a);
        x64_cmp_ri(a,false,RAX,(1+i) as i32);
        x64_jcc(a,CC_NE,next);
        let tag,_ = wdec::mod_tag_type(m,m.resume_handlers[ins.pool_start+i].tag);
        let t = m.subtypes[tag.function];
        let off = cont_results(a,m,t.start1,t.len1);
        x64_mov_rm(a,true,RCX,R8,off);
        x64_push(a,RCX);
        x64_jmp(a,target);
        x64_bind(a,next);
    }
    if op <= 0xe1 {
        x64_mov_rm(a,true,RCX,R8,8);
        x64_push(a,RCX);
    } else {
        let _ = cont_results(a,m,out,count);
    }
    return bytes;
}

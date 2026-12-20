namespace waot;

import std;
import binary;
import types.types;
import decode.module;
import aot.x64_asm;

// Store ABI 5 uses R15 for the callee context and R11d for trap status.
// RBX holds the stack address to restore on a trap in the stack emitter.
let STORE_ARGS: u8[6] = [RDI,RSI,RDX,RCX,R8,R9];
let STORE_RETS: u8[7] = [RAX,RDX,RCX,RSI,RDI,R8,R9];

struct StoreSlot {
    fp: bool = false,
    vector: bool = false,
    wide: bool = false,
    reg: u8 = 0,
    spill: i32 = -1,
}

// Each direction has independent integer and XMM register sequences.
// Excess values from both sequences share a buffer in declaration order.
fn store_layout(m: const wdec::Module&, ty: wtype::SubTypeRec, results: bool, slots: StoreSlot[>..]&) -> i32 {
    let start = if results { ty.start2 } else { ty.start1 };
    let n = if results { ty.len2 } else { ty.len1 };
    let limit = if results { STORE_RETS.len } else { STORE_ARGS.len };
    var gp: i64 = 0;
    var fp: u8 = 0;
    var bytes: i32 = 0;
    for i in n {
        let kind = m.val_types[start+i].kind;
        var slot = StoreSlot {
            fp: kind == wtype::ValKind.F32 || kind == wtype::ValKind.F64 || kind == wtype::ValKind.V128,
            vector: kind == wtype::ValKind.V128,
            wide: kind == wtype::ValKind.F64 || kind == wtype::ValKind.I64 || kind == wtype::ValKind.Ref, ..
        };
        if slot.fp && fp < 8 {
            slot.reg = fp;
            fp += 1;
        } else if !slot.fp && gp < limit {
            slot.reg = if results { STORE_RETS[gp] } else { STORE_ARGS[gp] };
            gp += 1;
        } else {
            if slot.vector { bytes = (bytes+15)& -16; }
            slot.spill = bytes;
            bytes += if slot.vector { 16 } else { 8 };
        }
        slots.push(slot);
    }
    return (bytes+15)& -16;
}

// Host buffers pack values in declaration order without padding. A
// vector occupies two consecutive words, including on the operand stack.
fn store_bytes(slots: const StoreSlot[:]) -> i32 {
    var n: i32 = 0;
    for s in slots { n += if s.vector { 16 } else { 8 }; }
    return n;
}

fn x64_vector_move(a: X64Asm&, store: bool, reg: u8, base: u8, disp: i32) {
    a.code.push(0xf3);
    x64_rex(a,false,reg,0,base);
    a.code.push(0x0f);
    a.code.push(if store { 0x7f } else { 0x6f });
    x64_modrm_disp(a,reg,base,disp);
}

fn store_vector_global(a: X64Asm&, offset: u32, imported: bool, write: bool) {
    if imported {
        x64_mov_rm(a,true,RDX,R15,offset as i32);
        x64_vector_move(a,write,0,RDX,0);
    } else { x64_vector_move(a,write,0,R15,offset as i32); }
}

// Transfer raw bits between ABI slots and either a flat host buffer or
// the reversed operand stack. Only R10 is scratch, including on return.
fn store_pack(a: X64Asm&, slots: const StoreSlot[:], base: u8, offset: i32, reverse: bool, spill: u8) {
    var at = offset+(if reverse { store_bytes(slots) } else { 0 });
    for s in slots {
        let size: i32 = if s.vector { 16 } else { 8 };
        if reverse { at -= size; }
        let off = at;
        if !reverse { at += size; }
        if s.vector {
            if s.spill < 0 { x64_vector_move(a,false,s.reg,base,off); }
            else {
                for j in 2 {
                    x64_mov_rm(a,true,R10,base,off+(8*j) as i32);
                    x64_mov_mr(a,true,spill,s.spill+(8*j) as i32,R10);
                }
            }
            continue;
        }
        if s.spill >= 0 {
            x64_mov_rm(a,s.wide,R10,base,off);
            x64_mov_mr(a,true,spill,s.spill,R10);
        } else if s.fp {
            x64_mov_rm(a,s.wide,R10,base,off);
            x64_movq_xmm_gpr(a,s.reg,R10);
        } else { x64_mov_rm(a,s.wide,s.reg,base,off); }
    }
}

fn store_unpack(a: X64Asm&, slots: const StoreSlot[:], base: u8, offset: i32, reverse: bool, spill: u8, spill_off: i32 = 0) {
    var at = offset+(if reverse { store_bytes(slots) } else { 0 });
    for s in slots {
        let size: i32 = if s.vector { 16 } else { 8 };
        if reverse { at -= size; }
        let off = at;
        if !reverse { at += size; }
        if s.vector {
            if s.spill < 0 { x64_vector_move(a,true,s.reg,base,off); }
            else {
                for j in 2 {
                    x64_mov_rm(a,true,R10,spill,spill_off+s.spill+(8*j) as i32);
                    x64_mov_mr(a,true,base,off+(8*j) as i32,R10);
                }
            }
            continue;
        }
        if s.spill >= 0 {
            x64_mov_rm(a,s.wide,R10,spill,spill_off+s.spill);
        } else if s.fp {
            x64_movq_gpr_xmm(a,R10,s.reg);
            if !s.wide { x64_mov_rr(a,false,R10,R10); }
        } else if s.wide {
            x64_mov_mr(a,true,base,off,s.reg);
            continue;
        } else { x64_mov_rr(a,false,R10,s.reg); }
        x64_mov_mr(a,true,base,off,R10);
    }
}

// Save and restore StoreState spill pointers for re-entrant calls. The
// outgoing argument and result areas start at RSP and RSP+args.
fn store_spills(a: X64Asm&, state: u8, args: i32, results: i32, saved: i32, restore: bool) {
    for i in 2 {
        if (i == 0 && args == 0) || (i == 1 && results == 0) { continue; }
        let field: i32 = if i == 0 { 208 } else { 192 };
        let off = saved+(8*i) as i32;
        if restore { x64_mov_rm(a,true,R10,RSP,off); }
        else {
            x64_mov_rm(a,true,R10,state,field);
            x64_mov_mr(a,true,RSP,off,R10);
            x64_mov_rr(a,true,R10,RSP);
            if i == 1 { x64_add_ri(a,true,R10,args); }
        }
        x64_mov_mr(a,true,state,field,R10);
    }
}

fn store_save(a: X64Asm&) {
    x64_push(a,RBX);
    x64_push(a,RBP);
    x64_push(a,R12);
    x64_push(a,R13);
    x64_push(a,R14);
    x64_push(a,R15);
}

fn store_pop_saved(a: X64Asm&) {
    x64_pop(a,R15);
    x64_pop(a,R14);
    x64_pop(a,R13);
    x64_pop(a,R12);
    x64_pop(a,RBP);
    x64_pop(a,RBX);
}

fn store_restore(a: X64Asm&) {
    store_pop_saved(a);
    x64_ret(a);
}

// RAX is a checked StoreFuncRef. When this is the outermost body of
// a Store definition, hand its caller's return PC directly to the new
// target. A nested call first needs the adapter that translates the
// Store results back to the operand stack of its suspended caller.
fn store_tail_transfer(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, incoming: i32) {
    let nested = x64_new_label(a);
    x64_mov_rr(a,true,R10,RBP);
    x64_add_ri(a,true,R10,16+incoming);
    x64_cmp_rr(a,true,R10,RBX);
    x64_jcc(a,CC_NE,nested);
    var args: StoreSlot[>..] = [];
    if store_layout(m,ty,false,args) > 0 {
        // The target copies overflow arguments before any re-entry.
        // The existing return spill buffer belongs to our caller.
        x64_mov_rm(a,true,R10,R15,144);
        x64_mov_rm(a,true,R11,R10,216);
        x64_test_rr(a,true,R11,R11);
        x64_jcc(a,CC_E,nested);
        x64_mov_mr(a,true,R10,208,R11);
    }
    store_pack(a,args,RSP,0,true,R11);
    x64_mov_rr(a,true,RSP,RBX);
    store_pop_saved(a);
    x64_mov_rm(a,true,R10,RAX,8);
    x64_mov_rm(a,true,RAX,RAX,0);
    let enter = x64_new_label(a);
    x64_cmp_rr(a,true,R15,R10);
    x64_jcc(a,CC_E,enter);
    x64_mov_rr(a,true,R15,R10);
    x64_mov_rm(a,true,R14,R15,0);
    x64_mov_rm(a,true,R10,R15,24);
    x64_mov_rm(a,true,R13,R10,8);
    x64_bind(a,enter);
    a.code.append("\xff\xe0"); // jmp rax
    x64_bind(a,nested);
}

fn store_mem_regs(a: X64Asm&) {
    x64_mov_rm(a,true,R12,R15,0);
    x64_mov_rm(a,true,R10,R15,24);
    x64_mov_rm(a,true,R13,R10,8);
}

fn store_safepoint(a: X64Asm&, pc: i64, frame: u32, start: i64) {
    binary::write_u32le(a.safepoints,pc as u32);
    // A joined frame has the adapter's arguments and six register
    // saves above its locals. Root offsets from the bottom do not move.
    let size = if a.store_prefix == 0 { frame } else { (frame+a.store_prefix)|0x80000000 };
    binary::write_u32le(a.safepoints,size);
    binary::write_u32le(a.safepoints,start as u32);
    binary::write_u32le(a.safepoints,(a.roots.len-start) as u32);
}

// ABI 5 stores the active record in StoreState, shared by every instance.
// Guest exceptions return through each suspended call with R11d = 255.
// Ordinary traps still exit the whole activation and bypass Wasm catches.
fn store_check_exception(a: X64Asm&, handler: i64) {
    if !a.exceptions { return; }
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_NE,handler);
}

fn store_unwind_exception(a: X64Asm&) {
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    x64_mov_ri32(a,R11,255);
    x64_ret(a);
}

// A long list of uniform integer arguments is contiguous in the ABI
// spill buffer. Push in declaration order to form the reversed stack.
fn store_push_arguments(a: X64Asm&, args: const StoreSlot[:], padding: i32) -> bool {
    if args.len <= STORE_ARGS.len {
        for arg in args { if arg.fp { return false; } }
        for arg in args {
            if !arg.wide { x64_mov_rr(a,false,arg.reg,arg.reg); }
            x64_push(a,arg.reg);
        }
        if padding > 0 { x64_sub_ri(a,true,RSP,padding); }
        return true;
    }
    if args.len < STORE_ARGS.len+4 { return false; }
    let wide = args[0].wide;
    for arg in args { if arg.fp || arg.wide != wide { return false; } }
    for reg in STORE_ARGS {
        if !wide { x64_mov_rr(a,false,reg,reg); }
        x64_push(a,reg);
    }
    let again = x64_new_label(a);
    x64_mov_ri32(a,R10,(args.len-STORE_ARGS.len) as u32);
    x64_bind(a,again);
    x64_mov_rm(a,wide,RAX,R11,0);
    x64_push(a,RAX);
    x64_add_ri(a,true,R11,8);
    x64_sub_ri(a,false,R10,1);
    x64_jcc(a,CC_NE,again);
    if padding > 0 { x64_sub_ri(a,true,RSP,padding); }
    return true;
}

// A Wasm body checks its frame on entry, after the ABI adapter has
// already moved the arguments. Large adapters can exceed the caller's
// 4 KiB reserve. Check before writing any spill slots.
fn store_bridge_guard(a: X64Asm&, bytes: i32, exhausted: i64) {
    if bytes <= 3072 { return; }
    x64_lea_disp(a,R10,RSP,-bytes-1024);
    x64_mov_rm(a,true,R11,R15,40);
    x64_cmp_rr(a,true,R10,R11);
    x64_jcc(a,CC_B,exhausted);
}

fn store_incoming(a: const X64Asm&, bytes: i32) -> i32 {
    let slots = if a.tail_args > bytes { a.tail_args } else { bytes };
    // Keep the joined prefix a multiple of 16 so compact V3 frames
    // still have size 8 + 16*n even with an odd number of arguments.
    if a.store_finish >= 0 { return (slots+15)& -16; }
    return slots;
}

fn store_definition(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, body: i64, done: i64, stack: i64) {
    var args: StoreSlot[>..] = [];
    var rets: StoreSlot[>..] = [];
    let ab = store_layout(m,ty,false,args);
    let rb = store_layout(m,ty,true,rets);
    store_save(a);
    x64_mov_rr(a,true,RBX,RSP);
    store_mem_regs(a);
    x64_lea_disp(a,R14,R15,256);
    let bytes = store_bytes(args);
    let incoming = store_incoming(a,bytes);
    store_bridge_guard(a,incoming,stack);
    if ab+rb > 0 { x64_mov_rm(a,true,R10,R15,144); }
    if ab > 0 { x64_mov_rm(a,true,R11,R10,208); }
    if rb > 0 { x64_mov_rm(a,true,RBP,R10,192); }
    if !store_push_arguments(a,args,incoming-bytes) {
        if incoming > 0 { x64_sub_ri(a,true,RSP,incoming); }
        store_unpack(a,args,RSP,incoming-bytes,true,R11);
    }
    if a.store_finish >= 0 {
        a.store_prefix = (48+incoming) as u32;
        x64_jmp(a,body);
        x64_bind(a,a.store_finish);
    } else {
        // A separate body has one more return slot than a joined
        // definition. Its adapter holds no live guest roots. Stop at
        // this slot so signal and callback traces count the guest once.
        // The enclosing export or import restores the prior walk stop.
        if a.collect >= 0 {
            x64_mov_rm(a,true,R10,R15,144);
            x64_lea_disp(a,RAX,RSP,-8);
            x64_mov_mr(a,true,R10,64,RAX);
        }
        x64_call(a,body);
    }
    store_check_exception(a,done);
    store_pack(a,rets,RSP,0,true,RBP);
    x64_xor_rr(a,false,R11,R11);
    x64_jmp(a,done);
}

// Translate the flat export buffers into a call to a Store function.
fn store_export(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec) {
    var args: StoreSlot[>..] = [];
    var rets: StoreSlot[>..] = [];
    let ab = store_layout(m,ty,false,args);
    let rb = store_layout(m,ty,true,rets);
    let frame = ab+rb+24;
    store_save(a);
    x64_mov_rr(a,true,R15,RDI);
    // A continuation can enter an export directly on a small stack.
    // Include a possible host trampoline's flat buffers in this check.
    let needed = frame+store_bytes(args)+store_bytes(rets);
    if needed > 3072 {
        let overflow = x64_new_label(a);
        let ok = x64_new_label(a);
        store_bridge_guard(a,needed,overflow);
        x64_jmp(a,ok);
        x64_bind(a,overflow);
        x64_mov_ri32(a,RAX,8);
        store_restore(a);
        x64_bind(a,ok);
    }
    x64_mov_rr(a,true,R12,RSI);
    x64_mov_rr(a,true,R11,RDX);
    x64_mov_rr(a,true,RBX,RCX);
    x64_mov_rm(a,true,R14,R15,0);
    x64_mov_rm(a,true,RAX,R15,24);
    x64_mov_rm(a,true,R13,RAX,8);
    x64_sub_ri(a,true,RSP,frame);
    if ab+rb > 0 || a.collect >= 0 { x64_mov_rm(a,true,RBP,R15,144); }
    store_spills(a,RBP,ab,rb,ab+rb,false);
    store_pack(a,args,R11,0,false,RSP);
    if a.collect >= 0 {
        x64_mov_rm(a,true,R10,RBP,64);
        x64_mov_mr(a,true,RSP,ab+rb+16,R10);
        x64_mov_rr(a,true,R10,RSP);
        x64_sub_ri(a,true,R10,8);
        x64_mov_mr(a,true,RBP,64,R10);
    }
    a.code.append("\x41\xff\xd4"); // call r12
    if a.collect >= 0 {
        x64_mov_rm(a,true,R10,RSP,ab+rb+16);
        x64_mov_mr(a,true,RBP,64,R10);
    }
    store_spills(a,RBP,ab,rb,ab+rb,true);
    if ty.len2 > 0 {
        let skip = x64_new_label(a);
        x64_test_rr(a,false,R11,R11);
        x64_jcc(a,CC_NE,skip);
        store_unpack(a,rets,RBX,0,false,RSP,ab);
        x64_bind(a,skip);
    }
    x64_mov_rr(a,false,RAX,R11);
    x64_add_ri(a,true,RSP,frame);
    store_restore(a);
}

// Wasm preserves XMM8..13. SysV callbacks are free to overwrite them.
fn store_host_xmm(a: X64Asm&, off: i32, save: bool) {
    for i in 6 {
        let reg = (8+i) as u8;
        a.code.push(0xf3);
        x64_rex(a,false,reg,0,RSP);
        a.code.push(0x0f);
        a.code.push(if save { 0x7f } else { 0x6f });
        x64_modrm_disp(a,reg,RSP,off+(16*i) as i32);
    }
}

// All SysV callbacks have the same XMM preservation requirement. The
// caller passes the function address in RAX with RSP aligned to 16.
fn store_callback_bridge(a: X64Asm&, label: i64) {
    x64_bind(a,label);
    x64_sub_ri(a,true,RSP,104);
    store_host_xmm(a,0,true);
    a.code.append("\xff\xd0");
    store_host_xmm(a,0,false);
    x64_add_ri(a,true,RSP,104);
    x64_ret(a);
}

// HostFuncCtx starts with the synthetic memory base and host function
// index. The host callback takes (StoreState*, id, args, results).
fn store_host_tramp(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, bridge: i64) {
    var args: StoreSlot[>..] = [];
    var rets: StoreSlot[>..] = [];
    let ab = store_layout(m,ty,false,args);
    let rb = store_layout(m,ty,true,rets);
    let bytes = store_bytes(args);
    let frame = ((bytes+store_bytes(rets)+15)& -16)+8;
    store_save(a);
    x64_sub_ri(a,true,RSP,frame);
    x64_mov_rm(a,true,RBX,R15,16);
    if ab > 0 { x64_mov_rm(a,true,R11,RBX,208); }
    if rb > 0 { x64_mov_rm(a,true,RBP,RBX,192); }
    store_unpack(a,args,RSP,0,false,R11);
    x64_mov_rr(a,true,RDI,RBX);
    x64_mov_rm(a,false,RSI,R15,8);
    x64_mov_rr(a,true,RDX,RSP);
    x64_mov_rr(a,true,RCX,RSP);
    x64_add_ri(a,true,RCX,bytes);
    x64_mov_rm(a,true,RAX,RBX,184);
    x64_call(a,bridge);
    x64_mov_rr(a,false,R11,RAX);
    if ty.len2 > 0 {
        let skip = x64_new_label(a);
        x64_test_rr(a,false,R11,R11);
        x64_jcc(a,CC_NE,skip);
        store_pack(a,rets,RSP,bytes,false,RBP);
        x64_bind(a,skip);
    }
    x64_add_ri(a,true,RSP,frame);
    store_restore(a);
}

fn store_restore_context(a: X64Asm&, base: u8, off: i32) {
    x64_mov_rm(a,true,R14,base,off);
    x64_mov_rm(a,true,R15,base,off+8);
    x64_mov_rm(a,true,R12,R15,144);
}

// Within one body a nearby long JNE can serve several guards. A taken
// short JNE leaves ZF clear for the long JNE. Both instructions branch
// to the same trap exit, and copying the body preserves the rel8 offset.
fn store_import_guard(a: X64Asm&, exit: i64, last: i64&) {
    x64_test_rr(a,false,R11,R11);
    let delta = last-(a.code.len+2);
    if last >= 0 && delta >= -128 {
        if a.outlining { a.short_guards.push(X64LeafInstruction { start: last,end: a.code.len+2, .. }); }
        a.code.push(0x75);
        a.code.push(delta as! u8);
    } else {
        last = a.code.len;
        x64_jcc(a,CC_NE,exit);
    }
}

fn store_import(a: X64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec, index: i64, trap: i64, shared: i64, stack: i64) {
    var args: StoreSlot[>..] = [];
    var rets: StoreSlot[>..] = [];
    let ab = store_layout(m,ty,false,args);
    let rb = store_layout(m,ty,true,rets);
    let chain = ab+rb;
    let frame = chain+48;
    let padding = if index >= 0 && a.tail_args > 0 { a.tail_args-store_bytes(args) } else { 0 };
    let dest = 16+padding+store_bytes(args)-store_bytes(rets);
    let below = if dest < 0 { -dest } else { 0 };
    store_bridge_guard(a,below+frame+store_bytes(args)+store_bytes(rets),stack);
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    // Leave room for return values extending below the old frame.
    if dest < 0 { x64_sub_ri(a,true,RSP,-dest); }
    a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
    x64_push(a,R15);
    x64_push(a,R14);
    x64_sub_ri(a,true,RSP,frame);
    if index < 0 { x64_mov_mr(a,true,RSP,chain+24,RAX); }
    // Publish the paused Wasm call site for the host. RBP+8 is the
    // return slot in the caller. Save its actual segment boundary, since
    // an imported function may itself call a different native instance.
    x64_mov_rm(a,true,R12,R15,144);
    x64_mov_rm(a,true,RAX,R12,72);
    x64_mov_mr(a,true,RSP,chain,RAX);
    if a.collect >= 0 {
        x64_mov_rm(a,true,RAX,R12,64);
        x64_mov_mr(a,true,RSP,chain+8,RAX);
    } else {
        // Unmapped functions still publish the call site for backtraces.
        x64_mov_mr(a,true,RSP,chain+8,RBX);
    }
    x64_mov_rr(a,true,RAX,RBP);
    x64_add_ri(a,true,RAX,8);
    x64_mov_mr(a,true,RSP,chain+16,RAX);
    x64_mov_rr(a,true,RAX,RSP);
    x64_add_ri(a,true,RAX,chain);
    x64_mov_mr(a,true,R12,72,RAX);
    // The import bridge realigns the stack. Stop before its return PC
    // and resume at the outer mapped PC through the chain above.
    if a.collect >= 0 {
        x64_lea_disp(a,RAX,RSP,-8);
        x64_mov_mr(a,true,R12,64,RAX);
    }
    store_spills(a,R12,ab,rb,chain+32,false);
    store_pack(a,args,RBP,16+padding,true,RSP);
    if index < 0 { x64_mov_rm(a,true,R10,RSP,chain+24); }
    else {
        x64_mov_rm(a,true,R10,R15,160);
        x64_mov_rm(a,true,R10,R10,(8*index) as i32);
    }
    x64_mov_rm(a,true,R15,R10,8);
    x64_mov_rm(a,true,R14,R15,0);
    x64_mov_rm(a,true,RAX,R15,24);
    x64_mov_rm(a,true,R13,RAX,8);
    x64_mov_rm(a,true,RAX,R10,0);
    a.code.append("\xff\xd0");
    if shared >= 0 {
        x64_mov_rr(a,true,R10,RSP);
        x64_add_ri(a,true,R10,frame);
        x64_call(a,shared);
    } else { store_restore_context(a,RSP,frame); }
    if a.collect >= 0 {
        x64_mov_rm(a,true,R10,RSP,chain+8);
        x64_mov_mr(a,true,R12,64,R10);
    }
    x64_mov_rm(a,true,R10,RSP,chain);
    x64_mov_mr(a,true,R12,72,R10);
    store_spills(a,R12,ab,rb,chain+32,true);
    let caller_checks = a.caller_guards && index >= 0;
    if !caller_checks { x64_test_rr(a,false,R11,R11); }
    if a.exceptions {
        let normal = x64_new_label(a);
        x64_jcc(a,CC_E,normal);
        x64_cmp_ri(a,false,R11,255);
        x64_jcc(a,CC_NE,trap);
        store_mem_regs(a);
        store_unwind_exception(a);
        x64_bind(a,normal);
    } else if !caller_checks { x64_jcc(a,CC_NE,trap); }
    // Results replace the arguments and may overwrite both saved words.
    // Preserve R11d until the caller checks it. R13 is reloaded from
    // the memory descriptor immediately after pushing the return PC.
    let pc = if caller_checks { R13 } else { R11 };
    x64_mov_rm(a,true,pc,RBP,8);
    x64_mov_rm(a,true,R12,RBP,0);
    store_unpack(a,rets,RBP,dest,true,RSP,ab);
    x64_mov_rr(a,true,RSP,RBP);
    x64_add_ri(a,true,RSP,dest);
    x64_mov_rr(a,true,RBP,R12);
    x64_push(a,pc);
    store_mem_regs(a);
    if a.exceptions { x64_xor_rr(a,false,R11,R11); }
    x64_ret(a);
}

// ABI 5 has a direct pointer for memory zero and a descriptor array
// for indexed accesses. A descriptor holds base, byte length, page limit
// and flags. Reload the selected pair around a nonzero memory operation.
fn store_memory_desc(a: X64Asm&, index: u32, reg: u8) {
    if index == 0 { x64_mov_rm(a,true,reg,R15,24); }
    else {
        x64_mov_rm(a,true,reg,R15,168);
        x64_mov_rm(a,true,reg,reg,(index*8) as i32);
    }
}

fn store_select_memory(a: X64Asm&, index: u32) {
    store_memory_desc(a,index,R10);
    x64_mov_rm(a,true,R12,R10,0);
    x64_mov_rm(a,true,R13,R10,8);
}

fn store_grow_body(a: X64Asm&, index: u32) {
    x64_push(a,RBP);
    x64_mov_rr(a,true,RBP,RSP);
    a.code.append("\x48\x83\xe4\xf0");
    x64_sub_ri(a,true,RSP,96);
    store_host_xmm(a,0,true);
    x64_mov_rm(a,true,RDI,R15,144);
    store_memory_desc(a,index,RSI);
    x64_mov_rm(a,true,RAX,RDI,144);
    a.code.append("\xff\xd0");
    store_host_xmm(a,0,false);
    x64_mov_rr(a,true,RSP,RBP);
    x64_pop(a,RBP);
    store_mem_regs(a);
}

fn store_grow(a: X64Asm&, wide: bool, index: u32) {
    x64_pop(a,RDX);
    if !wide { x64_mov_rr(a,false,RDX,RDX); }
    if a.grow_helper >= 0 && index == 0 {
        a.grow_used = true;
        x64_call(a,a.grow_helper);
    } else {
        store_grow_body(a,index);
    }
    x64_push(a,RAX);
}

fn store_debit(a: X64Asm&, cost: u64, trap: i64, exit: i64 = -1) -> i64 {
    if cost == 0 { return -1; }
    let retry = x64_new_label(a);
    x64_bind(a,retry);
    x64_mov_rm(a,true,R10,R15,144);
    x64_mov_rm(a,true,RAX,R10,232);
    x64_sub_ri(a,true,RAX,cost as i32);
    var pc: i64 = -1;
    if a.refill >= 0 && exit >= 0 {
        let enough = x64_new_label(a);
        x64_jcc(a,CC_AE,enough);
        x64_mov_ri64(a,RCX,cost);
        x64_call(a,a.refill);
        pc = a.code.len;
        x64_test_rr(a,false,R11,R11);
        x64_jcc(a,CC_NE,exit);
        store_mem_regs(a);
        x64_jmp(a,retry);
        x64_bind(a,enough);
    } else { x64_jcc(a,CC_B,trap); }
    x64_mov_mr(a,true,R10,232,RAX);
    return pc;
}

// Only for Store modules compiled with the Spectre profile. Emit the
// barrier after the unsigned range check and before any data access.
fn store_fence(a: X64Asm&) {
    a.code.append("\x0f\xae\xe8"); // lfence
}

// The host installs a pointer to a 32-bit trap word for every Store.
// Generated modules may move between engines with different epoch settings.
fn store_poll_interrupt(a: X64Asm&, done: i64) {
    if done < 0 { return; }
    x64_mov_rm(a,true,R11,R15,216);
    x64_mov_rm(a,false,R11,R11,0);
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_NE,done);
}

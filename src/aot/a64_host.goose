namespace waot;

import std;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.a64_store_abi;
import aot.a64_threads;
import aot.native_exceptions;
import aot.library;

// A successful host call returns without a pending Wasm exception.
fn a64_host_return(a: A64Asm&) {
    a64_mov_imm64(a,15,0);
    a64_ret(a);
}

// X19 is the guest base, X20 its current length and X23 its reservation.
// Validate the whole range before adding the base. X17 is scratch.
fn a64_range(a: A64Asm&, offset: u32, length: u32, fault: i64, bound: u32 = 20) {
    a64_cmp(a,offset,bound,8,fault); // hi
    a64_sub_rr(a,true,17,bound,offset);
    a64_cmp(a,length,17,8,fault);
    a64_checked_index(a,offset,9); // ls
    // Also cover the preceding offset check, any immediate carry and
    // variable counts which cannot be made safe by masking the base.
    a64_spec_barrier(a);
}

// Host view descriptors follow the fixed header in the first 4 KiB.
fn a64_view_offset(a: const A64Asm&, memory: u32) -> u32 {
    return a.extra_base+(memory-1)*24;
}

fn a64_address(a: A64Asm&, memory: u32, reg: u32, length: u32, trap: i64) {
    if a.store_memory {
        // Imported memories may alias, and a peer can grow shared memory.
        // Consult the live descriptor before each access.
        arm_store_descriptor(a,memory,10);
        a64_ldr64_uoff(a,9,10,8);
        a64_range(a,reg,length,trap,9);
        a64_ldr64_uoff(a,9,10,0);
        a64_add_rr(a,true,reg,9,reg);
    } else if memory == 0 {
        a64_range(a,reg,length,trap);
        a64_add_rr(a,true,reg,19,reg);
    } else {
        let off = a64_view_offset(a,memory);
        a64_ldr64_uoff(a,9,26,off+8);
        a64_range(a,reg,length,trap,9);
        a64_ldr64_uoff(a,9,26,off);
        a64_add_rr(a,true,reg,9,reg);
    }
}

fn a64_scalar_code(op: u16) -> u32 {
    let codes: u32[23] = [
        0xB9400000,0xF9400000,0xB9400000,0xF9400000,
        0x39C00000,0x39400000,0x79C00000,0x79400000,
        0x39800000,0x39400000,0x79800000,0x79400000,0xB9800000,0xB9400000,
        0xB9000000,0xF9000000,0xB9000000,0xF9000000,
        0x39000000,0x79000000,0x39000000,0x79000000,0xB9000000
    ];
    return codes[op-0x28];
}

let A64_MEM64_GUARD_TAIL: u64 = 0x400000;
let A64_MEM32_GUARD_SIZE: u64 = 0x100400000; // 4 GiB + 4 MiB PROT_NONE

// Memory zero has a stable base and bound between calls and growth. Track a
// successful end check relative to an unchanged local in this basic block.
struct A64Range {
    local: i64 = -1,
    end: u32 = 0,
}

fn a64_register_access(a: A64Asm&, ins: const wdec::Instruction&, wide: bool,
                       depth: u32&, local: i64, checked: A64Range&,
                       pin_addr: i32 = -1, pin_data: i32 = -1, zero_store: bool = false) {
    let store = ins.opcode >= 0x36;
    let code = a64_scalar_code(ins.opcode);
    let shift = code>>30;
    let width: u32 = 1<<shift;
    let off = ins.u64_val as u32;
    let end = off+width;
    var addr: u32 = 0;
    var data: u32 = 0;
    if store {
        if pin_addr >= 0 {
            addr = pin_addr as u32;
            if zero_store {
                data = 31; // XZR/WZR
            } else if pin_data >= 0 {
                data = pin_data as u32;
            } else {
                if depth == 0 { a64_pop_x22(a, 0); depth = 1; }
                depth -= 1;
                data = depth;
            }
        } else if zero_store {
            if depth == 0 { a64_pop_x22(a, 0); depth = 1; }
            depth -= 1;
            addr = depth;
            data = 31;
        } else {
            if depth == 0 { a64_pop_x22(a, 1); }
            else if depth == 1 { a64_mov_rr(a, true, 1, 0); }
            if depth < 2 { a64_pop_x22(a, 0); depth = 2; }
            depth -= 2;
            addr = depth;
            data = addr + 1;
        }
    } else {
        if pin_addr >= 0 {
            addr = pin_addr as u32;
            if depth == 8 {
                for r in 0..8 { a64_push_x22(a, r as u32); }
                depth = 0;
            }
            data = depth;
            depth += 1;
        } else {
            if depth == 0 { a64_pop_x22(a, 0); depth = 1; }
            addr = depth - 1;
            data = addr;
        }
    }
    var a_use = addr;
    if !wide {
        if pin_addr >= 0 {
            a64_mov_rr(a, false, 17, addr);
            a_use = 17;
        } else {
            a64_mov_rr(a, false, addr, addr);
        }
    }
    let g32_cover = !wide && a.implicit_guards32 && (off as u64) + (width as u64) <= A64_MEM64_GUARD_TAIL;
    let g64_cover = wide && a.implicit_guards64 && (off as u64) + (width as u64) <= A64_MEM64_GUARD_TAIL;
    if g32_cover {
        // 4 GiB + 4 MiB PROT_NONE guard catches every out-of-bounds memory32 access in hardware.
    } else if g64_cover {
        if local < 0 || local != checked.local || checked.end < 1 {
            a64_cmp(a, a_use, 20, 2, a.memory_trap); // cmp x_addr, x20; b.hs memory_trap
            if local >= 0 { checked.local = local; checked.end = 1; }
        }
    } else if local < 0 || local != checked.local || end > checked.end {
        // ADDS X16,addr,#end. On unsigned wrap, CCMP forces C=0.
        // Otherwise C=1 iff the complete access fits in X20.
        a64_emit(a, 0xb1000010 | (end << 10) | (a_use << 5));
        a64_emit(a, 0xfa503280); // ccmp x20,x16,#0,lo
        a64_bcond(a, 3, a.memory_trap);
        if local >= 0 { checked.local = local; checked.end = end; }
    }
    if off == 0 {
        // Register offset [X19,Xa_use] instead of scaled immediate.
        a64_emit(a, (code ^ 0x01206800) | (a_use << 16) | (19 << 5) | data);
    } else {
        a64_add_rr(a, true, 16, 19, a_use);
        if (off & (width - 1)) == 0 {
            a64_emit(a, code | ((off >> shift) << 10) | (16 << 5) | data);
        } else if off <= 255 {
            // Unscaled LDUR/STUR handles unaligned offsets 1..255 in 1 instruction.
            a64_emit(a, (code ^ 0x01000000) | (off << 12) | (16 << 5) | data);
        } else {
            a64_add_imm(a, true, 16, 16, off);
            a64_emit(a, code | (16 << 5) | data);
        }
    }
}

fn a64_memory_access(a: A64Asm&, ins: wdec::Instruction, wide: bool, trap: i64) {
    let op = ins.opcode;
    let offset = ins.u64_val;
    // All accesses use [X0]. For a load the destination is W0/X0, for
    // a store the source is W1/X1. Signed narrow loads extend exactly once.
    let vector = (op >= 0xfd00 && op <= 0xfd0b) || op == 0xfd5c || op == 0xfd5d;
    let lane = op >= 0xfd54 && op <= 0xfd5b;
    let code: u32 = if vector || lane { 0 } else { a64_scalar_code(op) };
    if op == 0xFD0B { a64_emit(a,0x3CC106C0); } // ldr q0,[x22],#16
    else if lane { a64_add_imm(a,true,22,22,16); }
    else if !vector && op >= 0x36 { a64_pop_x22(a,1); }
    a64_pop_x22(a,0);
    if !wide { a64_mov_rr(a,false,0,0); }
    if offset != 0 {
        a64_mov_imm64(a,2,offset);
        a64_emit(a,0xAB020000); // adds x0,x0,x2
        a64_bcond(a,2,trap);
    }
    let log_size: u32 = if lane { op&3 } else { code>>30 };
    let bytes: u64 = if !vector { (1 as u64)<<log_size }
        else if op == 0xfd00 || op == 0xfd0b { 16 }
        else if op >= 0xfd07 && op <= 0xfd0a { (1 as u64)<<(op-0xfd07) }
        else if op == 0xfd5c { 4 } else { 8 };
    a64_mov_imm64(a,2,bytes);
    a64_address(a,ins.b,0,2,trap);
    if lane {
        // The vector starts 24 bytes below the current operand cursor.
        // A load replaces the address with the new high half, so move
        // the overlapping words in descending address order.
        let load = 0x39400000 | (log_size<<30);
        let store = 0x39000000 | (log_size<<30);
        a64_sub_imm(a,true,3,22,24);
        let lane_bits = (ins.aux as u32)<<10;
        if op < 0xfd58 {
            a64_emit(a,load|1);
            a64_emit(a,store|lane_bits|(3<<5)|1);
            a64_ldr64_uoff(a,0,3,8);
            a64_ldr64_uoff(a,1,3,0);
            a64_push_x22(a,0);
            a64_push_x22(a,1);
        } else {
            a64_emit(a,load|lane_bits|(3<<5)|1);
            a64_emit(a,store|1);
        }
    } else if vector && op != 0xfd0b {
        if op == 0xfd00 { a64_emit(a,0x3DC00000); } // ldr q0,[x0]
        else if op <= 0xfd06 {
            a64_emit(a,0xfd400000); // ldr d0,[x0]
            // sxtl or uxtl, with immh encoding the source lane width.
            let lane_size: u32 = 8 << ((op-0xfd01)/2);
            a64_emit(a,(if (op&1)==1 { 0x0f00a400 } else { 0x2f00a400 }) | (lane_size<<16));
        } else if op <= 0xfd0a {
            a64_emit(a,0x4d40c000 | (((op-0xfd07) as u32)<<10)); // ld1r
        } else {
            // Scalar SIMD loads clear the remaining bits of the vector.
            a64_emit(a,if op==0xfd5c { 0xbd400000 } else { 0xfd400000 });
        }
        a64_sub_imm(a,true,22,22,16);
        a64_emit(a,0x3D8002C0); // str q0,[x22]
    } else if op == 0xFD0B { a64_emit(a,0x3D800000); } // str q0,[x0]
    else {
        a64_emit(a,code|(if op < 0x36 { 0 } else { 1 }));
        if op < 0x36 { a64_push_x22(a,0); }
    }
}

fn a64_memory_pages(a: A64Asm&, op: u16, wide: bool, shift: u8, index: u32) {
    if a.store_memory {
        arm_store_pages(a,op,wide,shift,index);
        return;
    }
    if index != 0 {
        a64_mov_rr(a,true,10,20);
        a64_mov_rr(a,true,11,23);
        a64_ldr64_uoff(a,20,26,a64_view_offset(a,index)+8);
        a64_ldr64_uoff(a,23,26,a64_view_offset(a,index)+16);
    }
    a64_mov_imm64(a,2,shift);
    a64_lsrv(a,true,0,20,2);
    if op == 0x40 {
        let failed = a64_new_label(a);
        let done = a64_new_label(a);
        a64_pop_x22(a,1);
        if !wide { a64_mov_rr(a,false,1,1); }
        a64_sub_rr(a,true,3,23,20);
        a64_lsrv(a,true,3,3,2);
        a64_cmp(a,1,3,8,failed);
        a64_spec_barrier(a);
        a64_lslv(a,true,1,1,2);
        if index == 0 && (a.implicit_guards32 || a.implicit_guards64) {
            let skip_mp = a64_new_label(a);
            a64_cbz(a, true, 1, false, skip_mp);
            a64_mov_rr(a, true, 4, 0); // save old page count
            a64_mov_rr(a, true, 5, 1); // save delta bytes
            a64_add_rr(a, true, 0, 19, 20);
            a64_mov_imm64(a, 2, 3);    // PROT_READ|PROT_WRITE
            a64_syscall(a, 226);       // mprotect
            a64_cmp(a, 0, 31, 11, failed); // b.lt failed
            a64_mov_rr(a, true, 0, 4);
            a64_mov_rr(a, true, 1, 5);
            a64_bind(a, skip_mp);
        }
        a64_add_rr(a,true,20,20,1);
        a64_b(a,done);
        a64_bind(a,failed);
        a64_sub_rr(a,wide,0,31,31);
        a64_sub_imm(a,wide,0,0,1);
        a64_bind(a,done);
    }
    if index != 0 {
        if op == 0x40 { a64_str64_uoff(a,20,26,a64_view_offset(a,index)+8); }
        a64_mov_rr(a,true,20,10);
        a64_mov_rr(a,true,23,11);
    }
    a64_push_x22(a,0);
}

// Leaf thunks keep the descriptor in X9, the iovec cursor and count
// in X10 and X11, the output address in X12 and the total in X13.
fn a64_wasi_io(a: A64Asm&, write: bool, wide: bool) {
    let badfd = a64_new_label(a);
    let fault = a64_new_label(a);
    let next = a64_new_label(a);
    let transfer = a64_new_label(a);
    let done = a64_new_label(a);
    let end = a64_new_label(a);
    let width: u32 = if wide { 8 } else { 4 };
    for i in 4 {
        let reg: u32 = 12-(i as u32);
        a64_pop_x22(a,reg);
        if !wide || reg == 9 { a64_mov_rr(a,false,reg,reg); }
    }
    if write {
        a64_sub_imm(a,false,0,9,1);
        a64_mov_imm64(a,1,1);
        a64_cmp(a,0,1,8,badfd);
    } else { a64_cmp(a,9,31,1,badfd); }
    a64_mov_imm64(a,13,0);
    a64_mov_imm64(a,14,width);
    a64_range(a,12,14,fault);
    a64_add_rr(a,true,12,19,12);
    a64_mov_imm64(a,14,2*width);
    a64_bind(a,next);
    a64_cmp(a,11,31,0,done);
    a64_range(a,10,14,fault);
    a64_add_rr(a,true,3,19,10);
    if wide {
        a64_ldr64_uoff(a,1,3,0);
        a64_ldr64_uoff(a,2,3,8);
    } else {
        a64_emit(a,0xB9400061); // ldr w1,[x3]
        a64_emit(a,0xB9400462); // ldr w2,[x3,#4]
    }
    a64_add_imm(a,true,10,10,2*width);
    a64_sub_imm(a,true,11,11,1);
    a64_range(a,1,2,fault);
    a64_add_rr(a,true,1,19,1);
    a64_bind(a,transfer);
    a64_cmp(a,2,31,0,next);
    a64_mov_rr(a,true,0,9);
    a64_syscall(a,if write { 64 } else { 63 });
    a64_emit(a,0xB100101F); // cmn x0,#4 (EINTR)
    a64_bcond(a,0,transfer);
    a64_cmp(a,0,31,13,done);
    a64_add_rr(a,true,13,13,0);
    if write {
        a64_add_rr(a,true,1,1,0);
        a64_sub_rr(a,true,2,2,0);
        a64_b(a,transfer);
    }
    a64_bind(a,done);
    if wide { a64_str64_uoff(a,13,12,0); }
    else { a64_emit(a,0xB900018D); } // str w13,[x12]
    a64_mov_imm64(a,0,0);
    a64_b(a,end);
    a64_bind(a,badfd);
    a64_mov_imm64(a,0,8);
    a64_b(a,end);
    a64_bind(a,fault);
    a64_mov_imm64(a,0,21);
    a64_bind(a,end);
    a64_push_x22(a,0);
    a64_host_return(a);
}

fn a64_write_fd(a: A64Asm&, fd: u32, trap: i64) {
    let retry = a64_new_label(a);
    let done = a64_new_label(a);
    a64_bind(a,retry);
    a64_cmp(a,2,31,0,done);
    a64_mov_imm64(a,0,fd);
    a64_syscall(a,64);
    a64_emit(a,0xB100101F); // cmn x0,#4
    a64_bcond(a,0,retry);
    a64_cmp(a,0,31,13,trap);
    a64_sub_rr(a,true,2,2,0);
    a64_add_rr(a,true,1,1,0);
    a64_b(a,retry);
    a64_bind(a,done);
}

fn a64_decimal(a: A64Asm&, signed: bool, trap: i64) {
    let digits = a64_new_label(a);
    let write = a64_new_label(a);
    a64_pop_x22(a,2);
    a64_get_sp(a,1);
    a64_frame(a,32,true);
    a64_mov_rr(a,true,6,1);
    a64_mov_imm64(a,3,10);
    if signed {
        a64_mov_rr(a,true,7,2);
        a64_cmp(a,2,31,10,digits);
        a64_sub_rr(a,true,2,31,2);
    }
    a64_bind(a,digits);
    a64_udiv(a,true,4,2,3);
    a64_emit(a,0x9B038885); // msub x5,x4,x3,x2
    a64_add_imm(a,false,5,5,48);
    a64_emit(a,0x381FFC25); // strb w5,[x1,#-1]!
    a64_mov_rr(a,true,2,4);
    a64_cmp(a,2,31,1,digits);
    if signed {
        a64_cmp(a,7,31,10,write);
        a64_mov_imm64(a,5,45);
        a64_emit(a,0x381FFC25);
    }
    a64_bind(a,write);
    a64_sub_rr(a,true,2,6,1);
    a64_write_fd(a,1,trap);
    a64_frame(a,32,false);
}

let ARM_CLOCK_ORIGIN: u32 = 960;
let ARM_CLOCK_STEP: u32 = 968;

// Linux clock_gettime, X0 = clock ID on entry and nanoseconds on return.
fn a64_timestamp(a: A64Asm&) {
    a64_frame(a,16,true);
    a64_get_sp(a,1);
    a64_syscall(a,113);
    a64_ldr64_uoff(a,0,31,0);
    a64_ldr64_uoff(a,1,31,8);
    a64_frame(a,16,false);
    a64_mov_imm64(a,2,1000000000);
    a64_mul(a,true,0,0,2);
    a64_add_rr(a,true,0,0,1);
}

fn a64_clock(a: A64Asm&, wasi: bool, wall: bool) {
    let done = a64_new_label(a);
    let absolute = a64_new_label(a);
    let ready = a64_new_label(a);
    if wasi {
        a64_pop_x22(a,9);
        a64_pop_x22(a,0);
        a64_pop_x22(a,10);
        a64_mov_rr(a,false,10,10);
    } else { a64_mov_imm64(a,10,if wall { 0 } else { 1 }); }
    a64_ldr64_uoff(a,11,26,ARM_CLOCK_STEP);
    a64_mov_imm64(a,0,if wasi { 2 } else { 0 });
    a64_add_imm(a,true,1,11,1);
    a64_cmp(a,1,31,0,done);
    if wasi {
        a64_mov_imm64(a,0,21);
        a64_mov_imm64(a,1,8);
        a64_range(a,9,1,done);
        a64_mov_imm64(a,0,28);
        a64_mov_imm64(a,1,1);
        a64_cmp(a,10,1,8,done);
    }
    a64_mov_rr(a,true,0,10);
    a64_timestamp(a);
    a64_cmp(a,10,31,0,absolute);
    a64_ldr64_uoff(a,1,26,ARM_CLOCK_ORIGIN);
    a64_sub_rr(a,true,0,0,1);
    a64_bind(a,absolute);
    a64_cmp(a,11,31,0,ready);
    a64_udiv(a,true,0,0,11);
    a64_mul(a,true,0,0,11);
    a64_bind(a,ready);
    if wasi {
        a64_add_rr(a,true,9,19,9);
        a64_str64_uoff(a,0,9,0);
        a64_mov_imm64(a,0,0);
    }
    a64_bind(a,done);
    a64_push_x22(a,0);
    a64_host_return(a);
}

fn a64_host_import(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, wide: bool, trap: i64) -> bool {
    let group = wdec::mod_slice(m,imp.module_span);
    let name = wdec::mod_slice(m,imp.name_span);
    let ft = m.subtypes[imp.type_idx];
    if group == "env" && (name == "gs_os_flush_stdout" || name == "emscripten_notify_memory_growth") {
        // Output is never buffered here, so there is nothing to flush.
        if ft.len1 > 1 || a64_slots(m,ft.start1,ft.len1) != ft.len1 || ft.len2 != 0 { return false; }
        if ft.len1 == 1 { a64_pop_x22(a,0); }
        a64_host_return(a);
        return true;
    }
    for i in ft.len1 {
        let kind = m.val_types[ft.start1+i].kind;
        if kind != wtype::ValKind.I32 && kind != wtype::ValKind.I64 { return false; }
    }
    if group == "env" && ft.len1 == 0 && ft.len2 == 1 && m.val_types[ft.start2].kind == wtype::ValKind.I64 &&
        (name == "gs_os_clock_ns" || name == "gs_os_time_ns" || name == "bench_clock") {
        a64_clock(a,false,name == "gs_os_time_ns");
        return true;
    }
    if group == "env" && (name == "gs_os_write_stdout" || name == "gs_os_write_stderr") {
        if ft.len2 > 1 { return false; }
        if ft.len2 == 1 && m.val_types[ft.start2].kind != wtype::ValKind.I32 &&
           m.val_types[ft.start2].kind != wtype::ValKind.I64 { return false; }
        if ft.len1 == 2 {
            a64_pop_x22(a,2);
            a64_pop_x22(a,1);
            if m.val_types[ft.start1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,1,1); }
            if m.val_types[ft.start1+1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,2,2); }
        } else if ft.len1 == 1 && !wide {
            a64_pop_x22(a,1);
            if m.val_types[ft.start1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,1,1); }
            a64_mov_imm64(a,2,32);
            a64_lsrv(a,true,2,1,2);
            a64_mov_rr(a,false,1,1);
        } else { return false; }
        a64_range(a,1,2,trap);
        a64_add_rr(a,true,1,19,1);
        a64_write_fd(a,if name == "gs_os_write_stdout" { 1 } else { 2 },trap);
        if ft.len2 == 1 { a64_push_x22(a,31); }
        a64_host_return(a);
        return true;
    }
    if ft.len2 == 1 && m.val_types[ft.start2].kind != wtype::ValKind.I32 { return false; }
    if (group == "wasi_snapshot_preview1" && name == "proc_exit") || (group == "goose" && name == "exit") {
        if ft.len1 != 1 || ft.len2 != 0 { return false; }
        a64_pop_x22(a,0);
        a64_exit(a);
        a64_b(a,trap);
        return true;
    }
    if group == "goose" && ft.len2 == 0 {
        if (name == "print_i64" || name == "print_u64") && ft.len1 == 1 {
            a64_decimal(a,name == "print_i64",trap);
        } else if name == "print_bool" && ft.len1 == 1 {
            let no = a64_new_label(a);
            let write = a64_new_label(a);
            a64_pop_x22(a,0);
            a64_mov_rr(a,false,0,0);
            a64_cmp(a,0,31,0,no);
            a64_rodata(a,1,"true");
            a64_mov_imm64(a,2,4);
            a64_b(a,write);
            a64_bind(a,no);
            a64_rodata(a,1,"false");
            a64_mov_imm64(a,2,5);
            a64_bind(a,write);
            a64_write_fd(a,1,trap);
        } else if name == "newline" && ft.len1 == 0 {
            a64_rodata(a,1,"\n");
            a64_mov_imm64(a,2,1);
            a64_write_fd(a,1,trap);
        } else if name == "write" && ft.len1 == 2 {
            a64_pop_x22(a,2);
            a64_pop_x22(a,1);
            a64_mov_rr(a,false,2,2);
            if !wide { a64_mov_rr(a,false,1,1); }
            a64_range(a,1,2,trap);
            a64_add_rr(a,true,1,19,1);
            a64_write_fd(a,1,trap);
        } else if name == "abort" { a64_b(a,trap); }
        else { return false; }
        a64_host_return(a);
        return true;
    }
    if group == "wasi_snapshot_preview1" && name == "clock_time_get" && ft.len1 == 3 && ft.len2 == 1 {
        a64_clock(a,true,false);
        return true;
    }
    if group == "wasi_snapshot_preview1" && (name == "fd_read" || name == "fd_write") {
        if ft.len1 != 4 || ft.len2 != 1 { return false; }
        a64_wasi_io(a,name == "fd_write",wide);
        return true;
    }
    return false;
}

fn a64_map(a: A64Asm&, bytes: u64, trap: i64) {
    a64_mov_imm64(a,0,0);
    a64_mov_imm64(a,1,bytes);
    a64_map_length(a,trap);
}

fn a64_map_length(a: A64Asm&, trap: i64) {
    a64_mov_imm64(a,2,3);
    a64_mov_imm64(a,3,0x4022); // private, anonymous, no reserve
    a64_mov_imm64(a,4,0xffffffffffffffff);
    a64_mov_imm64(a,5,0);
    a64_syscall(a,222);
    a64_cmp(a,0,31,13,trap);
}

// Fold validated integer expressions without emitting an initializer stack.
// Offsets must be known before instantiation, so never guess the value
// of an imported global or substitute zero for a non-constant operand.
fn a64_integer_constant(m: const wdec::Module&, span: wdec::ExprSpan) -> u64, bool {
    var stack: u64[>..<] = [];
    for i in span.start..span.start+span.len-1 {
        let ins = m.insns[i];
        let op = ins.opcode;
        if op == 0x41 { stack.push(ins.a); continue; }
        if op == 0x42 { stack.push(ins.u64_val); continue; }
        if stack.len < 2 { return 0,false; }
        let rhs = stack.pop();
        let lhs = stack.pop();
        var result: u64 = 0;
        if op == 0x6a || op == 0x7c { result = lhs+rhs; }
        else if op == 0x6b || op == 0x7d { result = lhs-rhs; }
        else if op == 0x6c || op == 0x7e { result = lhs*rhs; }
        else { return 0,false; }
        stack.push(if op < 0x7c { result&0xffffffff } else { result });
    }
    if stack.len != 1 { return 0,false; }
    return stack[0],true;
}

fn a64_constant(m: const wdec::Module&, span: wdec::ExprSpan) -> u64, bool {
    if span.len < 2 { return 0,false; }
    if span.len > 2 { return a64_integer_constant(m,span); }
    let ins = m.insns[span.start];
    if ins.opcode == 0xd0 { return 0,true; }
    if ins.opcode == 0xd2 { return (ins.a as u64)+1,true; }
    if ins.opcode == 0x41 || ins.opcode == 0x43 { return ins.a,true; }
    if ins.opcode == 0x42 || ins.opcode == 0x44 { return ins.u64_val,true; }
    return 0,false;
}

// The two banks share the same index and use X21 and X2 as their bases.
fn a64_high_bank(a: A64Asm&, m: const wdec::Module&) {
    a64_mov_imm64(a,2,8*(m.globals.len as u64));
    a64_add_rr(a,true,2,21,2);
}

// Darwin reports PROT_NONE as SIGBUS and unmapped pages as SIGSEGV.
fn mac_guard_action(a: A64Asm&, handler: i64) {
    a64_frame(a, 16, true);
    if handler >= 0 { a64_adr(a, 9, handler); } else { a64_mov_imm64(a, 9, 0); } // SIG_DFL
    a64_str64_uoff(a, 9, 31, 0);
    a64_mov_imm64(a, 9, if handler >= 0 { 0x4000000000 } else { 0 }); // empty mask, SA_SIGINFO
    a64_str64_uoff(a, 9, 31, 8);
    for signal in 10..12 {
        a64_mov_imm64(a, 0, signal as u64);
        a64_get_sp(a, 1);
        a64_syscall(a, MAC_SIGACTION);
    }
    a64_frame(a, 16, false);
}

fn mac_install_guard(a: A64Asm&, bounds_trap: i64, guard_window: u64, setup_trap: i64) {
    let handler = a64_new_label(a);
    let after = a64_new_label(a);
    let not_guard = a64_new_label(a);
    mac_guard_action(a, handler);
    a64_cbz(a, true, 0, true, setup_trap);
    a64_b(a, after);
    // X1=siginfo_t* (si_addr at +24), X2=ucontext_t* (uc_mcontext at +48).
    // The register file follows 16 bytes of exception state.
    a64_bind(a, handler);
    a64_ldr64_uoff(a, 3, 1, 24);
    a64_ldr64_uoff(a, 4, 2, 48);
    a64_ldr64_uoff(a, 4, 4, 16+19*8);
    a64_sub_rr(a, true, 5, 3, 4);
    a64_mov_imm64(a, 6, guard_window);
    a64_cmp(a, 5, 6, 2, not_guard);
    a64_b(a, bounds_trap);
    a64_bind(a, not_guard);
    a64_frame(a, 16, true);
    a64_str64_uoff(a, 30, 31, 0);
    mac_guard_action(a, -1);
    a64_ldr64_uoff(a, 30, 31, 0);
    a64_frame(a, 16, false);
    a64_ret(a);
    a64_bind(a, after);
}

fn a64_install_guard_sigsegv(a: A64Asm&, bounds_trap: i64, guard_window: u64, setup_trap: i64) {
    let handler = a64_new_label(a);
    let after = a64_new_label(a);
    let not_guard = a64_new_label(a);
    // rt_sigaction(SIGSEGV=11, &act, NULL, 8)
    a64_frame(a, 32, true);
    a64_adr(a, 9, handler);
    a64_str64_uoff(a, 9, 31, 0);      // sa_handler
    a64_mov_imm64(a, 9, 4);           // SA_SIGINFO
    a64_str64_uoff(a, 9, 31, 8);      // sa_flags
    a64_stp64(a, 31, 31, 31, 16);     // sa_restorer=0, sa_mask=0
    a64_mov_imm64(a, 0, 11);
    a64_get_sp(a, 1);
    a64_mov_imm64(a, 2, 0);
    a64_mov_imm64(a, 3, 8);
    a64_syscall(a, 134);              // rt_sigaction
    a64_frame(a, 32, false);
    a64_cbz(a, true, 0, true, setup_trap);
    a64_b(a, after);

    a64_bind(a, handler);
    // X0=sig, X1=siginfo_t* (si_addr at +16), X2=ucontext_t* (regs[19] at +336)
    a64_emit(a, 0xB9800823); // ldrsw x3, [x1, #8] (si_code)
    a64_cmp(a, 3, 31, 13, not_guard);
    a64_ldr64_uoff(a, 3, 1, 16);      // si_addr
    a64_ldr64_uoff(a, 4, 2, 336);     // uc_mcontext.regs[19] = mem0 base
    a64_sub_rr(a, true, 5, 3, 4);     // fault_addr - mem0_base
    a64_mov_imm64(a, 6, guard_window);
    a64_cmp(a, 5, 6, 2, not_guard);   // b.hs not_guard
    a64_b(a, bounds_trap);
    a64_bind(a, not_guard);
    a64_frame(a, 32, true);
    a64_stp64(a, 31, 31, 31, 0);
    a64_stp64(a, 31, 31, 31, 16);
    a64_mov_imm64(a, 0, 11);
    a64_get_sp(a, 1);
    a64_mov_imm64(a, 2, 0);
    a64_mov_imm64(a, 3, 8);
    a64_syscall(a, 134);
    a64_frame(a, 32, false);
    a64_ret(a);

    a64_bind(a, after);
}

fn a64_init_memory(a: A64Asm&, m: const wdec::Module&, trap: i64, library: bool, roles: const u8[:] = []) -> bool {
    for g,i in m.globals {
        let ins = m.insns[g.init.start];
        if g.init.len == 2 && ins.opcode == 0x23 {
            a64_ldr64_uoff(a,0,21,ins.a*8);
            a64_str64_uoff(a,0,21,(i as u32)*8);
            if g.ty.value.kind == wtype::ValKind.V128 {
                a64_high_bank(a,m);
                a64_ldr64_uoff(a,0,2,ins.a*8);
                a64_str64_uoff(a,0,2,(i as u32)*8);
            }
            continue;
        }
        if g.init.len == 2 && ins.opcode == 0xfd0c {
            a64_mov_imm64(a,0,ins.u64_val);
            a64_str64_uoff(a,0,21,(i as u32)*8);
            a64_high_bank(a,m);
            a64_mov_imm64(a,0,ins.u64_val2);
            a64_str64_uoff(a,0,2,(i as u32)*8);
            continue;
        }
        let v,ok = a64_constant(m,g.init);
        if !ok { return false; }
        a64_mov_imm64(a,0,v);
        a64_str64_uoff(a,0,21,(i as u32)*8);
    }
    var initial: u64 = 0;
    var limit: u64 = 0;
    if m.memories.len != 0 {
        let mem = m.memories[0];
        let shift = mem.page_size_log2;
        limit = if mem.index_type == wtype::IndexType.I64 {
            // goosew partitions memory64 into fixed regions, so a program can ask
            // for a large range with its own maximum, as on x64.
            if library { 1 << 44 } else if mem.limits.has_max { 1 << 43 } else { 1 << 36 }
        } else if shift == 0 { 0xffffffff } else { 4294967296 };
        if mem.limits.has_max && mem.limits.max < (limit>>shift) { limit = mem.limits.max<<shift; }
        if mem.limits.min > (limit>>shift) { return false; }
        initial = mem.limits.min<<shift;
    }
    a64_mov_imm64(a,23,limit);
    if library && m.memories.len > 0 {
        let shift = m.memories[0].page_size_log2;
        let done = a64_new_label(a);
        a64_ldr64_uoff(a,1,26,LIB_LIMIT);
        if m.memories[0].index_type == wtype::IndexType.I64 {
            let configured = a64_new_label(a);
            a64_cmp(a,1,31,1,configured);
            a64_mov_imm64(a,1,(if initial > 8589934592 { initial } else { 8589934592 })>>shift);
            a64_bind(a,configured);
        } else { a64_cmp(a,1,31,0,done); }
        a64_mov_imm64(a,2,initial>>shift);
        a64_cmp(a,1,2,3,a.traps[11]);
        a64_mov_imm64(a,2,limit>>shift);
        a64_cmp(a,1,2,2,done);
        a64_mov_imm64(a,2,shift);
        a64_lslv(a,true,23,1,2);
        a64_bind(a,done);
    }
    let use_guards = !library && (a.implicit_guards32 || a.implicit_guards64);
    if use_guards {
        let guard_window: u64 = if a.implicit_guards32 { A64_MEM32_GUARD_SIZE } else { limit + A64_MEM64_GUARD_TAIL };
        a64_mov_imm64(a, 0, 0);
        a64_mov_imm64(a, 1, guard_window);
        a64_mov_imm64(a, 2, 0);       // PROT_NONE
        a64_mov_imm64(a, 3, 0x4022);  // MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE
        a64_mov_imm64(a, 4, 0xffffffffffffffff);
        a64_mov_imm64(a, 5, 0);
        a64_syscall(a, 222);
        a64_cmp(a, 0, 31, 13, trap);
        a64_mov_rr(a, true, 19, 0);
        if initial > 0 {
            a64_mov_imm64(a, 1, initial);
            a64_mov_imm64(a, 2, 3);   // PROT_READ | PROT_WRITE
            a64_syscall(a, 226);      // mprotect
            a64_cmp(a, 0, 31, 11, trap);
        }
        if a.platform_call < 0 && limit >= 67108864 && m.memories[0].index_type == wtype::IndexType.I64 {
            a64_mov_rr(a, true, 0, 19);
            a64_mov_imm64(a, 1, guard_window);
            a64_mov_imm64(a, 2, 15);  // MADV_NOHUGEPAGE
            a64_syscall(a, 233);
        }
        if a.macos { mac_install_guard(a, a.memory_trap, guard_window, trap); }
        else { a64_install_guard_sigsegv(a, a.memory_trap, guard_window, trap); }
    } else if limit > 0 {
        a64_mov_imm64(a,0,0);
        a64_mov_rr(a,true,1,23);
        a64_map_length(a,trap);
        a64_mov_rr(a,true,19,0);
        if !library && a.platform_call < 0 && limit >= 67108864 && m.memories[0].index_type == wtype::IndexType.I64 {
            a64_mov_rr(a,true,1,23);
            a64_mov_imm64(a,2,15); // MADV_NOHUGEPAGE
            a64_syscall(a,233);
        }
    } else {
        a64_mov_imm64(a,0,0);
        a64_mov_rr(a,true,19,0);
    }
    a64_mov_imm64(a,20,initial);
    if library {
        a64_str64_uoff(a,19,26,LIB_MEMORY);
        a64_str64_uoff(a,20,26,LIB_LENGTH);
        a64_str64_uoff(a,23,26,LIB_CAPACITY);
    }
    for i in 1..m.memories.len {
        if library && roles[i] != 0 { continue; }
        let cap,ok = extra_capacity(m,i);
        if !ok { a64_b(a,a.traps[9]); continue; }
        if cap == 0 { continue; }
        let off = a64_view_offset(a,i as u32);
        a64_map(a,cap,trap);
        a64_str64_uoff(a,0,26,off);
        a64_mov_imm64(a,1,m.memories[i].limits.min<<m.memories[i].page_size_log2);
        a64_str64_uoff(a,1,26,off+8);
        a64_mov_imm64(a,2,cap);
        a64_str64_uoff(a,2,26,off+16);
    }
    for d in m.data {
        if d.mode != wdec::SegmentModeKind.Active { continue; }
        let offset,ok = a64_constant(m,d.offset_expr);
        if !ok { return false; }
        let bytes = wdec::mod_slice(m,d.bytes);
        a64_mov_imm64(a,0,offset);
        a64_mov_imm64(a,2,bytes.len as u64);
        a64_address(a,d.mem_idx,0,2,a.traps[2]);
        if bytes.len == 0 { continue; }
        a64_rodata(a,1,bytes);
        let copy = a64_new_label(a);
        a64_bind(a,copy);
        a64_emit(a,0x38401423); // ldrb w3,[x1],#1
        a64_emit(a,0x38001403); // strb w3,[x0],#1
        a64_sub_imm(a,true,2,2,1);
        a64_cmp(a,2,31,1,copy);
    }
    return true;
}

// Library calls need native stack where Linux system calls need none.
// Keep some below the guest's limit to report its exhaustion.
fn a64_native_stack(a: const A64Asm&) -> u64 { return if a.platform_call >= 0 { 8388608+65536 } else { 8388608 }; }

fn a64_start(a: A64Asm&, m: const wdec::Module&, funcs: const i64[:], trap: i64, before: i64 = -1) -> bool {
    // Keep Linux argv and envp on the original stack, which X25 holds. The Wasm
    // operands and globals have separate storage from native call frames.
    let stack = a64_native_stack(a);
    a64_map(a,stack+16777216+native_state_bytes(m),trap);
    a64_mov_imm64(a,1,stack);
    a64_add_rr(a,true,27,0,1);
    a64_add_imm(a,true,31,27,0);
    a64_mov_imm64(a,1,16777216);
    a64_add_rr(a,true,21,27,1);
    a64_mov_rr(a,true,22,21);
    if !a64_init_memory(a,m,trap,false) { return false; }
    if before >= 0 { a64_bl(a,before); }
    if m.has_start { a64_bl(a,funcs[m.start_func]); if m.tags.len > 0 { a64_cmp(a,15,31,1,trap); } }
    var entered = m.has_start;
    var returns_code = false;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let tidx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[tidx];
        if ty.len1 != 0 || ty.len2 > 1 || (ty.len2 == 1 && m.val_types[ty.start2].kind != wtype::ValKind.I32) { return false; }
        entered = true;
        a64_bl(a,funcs[ex.index]);
        if m.tags.len > 0 { a64_cmp(a,15,31,1,trap); }
        returns_code = ty.len2 == 1;
        break;
    }
    if !entered { return false; }
    if returns_code { a64_pop_x22(a,0); }
    else { a64_mov_imm64(a,0,0); }
    return true;
}

// Load a whole vector before storing it, including for overlaps shorter
// than 16 bytes. The byte loop handles the remainder without overreading.
fn a64_copy_vectors(a: A64Asm&, fill: bool, backward: bool, done: i64) {
    let chunks = a64_new_label(a);
    let bytes = a64_new_label(a);
    a64_emit(a,0xf100405f); // cmp x2,#16
    a64_bcond(a,3,bytes);
    if fill { a64_emit(a,0x4e010c20); } // dup v0.16b,w1
    a64_bind(a,chunks);
    if backward {
        a64_emit(a,0x3cdf0c20); // ldr q0,[x1,#-16]!
        a64_emit(a,0x3c9f0c00); // str q0,[x0,#-16]!
    } else {
        if !fill { a64_emit(a,0x3cc10420); } // ldr q0,[x1],#16
        a64_emit(a,0x3c810400); // str q0,[x0],#16
    }
    a64_sub_imm(a,true,2,2,16);
    a64_emit(a,0xf100405f); // cmp x2,#16
    a64_bcond(a,2,chunks);
    a64_cmp(a,2,31,0,done);
    a64_bind(a,bytes);
}

// X0 = destination, X1 = source or fill byte, X2 = length.
// Only the guest bulk helpers may clobber V0.
fn a64_copy(a: A64Asm&, fill: bool, overlap: bool, vectors: bool = false) {
    let next = a64_new_label(a);
    let done = a64_new_label(a);
    a64_cmp(a,2,31,0,done);
    if overlap && !fill {
        a64_cmp(a,0,1,9,next);
        a64_add_rr(a,true,0,0,2);
        a64_add_rr(a,true,1,1,2);
        if vectors { a64_copy_vectors(a,false,true,done); }
        let back = a64_new_label(a);
        a64_bind(a,back);
        a64_emit(a,0x385FFC23); // ldrb w3,[x1,#-1]!
        a64_emit(a,0x381FFC03); // strb w3,[x0,#-1]!
        a64_sub_imm(a,true,2,2,1);
        a64_cmp(a,2,31,1,back);
        a64_b(a,done);
    }
    a64_bind(a,next);
    if vectors { a64_copy_vectors(a,fill,false,done); }
    let byte_loop = a64_new_label(a);
    a64_bind(a,byte_loop);
    if fill { a64_emit(a,0x38001401); }
    else { a64_emit(a,0x38401423); a64_emit(a,0x38001403); }
    a64_sub_imm(a,true,2,2,1);
    a64_cmp(a,2,31,1,byte_loop);
    a64_bind(a,done);
}

fn a64_emit_bulk_mem0_helper(a: A64Asm&, fill: bool, wide: bool, trap: i64) {
    if !wide {
        a64_mov_rr(a, false, 0, 0);
        if !fill { a64_mov_rr(a, false, 1, 1); }
        a64_mov_rr(a, false, 2, 2);
    }
    a64_range(a, 0, 2, trap);
    a64_add_rr(a, true, 0, 19, 0);
    if !fill {
        a64_range(a, 1, 2, trap);
        a64_add_rr(a, true, 1, 19, 1);
    }
    a64_copy(a, fill, !fill, true);
    a64_ret(a);
}

fn a64_bulk(a: A64Asm&, m: const wdec::Module&, ins: wdec::Instruction, trap: i64, helper: i64) {
    let fill = ins.opcode == 0xfc0b;
    a64_pop_x22(a,2);
    a64_pop_x22(a,1);
    a64_pop_x22(a,0);
    let dst,_ = wdec::mod_memory_type(m,ins.a);
    let src,_ = wdec::mod_memory_type(m,ins.b);
    let dst64 = dst.index_type == wtype::IndexType.I64;
    let src64 = fill || src.index_type == wtype::IndexType.I64;
    if !dst64 { a64_mov_rr(a,false,0,0); }
    if !src64 { a64_mov_rr(a,false,1,1); }
    if !dst64 || !src64 { a64_mov_rr(a,false,2,2); }
    a64_address(a,ins.a,0,2,trap);
    if !fill { a64_address(a,ins.b,1,2,trap); }
    if helper < 0 { a64_copy(a,fill,true); }
    else { a64_bl(a,helper); }
}

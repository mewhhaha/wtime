namespace waot;

import std;
import types.types;
import decode.module;
import aot.x64_asm;
import aot.x64_host;

struct NumberCode {
    render: i64 = -1,
    integer: i64 = -1,
    decimal: i64 = -1,
    init: i64 = -1,
    failure: i64 = -1,
}

fn number_import(module_name: const u8[:], name: const u8[:]) -> bool {
    if module_name == "goose" {
        return name == "print_f64" || name == "print_f32" || name == "format_f64" || name == "format_f32";
    }
    return module_name == "env" && (name == "bench_input" || name == "bench_input_f64" || name == "gs_f64_digits");
}

// Private imports are linked only inside the trusted numeric support module.
// A byte goes into its scratch buffer, never directly into guest memory.
fn number_primitive(a: X64Asm&, name: const u8[:], failure: i64) {
    if name == "number_put" {
        x64_mov_rm(a, true, RCX, RSP, 16);
        x64_cmp_ri(a, true, RCX, 32);
        x64_jcc(a, CC_AE, failure);
        x64_mov_rm(a, false, RAX, RSP, 8);
        x64_add_ri(a, true, RCX, 96);
        x64_store_idx8(a, R14, RCX, RAX);
        host_return(a, 2, false);
    } else if name == "number_read" {
        let retry = x64_new_label(a);
        let done = x64_new_label(a);
        x64_sub_ri(a, true, RSP, 8);
        x64_bind(a, retry);
        x64_xor_rr(a, false, RAX, RAX);
        x64_xor_rr(a, false, RDI, RDI);
        x64_mov_rr(a, true, RSI, RSP);
        x64_mov_ri32(a, RDX, 1);
        x64_syscall(a);
        x64_cmp_ri(a, true, RAX, -4);
        x64_jcc(a, CC_E, retry);
        x64_cmp_ri(a, true, RAX, 1);
        x64_mov_ri32(a, RAX, 0xffffffff);
        x64_jcc(a, CC_NE, done);
        x64_xor_rr(a, false, RCX, RCX);
        x64_load_idx8_zx(a, RAX, RSP, RCX);
        x64_bind(a, done);
        x64_add_ri(a, true, RSP, 8);
        host_return(a, 0, true);
    } else {
        x64_jmp(a, failure);
    }
}

// One page of private linear memory plus 128 bytes each for context and
// globals. The last 32 bytes hold the formatted result. The library uses
// only fixed arrays, so it needs no allocator or mutable process state.
let NUMBER_FRAME: i32 = 65536 + 256;
let NUMBER_SAVED: i32 = NUMBER_FRAME + 32;

fn number_enter(a: X64Asm&, init: i64) {
    x64_push(a, R12); x64_push(a, R13); x64_push(a, R14); x64_push(a, R15);
    x64_sub_ri(a, true, RSP, NUMBER_FRAME);
    x64_mov_rr(a, true, R12, RSP);
    x64_mov_ri32(a, R13, 65536);
    x64_mov_rr(a, true, R15, RSP);
    x64_add_ri(a, true, R15, 65536);
    x64_mov_rr(a, true, R14, R15);
    x64_add_ri(a, true, R14, 128);
    x64_call(a, init);
}

fn number_leave(a: X64Asm&) {
    x64_mov_rr(a, true, RSI, R14);
    x64_add_ri(a, true, RSI, 96);
    x64_add_ri(a, true, RSP, NUMBER_FRAME);
    x64_pop(a, R15); x64_pop(a, R14); x64_pop(a, R13); x64_pop(a, R12);
}

// RSI points to the result in the SysV red zone below RSP. Copy or
// write it before any other calls or stack allocations.
fn number_digits(a: X64Asm&, packed: bool, wide: bool, failure: i64) {
    let finish = x64_new_label(a);
    let fits = x64_new_label(a);
    x64_mov_rr(a, true, R10, RAX);
    x64_mov_rr(a, true, R8, RAX);
    x64_shift_imm(a, true, 7, R8, 8);
    x64_movzx_r8(a, RCX, RAX);
    x64_mov_rm(a, wide, R9, RSP, 8);
    if packed {
        x64_mov_rm(a, false, RDI, RSP, 16);
        x64_mov_rm(a, false, RDX, RSP, 20);
    } else {
        x64_mov_rm(a, wide, RDI, RSP, 24);
        x64_mov_rm(a, wide, RDX, RSP, 16);
    }
    host_range(a, RDI, RDX, failure);
    x64_cmp_rr(a, true, RCX, RDX);
    x64_jcc(a, CC_BE, fits);
    x64_mov_rr(a, true, RCX, RDX);
    x64_bind(a, fits);
    x64_mov_ri32(a, RDX, 8);
    host_range(a, R9, RDX, failure);
    x64_mov_rr(a, true, RAX, RCX);
    x64_test_rr(a, true, R10, R10);
    x64_jcc(a, CC_E, finish);
    x64_add_rr(a, true, RDI, R12);
    a.code.push(0xf3); a.code.push(0xa4); // rep movsb
    x64_store_idx64(a, R12, R9, R8);
    x64_bind(a, finish);
    host_return(a, if packed { 3 } else { 4 }, true);
}

fn number_call(a: X64Asm&, m: const wdec::Module&, imp: wdec::ImportRec, code: NumberCode) {
    let name = wdec::mod_slice(m, imp.name_span);
    let ty = m.subtypes[imp.type_idx];
    if name == "bench_input" || name == "bench_input_f64" {
        if ty.len1 != 0 || ty.len2 != 1 { x64_jmp(a, code.failure); return; }
        number_enter(a, code.init);
        x64_call(a, if name == "bench_input" { code.integer } else { code.decimal });
        x64_pop(a, RAX);
        number_leave(a);
        let kind = m.val_types[ty.start2].kind;
        if kind == wtype::ValKind.I32 { x64_mov_rr(a, false, RAX, RAX); }
        if kind == wtype::ValKind.F32 {
            x64_movq_xmm_gpr(a, 0, RAX);
            x64_sse_op(a, 0xf2, 0x5a, 0, 0);
            x64_movq_gpr_xmm(a, RAX, 0);
        }
        host_return(a, 0, true);
        return;
    }
    let digits = name == "gs_f64_digits";
    let print = name == "print_f32" || name == "print_f64";
    let single = name == "print_f32" || name == "format_f32";
    if (digits && (ty.len1 < 3 || ty.len1 > 4)) || (print && ty.len1 != 1) ||
        (!digits && !print && ty.len1 != 2) || ty.len2 != (if print { 0 } else { 1 }) {
        x64_jmp(a, code.failure);
        return;
    }
    let arg = if digits { 0 } else { ty.len1 - 1 };
    let kind = m.val_types[ty.start1 + arg].kind;
    number_enter(a, code.init);
    x64_mov_rm(a, true, RAX, RSP, NUMBER_SAVED + ((ty.len1 - arg) * 8) as i32);
    if single != (kind == wtype::ValKind.F32) {
        x64_movq_xmm_gpr(a, 0, RAX);
        x64_sse_op(a, if single { 0xf2 } else { 0xf3 }, 0x5a, 0, 0);
        x64_movq_gpr_xmm(a, RAX, 0);
    }
    x64_push(a, RAX);
    x64_mov_ri32(a, RAX, if digits { 2 } else if single { 0 } else { 1 });
    x64_push(a, RAX);
    x64_call(a, code.render);
    x64_pop(a, RAX);
    number_leave(a);
    if print {
        x64_mov_ri32(a, RDI, 1);
        x64_mov_rr(a, true, RDX, RAX);
        host_write(a);
        host_return(a, 1, false);
    } else if digits {
        number_digits(a, ty.len1 == 3, m.val_types[ty.start1 + ty.len1 - 1].kind == wtype::ValKind.I64, code.failure);
    } else {
        x64_mov_rr(a, true, RCX, RAX);
        x64_mov_rm(a, m.val_types[ty.start1].kind == wtype::ValKind.I64, RDI, RSP, 16);
        x64_mov_ri32(a, RDX, 32);
        host_range(a, RDI, RDX, code.failure);
        x64_add_rr(a, true, RDI, R12);
        x64_mov_rr(a, true, RAX, RCX);
        a.code.push(0xf3); a.code.push(0xa4);
        host_return(a, 2, true);
    }
}

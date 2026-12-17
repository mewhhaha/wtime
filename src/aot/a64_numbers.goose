namespace waot;

import std;
import types.types;
import decode.module;
import aot.a64_asm;
import aot.number_imports;
import aot.a64_host;
import aot.a64_process;

// Numeric I/O and process support have independent linear memories. A
// formatting call can run even inside a guest goose.reserve callback.
let ARM_NUM_CTX: u32 = 896;
let ARM_DIGITS: u32 = 928;

fn a64_number_primitive(a: A64Asm&, name: const u8[:], trap: i64) {
    if name == "number_put" {
        a64_pop_x22(a,1);
        a64_pop_x22(a,0);
        a64_mov_imm64(a,2,32);
        a64_cmp(a,0,2,2,trap);
        a64_add_imm(a,true,2,26,ARM_DIGITS);
        a64_emit(a,0x38206841); // strb w1,[x2,x0]
    } else if name == "number_read" {
        let retry = a64_new_label(a);
        let done = a64_new_label(a);
        a64_frame(a,16,true);
        a64_bind(a,retry);
        a64_mov_imm64(a,0,0);
        a64_get_sp(a,1);
        a64_mov_imm64(a,2,1);
        a64_syscall(a,63);
        a64_emit(a,0xB100101F);
        a64_bcond(a,0,retry);
        a64_mov_imm64(a,1,0xffffffff);
        a64_cmp(a,0,2,1,done);
        a64_emit(a,0x394003E1); // ldrb w1,[sp]
        a64_bind(a,done);
        a64_frame(a,16,false);
        a64_push_x22(a,1);
    } else { a64_b(a,trap); return; }
    a64_host_return(a);
}

fn a64_float_convert(a: A64Asm&, narrow: bool) {
    a64_emit(a,0x9E670000); // fmov d0,x0
    a64_emit(a,if narrow { 0x1E624000 } else { 0x1E22C000 }); // fcvt
    a64_emit(a,if narrow { 0x1E260000 } else { 0x9E660000 });
}

fn a64_number_call(a: A64Asm&, m: const wdec::Module&, imp: wdec::ImportRec,
    lib: const wdec::Module&, labels: const i64[:], trap: i64) -> bool {
    let name = wdec::mod_slice(m,imp.name_span);
    let input = name == "bench_input" || name == "bench_input_f64";
    let digits = name == "gs_f64_digits";
    let print = name == "print_f32" || name == "print_f64";
    let single = name == "print_f32" || name == "format_f32";
    let scale = name == "frexp" || name == "ldexp";
    let target = if scale { "number_scale" } else if !input { "number_format" } else if name == "bench_input" { "number_integer" } else { "number_decimal" };
    var label: i64 = -1;
    for ex in lib.exports {
        if ex.kind == wtype::ExternalKind.Func && wdec::mod_slice(lib,ex.name) == target { label = labels[ex.index]; }
    }
    let ty = m.subtypes[imp.type_idx];
    if label < 0 || ty.len2 != (if print { 0 } else { 1 }) { return false; }
    if scale {
        if !scale_signature(m,imp) { return false; }
    } else if digits {
        if ty.len1 != 3 && ty.len1 != 4 { return false; }
    } else if ty.len1 != (if input { 0 } else if print { 1 } else { 2 }) { return false; }
    let arg = if digits || scale { 0 } else { ty.len1-1 };
    for i in ty.len1 {
        let k = m.val_types[ty.start1+i].kind;
        if i == arg {
            if k != wtype::ValKind.F32 && k != wtype::ValKind.F64 { return false; }
        } else if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 { return false; }
    }
    a64_frame(a,48,true);
    for reg,i in [19,20,21,23,30] { a64_str64_uoff(a,reg as u32,31,(i as u32)*8); }
    a64_context(a,ARM_NUM_CTX,false);
    if scale {
        // Retain the pointer until the private context is restored.
        a64_ldr64_uoff(a,0,22,0);
        a64_str64_uoff(a,0,31,40);
        a64_mov_imm64(a,0,if name == "frexp" { 1 } else { 0 });
        a64_push_x22(a,0);
    } else if !input {
        a64_ldr64_uoff(a,0,22,((ty.len1-1-arg) as u32)*8);
        if single != (m.val_types[ty.start1+arg].kind == wtype::ValKind.F32) { a64_float_convert(a,single); }
        a64_push_x22(a,0);
        a64_mov_imm64(a,0,if digits { 2 } else if single { 0 } else { 1 });
        a64_push_x22(a,0);
    }
    a64_bl(a,label);
    a64_context(a,ARM_NUM_CTX,true);
    for reg,i in [19,20,21,23,30] { a64_ldr64_uoff(a,reg as u32,31,(i as u32)*8); }
    if scale {
        if name == "frexp" {
            a64_ldr64_uoff(a,0,31,40);
            if m.val_types[ty.start1+1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,0,0); }
            a64_mov_imm64(a,2,4);
            a64_range(a,0,2,trap);
            a64_add_rr(a,true,0,19,0);
            a64_ldr64_uoff(a,1,26,ARM_DIGITS);
            a64_emit(a,0xB9000001); // str w1,[x0]
        }
        a64_frame(a,48,false);
        a64_host_return(a);
        return true;
    }
    a64_frame(a,48,false);
    a64_pop_x22(a,0);
    if input {
        let k = m.val_types[ty.start2].kind;
        if k == wtype::ValKind.F32 { a64_float_convert(a,true); }
        else if k == wtype::ValKind.I32 { a64_mov_rr(a,false,0,0); }
        else if k != wtype::ValKind.F64 && k != wtype::ValKind.I64 { return false; }
        a64_push_x22(a,0);
    } else if print {
        a64_add_imm(a,true,22,22,8);
        a64_mov_rr(a,true,2,0);
        a64_add_imm(a,true,1,26,ARM_DIGITS);
        a64_write_fd(a,1,trap);
    } else {
        let k = m.val_types[ty.start2].kind;
        if k != wtype::ValKind.I32 && k != wtype::ValKind.I64 { return false; }
        a64_mov_rr(a,true,5,0);
        let copied = a64_new_label(a);
        if digits {
            a64_pop_x22(a,6); // point
            if m.val_types[ty.start1+ty.len1-1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,6,6); }
            a64_mov_imm64(a,2,8);
            a64_range(a,6,2,trap);
            if ty.len1 == 3 {
                a64_pop_x22(a,0);
                a64_mov_imm64(a,2,32);
                a64_lsrv(a,true,2,0,2);
                a64_mov_rr(a,false,0,0);
            } else { a64_pop_x22(a,2); a64_pop_x22(a,0); }
            a64_add_imm(a,true,22,22,8);
            a64_range(a,0,2,trap);
            a64_cmp(a,5,31,0,copied);
            a64_mov_imm64(a,7,8);
            a64_asrv(a,true,7,5,7);
            a64_mov_imm64(a,3,255);
            a64_and(a,true,5,5,3);
            let fits = a64_new_label(a);
            a64_cmp(a,5,2,9,fits);
            a64_mov_rr(a,true,5,2);
            a64_bind(a,fits);
        } else {
            a64_add_imm(a,true,22,22,8);
            a64_pop_x22(a,0);
            if m.val_types[ty.start1].kind == wtype::ValKind.I32 { a64_mov_rr(a,false,0,0); }
            a64_mov_imm64(a,2,32);
            a64_range(a,0,2,trap);
        }
        a64_add_rr(a,true,0,19,0);
        a64_add_imm(a,true,1,26,ARM_DIGITS);
        a64_mov_rr(a,true,2,5);
        a64_copy(a,false,false);
        if digits { a64_add_rr(a,true,6,19,6); a64_str64_uoff(a,7,6,0); }
        a64_bind(a,copied);
        a64_push_x22(a,5);
    }
    a64_host_return(a);
    return true;
}

// Native code has to know the width of every dropped operand. Compiles a call
// whose last vector result is dropped to the path in the first argument. Its
// exit status is 74, made of the other two results.
import std;
import os;
import types.error;
import types.features;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.x64_codegen;

// (func $three (param v128 i32) (result v128 i64 v128) ...a loop...
//   local.get 0 i64.const 7 v128.const i64x2 5 6)
// (func $user (param v128) (result i32) (local i64 v128)
//   local.get 0 i32.const 3 call $three drop local.set 1 local.set 2
//   (i32.wrap_i64 (i64.add (i64x2.extract_lane 1 (local.get 2)) (i64.mul (local.get 1) (i64.const 10)))))
// (func (export "_start") (call $proc_exit (call $user (v128.const i64x2 3 4))))
let PROGRAM: u8[196] = [
    0, 97, 115, 109, 1, 0, 0, 0, 1, 21, 4, 96, 1, 127, 0, 96, 2, 123, 127, 3, 123, 126, 123, 96,
    1, 123, 1, 127, 96, 0, 0, 2, 36, 1, 22, 119, 97, 115, 105, 95, 115, 110, 97, 112, 115, 104, 111, 116,
    95, 112, 114, 101, 118, 105, 101, 119, 49, 9, 112, 114, 111, 99, 95, 101, 120, 105, 116, 0, 0, 3, 4, 3,
    1, 2, 3, 5, 3, 1, 0, 1, 7, 19, 2, 6, 109, 101, 109, 111, 114, 121, 2, 0, 6, 95, 115, 116,
    97, 114, 116, 0, 3, 10, 93, 3, 36, 0, 3, 64, 32, 1, 65, 1, 107, 34, 1, 13, 0, 11, 32, 0,
    66, 7, 253, 12, 5, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 11, 29, 2, 1,
    126, 1, 123, 32, 0, 65, 3, 16, 1, 26, 33, 1, 33, 2, 32, 2, 253, 29, 1, 32, 1, 66, 10, 126,
    124, 167, 11, 24, 0, 253, 12, 3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 16,
    2, 16, 0, 11,
];

fn ok(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn main() {
    let argv = args();
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    var m = wdec::Module {};
    var out: u8[>..] = [];
    assert(argv.len == 2);
    ok(wdec::decode_module(PROGRAM,features,limits,m));
    m.has_start = true;
    m.start_func = 3;
    // Validation alone leaves the widths out, so there is no code to run.
    ok(wval::validate_module(m,features,limits));
    let refused = waot::compile_x64_elf(m,false,true,"","",null,out);
    assert(refused.kind == wtype::ErrorKind.Validation && out.len == 0);
    ok(wval::validate_for_codegen(m,features,limits,false,true));
    ok(waot::compile_x64_elf(m,false,true,"","",null,out));
    assert(write_file(argv[1],out));
}

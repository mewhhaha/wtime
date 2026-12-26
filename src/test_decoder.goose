import std;
import os;
import types.error;
import types.features;
import decode.reader;
import decode.decoder;
import decode.module;

// Ports of wtime-decode's t008 dispatch and t024 external module audits.
// Keep the decoder isolated from validation, which needs a complete body.
fn check_instruction(data: const u8[:], expected: bool) -> bool {
    var m = wdec::Module {};
    var r = wdec::reader_new(data, wtype::features_all_phase3_core());
    var depth: i64 = 1;
    let _, err = wdec::decode_one_insn(r, m, depth, 10000000);
    return wtype::err_is_ok(err) == expected;
}

fn check_module(path: const u8[:]) -> bool {
    var data: u8[>..] = [];
    if !read_file(path, data) { return false; }
    var m = wdec::Module {};
    let cfg = wtype::config_all_phase3();
    let err = wdec::decode_module(data, cfg.features, cfg.limits, m);
    return wtype::err_is_ok(err);
}

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

fn reader_tests() {
    let features = wtype::features_all_phase3_core();
    let data: u8[22] = [
        0x80, 0x80, 0x80, 0x80, 0, 0xff, 0xff, 0xff, 0xff, 0x10,
        0xff, 0xff, 0xff, 0xff, 0x7f, 0xff, 0xff, 0xff, 0xff, 0x0f, 1, 2,
    ];
    var r = wdec::reader_new(data, features);
    let zero, e0 = wdec::r_u32(r);
    let _, e1 = wdec::r_u32(r);
    let neg, e2 = wdec::r_signed(r, 32);
    let _, e3 = wdec::r_signed(r, 32);
    require(wtype::err_is_ok(e0) && zero == 0 && !wtype::err_is_ok(e1), "t015 unsigned padding and overflow");
    require(wtype::err_is_ok(e2) && neg == -1 && !wtype::err_is_ok(e3), "t015 signed padding and overflow");
    let _, e4 = wdec::r_unsigned(r, 65);
    let _, e5 = wdec::r_signed(r, 0);
    require(!wtype::err_is_ok(e4) && !wtype::err_is_ok(e5) && r.pos == 20, "t015 invalid width");
    let _, e6 = wdec::r_byte(r);
    var child, ec = wdec::r_child(r, 1);
    require(wtype::err_is_ok(e6) && wtype::err_is_ok(ec) && wdec::r_offset(child) == 21, "t016 child offset");
    let b, eb = wdec::r_byte(child);
    let _, end = wdec::r_byte(child);
    require(wtype::err_is_ok(eb) && b == 2 && !wtype::err_is_ok(end), "t016 child bounds");
}

fn expression(m: wdec::Module&, data: const u8[:], wide: bool, valid: bool) -> wdec::Instruction {
    var r = wdec::reader_new(data, wtype::features_all_phase3_core());
    r.features.memory64 = wide;
    let span, e = wdec::decode_expr(r, m, 10000000);
    require(wtype::err_is_ok(e) == valid, "expression status");
    if !valid { return wdec::Instruction {}; }
    require(span.len == 2 && wdec::r_remaining(r) == 0, "expression length");
    return m.insns[span.start];
}

fn immediates() {
    var m = wdec::Module {};
    let block_bytes: u8[5] = [2, 0x63, 0, 0x0b, 0x0b];
    let refs: u8[2] = [0xd4, 0x0b];
    var r = wdec::reader_new(block_bytes, wtype::features_all_phase3_core());
    let span, eb = wdec::decode_expr(r, m, 10000000);
    require(wtype::err_is_ok(eb) && m.insns[span.start].imm_kind == wdec::IMM_BLOCK_TYPE, "t146 reference block");
    let result_type = wdec::block_ref_type(m.insns[span.start]);
    require(result_type.ref_type.nullable && result_type.ref_type.heap == wtype::heap_defined(0), "reference result");
    expression(m, refs, true, true);
    let load: u8[4] = [0x28, 0x40, 0, 0];
    var reader = wdec::reader_new(load, wtype::features_all_phase3_core());
    reader.features.multi_memory = false;
    var depth: i64 = 1;
    let _, em = wdec::decode_one_insn(reader, m, depth, 10000000);
    require(em.kind == wtype::ErrorKind.DisabledFeature, "t162 explicit memory index");
    let reserved: u8[4] = [0xfd, 0x9a, 1, 0x0b];
    let relaxed: u8[4] = [0xfd, 0x80, 2, 0x0b];
    let misc: u8[3] = [0xfc, 18, 0x0b];
    expression(m, reserved, true, false);
    expression(m, misc, true, false);
    let relaxed_op = expression(m, relaxed, true, true);
    require(relaxed_op.opcode == 0xfa00, "t020 relaxed opcode");
    let padded: u8[7] = [0x41, 0xff, 0xff, 0xff, 0xff, 0x7f, 0x0b];
    let i = expression(m, padded, true, true);
    require(i.imm_kind == wdec::IMM_I32 && i.a == 0xffffffff, "t021 padded signed constant");
    let offset: u8[9] = [0x28, 0, 0x80, 0x80, 0x80, 0x80, 0x80, 0, 0x0b];
    expression(m, offset, false, false);
    expression(m, offset, true, true);
    let resume: u8[7] = [0xe3, 0, 1, 0, 2, 3, 0x0b];
    let ins = expression(m, resume, true, true);
    require(ins.imm_kind == wdec::IMM_RESUME && ins.a == 0 && ins.aux == 0 && wdec::pool_len(ins) == 1, "t142 resume");
    let h = m.resume_handlers[wdec::pool_start(ins)];
    require(h.tag == 2 && !h.is_switch && h.label == 3, "t142 resume handler");
    let cast: u8[7] = [0xfb, 24, 3, 0, 0x70, 0x6f, 0x0b];
    let c = expression(m, cast, true, true);
    require(c.imm_kind == wdec::IMM_CAST && c.aux == 3 && c.a == 0, "t142 cast");
    require(wdec::heap_immediate(c).kind == wtype::HeapKind.Func
        && wdec::cast_target(c).kind == wtype::HeapKind.Extern, "abstract cast types");
    let indexed: u8[9] = [0xfb, 25, 1, 5, 0x80, 1, 0x81, 2, 0x0b];
    let br = expression(m, indexed, true, true);
    require(br.a == 5 && br.aux == 1 && wdec::heap_immediate(br) == wtype::heap_defined(128)
        && wdec::cast_target(br) == wtype::heap_defined(257), "indexed cast types and branch label");
}

// Charge the preceding instructions without allocating their records.
// The last end fits exactly. The next one must be counted but not stored.
fn instruction_boundary(limits: wtype::ResourceLimits, expected: i64) {
    var m = wdec::Module {};
    m.budget.instructions = expected - 1;
    let ends: u8[2] = [0x0b, 0x0b];
    var r = wdec::reader_new(ends, wtype::features_all_phase3_core());
    let _, first = wdec::decode_expr(r, m, limits.max_instructions);
    let at_limit = wdec::budget_error(m.budget);
    require(wtype::err_is_ok(first) && wtype::err_is_ok(at_limit)
        && m.budget.instructions == expected && m.insns.len == 1, "at instruction limit");
    let _, second = wdec::decode_expr(r, m, limits.max_instructions);
    let err = wdec::budget_error(m.budget);
    require(wtype::err_is_ok(second) && err.kind == wtype::ErrorKind.ResourceLimit
        && m.budget.instructions == expected + 1 && m.insns.len == 1, "over instruction limit");
}

fn main() {
    instruction_boundary(wtype::limits_default(), 10000000);
    instruction_boundary(wtype::limits_large_aot(), 40000000);
    reader_tests();
    immediates();
    let argv = args();
    var cases: u8[>..] = [];
    if argv.len < 3 || !read_file(argv[1], cases) || cases.len == 0 { exit(2); }
    var pos: i64 = 0;
    var index: i64 = 0;
    var failed = false;
    while pos < cases.len {
        if pos + 2 > cases.len { exit(2); }
        let end = pos + 2 + cases[pos + 1];
        if end > cases.len { exit(2); }
        if !check_instruction(cases[pos + 2..end], cases[pos] == 1) {
            print("opcode mismatch ", index);
            failed = true;
        }
        pos = end;
        index += 1;
    }
    for i in 2..argv.len {
        if !check_module(argv[i]) {
            print("failed to decode ", argv[i]);
            failed = true;
        }
    }
    if failed { exit(1); }
}

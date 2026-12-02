use std::path::PathBuf;
use wtime_runtime::Value;

use super::emulator::A64Vm;
use super::helpers::{assert_aarch64_oracle, verify_disasm_aarch64};
use crate::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_for_test};
use crate::x64::module::X64Target;

#[test]
fn aarch64_oracle_arith_fp_memory64_slp_traps_and_standalone_exec() {
    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(payload);
        out
    }
    fn body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        leb_u32(&mut p, locals.len() as u32);
        for &(c, t) in locals {
            leb_u32(&mut p, c);
            p.push(t);
        }
        p.extend_from_slice(code);
        p.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    }
    fn wasm_mod(secs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
        for s in secs {
            out.extend_from_slice(s);
        }
        out
    }

    // Module 1: Comprehensive scalar, FP, div/rem traps, br_table, memory.copy/fill/grow, & f64x2 SLP.
    let mut types = vec![2];
    types.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // (i32) -> i32
    types.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7e]); // (i64) -> i64
    let funcs = vec![5, 0, 0, 1, 0, 0];
    let mem = vec![1, 0x01, 1, 3]; // min=1 max=3 pages
    let mut exps = vec![6];
    for (name, kind, idx) in [
        ("wtime:memory", 2u8, 0u32),
        ("bits", 0, 0),
        ("div_s", 0, 1),
        ("fp_slp", 0, 2),
        ("brtab", 0, 3),
        ("memops", 0, 4),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }

    // f0(x): clz(x) + ctz(x) + popcnt(x) + rotl(x, 7) ^ rotr(x, 11)
    let b0 = vec![
        0x20, 0, 0x67, // clz
        0x20, 0, 0x68, 0x6a, // + ctz
        0x20, 0, 0x69, 0x6a, // + popcnt
        0x20, 0, 0x41, 7, 0x77, 0x6a, // + rotl(x, 7)
        0x20, 0, 0x41, 11, 0x78, 0x73, // ^ rotr(x, 11)
    ];
    // f1(d): i32.div_s(-2147483648, d) -> traps on d=0 and d=-1!
    let b1 = vec![0x41, 0x80, 0x80, 0x80, 0x80, 0x78, 0x20, 0, 0x6d];
    // f2(n: i64) -> i64: writes 8 f64 pairs and runs a counted f64x2 SLP loop exercising
    // fadd, fsub, fmul, fmin, fmax, and accumulator lanes on NEON!
    let mut b2 = Vec::new();
    for k in 0..8u32 {
        let base = k * 32;
        for (slot, val) in [
            (0u32, (k as f64) * 1.5 - 4.0),
            (8, (k as f64) * -0.75 + 2.5),
            (16, 0.5 + (k as f64) * 0.25),
            (24, -1.25 + (k as f64) * 0.125),
        ] {
            b2.push(0x41);
            leb_u32(&mut b2, base + slot);
            b2.push(0x44);
            b2.extend_from_slice(&val.to_le_bytes());
            b2.extend_from_slice(&[0x39, 3, 0]);
        }
    }
    // locals: 1:i32(i), 2:f64(acc0), 3:f64(acc1)
    // loop i = 0..8:
    //   off = i << 5
    //   nx = f64.min(f64.max((x + vx * 0.5) - 0.25, -2.0), 3.0)
    //   ny = f64.min(f64.max((y + vy * 0.5) - 0.25, -2.0), 3.0)
    //   store nx -> off+0, ny -> off+8; acc0 += nx; acc1 += ny
    fn push_f64(out: &mut Vec<u8>, v: f64) {
        out.push(0x44);
        out.extend_from_slice(&v.to_le_bytes());
    }
    b2.extend_from_slice(&[0x03, 0x40]); // loop
    // store nx at off+0
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74]); // off
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 0]); // x
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 16]); // vx
    push_f64(&mut b2, 0.5);
    b2.extend_from_slice(&[0xa2, 0xa0]); // x + vx*0.5
    push_f64(&mut b2, 0.25);
    b2.push(0xa1); // - 0.25
    push_f64(&mut b2, -2.0);
    b2.push(0xa5); // f64.max(..., -2.0)
    push_f64(&mut b2, 3.0);
    b2.push(0xa4); // f64.min(..., 3.0)
    b2.extend_from_slice(&[0x39, 3, 0]);
    // store ny at off+8
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74]); // off
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 8]); // y
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 24]); // vy
    push_f64(&mut b2, 0.5);
    b2.extend_from_slice(&[0xa2, 0xa0]);
    push_f64(&mut b2, 0.25);
    b2.push(0xa1);
    push_f64(&mut b2, -2.0);
    b2.push(0xa5);
    push_f64(&mut b2, 3.0);
    b2.push(0xa4);
    b2.extend_from_slice(&[0x39, 3, 8]);
    // acc0 += mem[off+0]; acc1 += mem[off+8]
    b2.extend_from_slice(&[0x20, 2, 0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 0, 0xa0, 0x21, 2]);
    b2.extend_from_slice(&[0x20, 3, 0x20, 1, 0x41, 5, 0x74, 0x2b, 3, 8, 0xa0, 0x21, 3]);
    // i += 1; br_if 0 (i < 8)
    b2.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 8, 0x49, 0x0d, 0, 0x0b,
    ]);
    // return reinterpret((acc0 + acc1 + f64(n)).nearest())
    b2.extend_from_slice(&[0x20, 2, 0x20, 3, 0xa0, 0x20, 0, 0xb9, 0xa0, 0x9c, 0xbd]);
    // f3(i): br_table over 4 arms
    let b3 = vec![
        0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 3, 0, 1, 2,
        2, // br_table [0,1,2] default=2
        0x0b, 0x41, 10, 0x0c, 2, 0x0b, 0x41, 20, 0x0c, 1, 0x0b, 0x41, 30, 0x0b,
    ];
    // f4(delta): memory.fill + memory.copy + memory.grow(delta) + load
    let b4 = vec![
        0x41, 64, 0x41, 0x3c, 0x41, 32, 0xfc, 11, 0, // memory.fill(64, 0x3c, 32)
        0x41, 80, 0x41, 64, 0x41, 32, 0xfc, 10, 0, 0, // memory.copy(80, 64, 32)
        0x20, 0, 0x40, 0, // memory.grow(delta)
        0x41, 96, 0x2d, 0, 0, 0x6a, // + load8_u(96)
    ];

    let mut code = vec![5];
    code.extend_from_slice(&body(&[], &b0));
    code.extend_from_slice(&body(&[], &b1));
    code.extend_from_slice(&body(&[(1, 0x7f), (2, 0x7c)], &b2));
    code.extend_from_slice(&body(&[], &b3));
    code.extend_from_slice(&body(&[], &b4));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mem),
        sec(7, &exps),
        sec(10, &code),
    ]);
    assert_aarch64_oracle(
        "a64_core",
        &wasm,
        &[
            ("bits", Value::I32(0)),
            ("bits", Value::I32(0x1234_5678)),
            ("bits", Value::I32(-1)),
            ("div_s", Value::I32(2)),
            ("div_s", Value::I32(0)),  // TRAP_DIV_ZERO
            ("div_s", Value::I32(-1)), // TRAP_INT_OVERFLOW
            ("fp_slp", Value::I64(7)),
            ("fp_slp", Value::I64(-42)),
            ("brtab", Value::I32(0)),
            ("brtab", Value::I32(1)),
            ("brtab", Value::I32(2)),
            ("brtab", Value::I32(99)),
            ("memops", Value::I32(1)),
            ("memops", Value::I32(5)), // exceeds max -> grow returns -1
        ],
        128,
    );

    // Module 2: Standalone static Linux AArch64 `ET_EXEC` with `memory64` + `_start`!
    let t2 = vec![1, 0x60, 0, 0];
    let f2 = vec![1, 0];
    let m2 = vec![1, 0x05, 1, 2]; // memory64 min=1 max=2
    let mut e2 = vec![1];
    e2.push(6);
    e2.extend_from_slice(b"_start");
    e2.push(0);
    e2.push(0);
    let mut c2 = vec![1];
    // memory64 store + load in `_start`
    c2.extend_from_slice(&body(
        &[],
        &[0x42, 16, 0x42, 42, 0x37, 3, 0, 0x42, 16, 0x29, 3, 0, 0x1a],
    ));
    let wasm64 = wasm_mod(&[
        sec(1, &t2),
        sec(3, &f2),
        sec(5, &m2),
        sec(7, &e2),
        sec(10, &c2),
    ]);
    let exec_img = compile_wasm_to_aarch64_for_test(
        &wasm64,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 0,
            deadline: None,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone ET_EXEC compile failed");
    // Verify ELF header (`ET_EXEC = 2`, `EM_AARCH64 = 183`) and valid disassembly via llvm-objdump!
    assert_eq!(
        u16::from_le_bytes(exec_img.elf[16..18].try_into().unwrap()),
        2
    );
    assert_eq!(
        u16::from_le_bytes(exec_img.elf[18..20].try_into().unwrap()),
        183
    );
    verify_disasm_aarch64("a64_standalone_mem64", &exec_img.elf);
    // Execute `_start` from ELF `e_entry` inside our pure-Rust AArch64 VM and assert clean exit(0)!
    let entry_va = u64::from_le_bytes(exec_img.elf[24..32].try_into().unwrap());
    let mut vm = A64Vm::new(&exec_img);
    vm.run_until_ret(entry_va, 1_000_000).unwrap();
    assert_eq!(
        vm.exited,
        Some(0),
        "standalone AArch64 ET_EXEC must exit(0)"
    );
}

#[test]
fn aarch64_standalone_guard_page_bce_and_goose_ryu_wasi_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    fn enc_import(out: &mut Vec<u8>, m: &str, f: &str, type_idx: u32) {
        leb_u32(out, m.len() as u32);
        out.extend_from_slice(m.as_bytes());
        leb_u32(out, f.len() as u32);
        out.extend_from_slice(f.as_bytes());
        out.push(0x00); // func import
        leb_u32(out, type_idx);
    }

    // 1. Standalone Goose + WASI + env binary testing Ryū f64/f32 formatting, integers, bools,
    //    stdin `bench_input`/`bench_input_f64`, `format_f64`, and WASI `fd_write`!
    // Types:
    //  0: () -> ()
    //  1: (f64) -> ()
    //  2: (f32) -> ()
    //  3: (i32, f64) -> i32
    //  4: (i64) -> ()
    //  5: (i32) -> ()
    //  6: () -> i64
    //  7: () -> f64
    //  8: (i32, i32) -> ()
    //  9: (i32, i32, i32, i32) -> i32
    let types = type_sec(&[
        (&[], &[]),
        (&[0x7c], &[]),
        (&[0x7d], &[]),
        (&[0x7f, 0x7c], &[0x7f]),
        (&[0x7e], &[]),
        (&[0x7f], &[]),
        (&[], &[0x7e]),
        (&[], &[0x7c]),
        (&[0x7f, 0x7f], &[]),
        (&[0x7f, 0x7f, 0x7f, 0x7f], &[0x7f]),
    ]);
    let mut imp = Vec::new();
    leb_u32(&mut imp, 10);
    enc_import(&mut imp, "goose", "print_f64", 1); // 0
    enc_import(&mut imp, "goose", "print_f32", 2); // 1
    enc_import(&mut imp, "goose", "format_f64", 3); // 2
    enc_import(&mut imp, "goose", "print_i64", 4); // 3
    enc_import(&mut imp, "goose", "print_bool", 5); // 4
    enc_import(&mut imp, "goose", "newline", 0); // 5
    enc_import(&mut imp, "goose", "write", 8); // 6
    enc_import(&mut imp, "env", "bench_input", 6); // 7
    enc_import(&mut imp, "env", "bench_input_f64", 7); // 8
    enc_import(&mut imp, "wasi_snapshot_preview1", "fd_write", 9); // 9

    let mut body = Vec::new();
    let f64_cases: &[(f64, &str)] = &[
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (1.0, "1.0"),
        (-42.5, "-42.5"),
        (0.1, "0.1"),
        (1e-5, "1e-05"),
        (1e20, "1e+20"),
        (std::f64::consts::PI, "3.141592653589793"),
        (f64::NAN, "nan"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
        (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
        (f64::from_bits(1), "5e-324"),
    ];
    let mut expected_stdout = String::new();
    for &(v, exp) in f64_cases {
        body.push(0x44);
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&[0x10, 0, 0x10, 5]); // print_f64; newline
        expected_stdout.push_str(exp);
        expected_stdout.push('\n');
    }
    for &(v, exp) in &[(0.1f32, "0.1"), (-0.0f32, "-0.0"), (f32::INFINITY, "inf")] {
        body.push(0x43);
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&[0x10, 1, 0x10, 5]); // print_f32; newline
        expected_stdout.push_str(exp);
        expected_stdout.push('\n');
    }
    // format_f64(1024, 123.456) -> len; goose::write(1024, len); newline
    body.push(0x41);
    leb_i32(&mut body, 1024);
    body.push(0x44);
    body.extend_from_slice(&123.456f64.to_le_bytes());
    body.extend_from_slice(&[0x10, 2, 0x21, 0, 0x41]);
    leb_i32(&mut body, 1024);
    body.extend_from_slice(&[0x20, 0, 0x10, 6, 0x10, 5]);
    expected_stdout.push_str("123.456\n");

    // Read stdin "42 -3.125\n" via bench_input + bench_input_f64 and print them!
    body.extend_from_slice(&[0x10, 7, 0x10, 3, 0x10, 5]); // print_i64(bench_input()); newline
    body.extend_from_slice(&[0x10, 8, 0x10, 0, 0x10, 5]); // print_f64(bench_input_f64()); newline
    body.extend_from_slice(&[0x41, 1, 0x10, 4, 0x10, 5]); // print_bool(1); newline
    expected_stdout.push_str("42\n-3.125\ntrue\n");

    // WASI fd_write(1, iov@0 -> {ptr: 2048 ("WASI\n"), len: 5}, 1, nout@16)
    let mut data_sec = vec![1, 0, 0x41];
    leb_i32(&mut data_sec, 2048);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, 5);
    data_sec.extend_from_slice(b"WASI\n");
    body.extend_from_slice(&[0x41, 0, 0x41]);
    leb_i32(&mut body, 2048);
    body.extend_from_slice(&[
        0x36, 2, 0, // mem[0] = 2048
        0x41, 4, 0x41, 5, 0x36, 2, 0, // mem[4] = 5
        0x41, 1, 0x41, 0, 0x41, 1, 0x41, 16, 0x10, 9, 0x1a, // fd_write(1, 0, 1, 16); drop
    ]);
    expected_stdout.push_str("WASI\n");

    let wasm_goose = wasm_module(&[
        types,
        section(2, &imp),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("memory", 2, 0), ("_start", 0, 10)]),
        code_sec(&[enc_body(&[(1, 0x7f)], &body)]),
        section(11, &data_sec),
    ]);
    let img_goose = compile_wasm_to_aarch64_for_test(
        &wasm_goose,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone Goose+WASI compile failed");
    verify_disasm_aarch64("a64_standalone_goose_ryu", &img_goose.elf);
    let mut vm = A64Vm::new(&img_goose);
    vm.stdin = b"42 -3.125\n".to_vec();
    vm.run_until_ret(img_goose.entry_vaddr.unwrap(), 2_000_000)
        .unwrap();
    assert_eq!(
        vm.exited,
        Some(0),
        "stderr={:?}",
        String::from_utf8_lossy(&vm.stderr)
    );
    assert_eq!(
        String::from_utf8(vm.stdout).unwrap(),
        expected_stdout,
        "AArch64 Ryū / Goose / WASI stdout mismatch"
    );

    // 2. Standalone memory32 guard-page BCE + hardware SIGSEGV OOB trap test!
    //    `load_at(idx)` executes an unchecked load (elided by guard-page BCE!) at `idx = 65536`,
    //    landing in the `PROT_NONE` guard region -> SIGSEGV handler writes canonical message and exits(1)!
    let wasm_oob = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("memory", 2, 0), ("_start", 0, 0)]),
        code_sec(&[enc_body(
            &[],
            &[
                0x41, 0x80, 0x80, 0x04, // i32.const 65536 (first byte of PROT_NONE guard!)
                0x28, 2,
                0,    // i32.load (software bounds check elided -> hardware guard fault!)
                0x1a, // drop
            ],
        )]),
    ]);
    let img_oob = compile_wasm_to_aarch64_for_test(
        &wasm_oob,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .expect("aarch64 standalone guard-page OOB compile failed");
    verify_disasm_aarch64("a64_standalone_guard_oob", &img_oob.elf);
    let mut vm_oob = A64Vm::new(&img_oob);
    vm_oob
        .run_until_ret(img_oob.entry_vaddr.unwrap(), 1_000_000)
        .unwrap();
    assert_eq!(vm_oob.exited, Some(1), "guard-page OOB must exit(1)");
    assert_eq!(
        String::from_utf8_lossy(&vm_oob.stderr),
        "out of bounds memory access\n"
    );
}

#[test]
fn aarch64_oracle_stage6_narrow_eq_loops() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };
    // f0(packed): 2-key filtered loop `for v in init..limit { if v == k1 || v == k2 { acc = acc*131 + v + 3; mem[320+cnt] = v; cnt += 1 } }`
    let mut b0 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x22, 1, 0x21, 5, // init = v
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x20, 0, 0x41, 12, 0x76, 0x41, 15, 0x71, 0x21, 4, // k2
        0x41, 5, 0x21, 6, // acc = 5
        0x41, 0, 0x21, 7, // cnt = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 5, 0x20, 2, 0x4f, 0x0d, 1, // if v >=u limit break
        0x20, 5, 0x20, 3, 0x46, 0x20, 5, 0x20, 4, 0x46, 0x72, // v == k1 || v == k2
        0x04, 0x40, 0x20, 6, 0x41,
    ];
    leb_i32(&mut b0, 131);
    b0.extend_from_slice(&[0x6c, 0x20, 5, 0x6a, 0x41, 3, 0x6a, 0x21, 6]);
    b0.extend_from_slice(&[0x20, 7, 0x41]);
    leb_i32(&mut b0, 320);
    b0.extend_from_slice(&[0x6a, 0x20, 5, 0x3a, 0, 0]);
    b0.extend_from_slice(&[
        0x20, 7, 0x41, 1, 0x6a, 0x21, 7, 0x0b, 0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b,
        0x0b, 0x20, 6, 0x20, 7, 0x41, 24, 0x74, 0x73,
    ]);
    // f1(packed): unguarded do-while loop (must NOT be mis-narrowed when init >= limit)
    let b1 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // v = init
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x41, 0, 0x21, 4, // acc = 0
        0x03, 0x40, 0x20, 1, 0x20, 3, 0x46, 0x04, 0x40, 0x20, 4, 0x20, 1, 0x6a, 0x41, 0xe4, 0x00,
        0x6a, 0x21, 4, 0x0b, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 2, 0x49, 0x0d, 0, 0x0b, 0x20,
        4,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("narrow_2k", 0, 0),
            ("dowhile_1k", 0, 1),
        ]),
        code_sec(&[enc_body(&[(7, 0x7f)], &b0), enc_body(&[(4, 0x7f)], &b1)]),
    ]);

    let mut calls = Vec::new();
    for (init, limit, k1, k2) in [
        (0, 0, 0, 0),
        (0, 1, 0, 0),
        (0, 10, 2, 7),
        (0, 10, 7, 2),
        (0, 10, 5, 5),
        (3, 10, 1, 8),
        (3, 10, 8, 12),
        (3, 10, 1, 12),
        (8, 3, 8, 9),
    ] {
        calls.push((
            "narrow_2k",
            Value::I32(init | (limit << 4) | (k1 << 8) | (k2 << 12)),
        ));
    }
    for (init, limit, k1) in [(5, 0, 5), (5, 5, 5), (2, 7, 4)] {
        calls.push(("dowhile_1k", Value::I32(init | (limit << 4) | (k1 << 8))));
    }
    assert_aarch64_oracle("a64_stage6_narrow_eq_loops", &wasm, &calls, 384);

    // Verify `fixtures/graph_bfs.wasm` parity on AArch64 too!
    let bfs_wasm =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm"))
            .expect("read fixtures/graph_bfs.wasm");
    assert_aarch64_oracle(
        "a64_stage6_graph_bfs",
        &bfs_wasm,
        &[
            ("run", Value::I32(0)),
            ("run", Value::I32(1)),
            ("run", Value::I32(16)),
            ("run", Value::I32(64)),
            ("run", Value::I32(1024)),
        ],
        4224,
    );
}

#[test]
fn aarch64_oracle_wasm3_wide_arith_multi_mem_and_exceptions() {
    use crate::x64::tests_oracle::{
        build_exception_handling_test_wasm, build_multi_memory_test_wasm,
        build_wide_arithmetic_test_wasm,
    };

    // 1. Wasm 3.0 `wide-arithmetic` (0xfc13..=0xfc16: add128, sub128, mul_wide_s/SMULH, mul_wide_u/UMULH)
    let wa_wasm = build_wide_arithmetic_test_wasm();
    let wa_inputs = [
        0i64,
        1,
        -1,
        7,
        -7,
        i64::MIN,
        i64::MAX,
        0x0123_4567_89ab_cdef,
    ];
    let mut wa_calls = Vec::new();
    for &x in &wa_inputs {
        for exp in ["add128", "sub128", "mul_wide_s", "mul_wide_u"] {
            wa_calls.push((exp, Value::I64(x)));
        }
    }
    assert_aarch64_oracle("a64_wasm3_wide_arithmetic", &wa_wasm, &wa_calls, 0);

    // 2. Wasm 3.0 `multi-memory` (mem32 + mem32 + mem64, active data, SIMD lanes, grow, copy, fill, traps)
    let mm_wasm = build_multi_memory_test_wasm();
    assert_aarch64_oracle(
        "a64_wasm3_multi_memory",
        &mm_wasm,
        &[
            ("check_init", Value::I32(12345)),
            ("rw_and_simd", Value::I32(0x1357_9bdf)),
            ("grow_and_bulk", Value::I32(0x42)),
            ("oob_mem1", Value::I32(131068)),
            ("oob_mem1", Value::I32(131072)),
            ("oob_copy12", Value::I32(4)),
            ("oob_copy12", Value::I32(200_000)),
        ],
        288,
    );

    // 3. Wasm 3.0 `exception_handling` (try_table, throw, throw_ref, exnref, tail-call + EH, trap non-catch)
    let eh_wasm = build_exception_handling_test_wasm();
    let eh_calls: Vec<(&str, Value)> = (0..=13).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_wasm3_exception_handling", &eh_wasm, &eh_calls, 0);

    // 4. Stage 9 loop codegen optimizations (Euclidean pow2 rem, bool-mask elision, small-loop unrolling)
    let s9_wasm = crate::x64::tests_oracle::build_stage9_loop_opt_test_wasm();
    let mut s9_calls = Vec::new();
    for x in [0, 1, -1, 7, 63, 64, -64, -65, i32::MIN, i32::MAX] {
        s9_calls.push(("euclid32", Value::I32(x)));
    }
    for x in [0i64, 1, -1, 31, 32, -32, -64, i64::MIN, i64::MAX] {
        s9_calls.push(("euclid64", Value::I64(x)));
    }
    for seed in [0, 1, 31, 63, 12345] {
        s9_calls.push(("stencil3x3", Value::I32(seed)));
    }
    for x in [-1, 0, 1, 2, 3, 4, 99] {
        s9_calls.push(("unroll_edge", Value::I32(x)));
    }
    assert_aarch64_oracle("a64_stage9_loop_opt", &s9_wasm, &s9_calls, 0);

    // 5. Passive bulk memory (`memory.init`/`data.drop`) and bulk table ops (`table.init`/`elem.drop`/`table.copy`/`table.grow`/`table.size`/`table.fill`/dynamic `call_indirect`)
    let bulk_wasm = crate::x64::tests_oracle::build_bulk_memory_and_table_ops_test_wasm();
    let bulk_calls: Vec<(&str, Value)> = (0..=10).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_bulk_mem_table_ops", &bulk_wasm, &bulk_calls, 32);

    // 6. Wasm 3.0 `table64` + `function-references` (explicit table init, typed refs, call_ref, return_call_ref, br_on_null, br_on_non_null, ref.as_non_null, 64-bit table OOB)
    let t64_wasm = crate::x64::tests_oracle::build_table64_and_funcref_test_wasm();
    let t64_calls: Vec<(&str, Value)> = (0..=16).map(|k| ("dispatch", Value::I32(k))).collect();
    assert_aarch64_oracle("a64_wasm3_table64_funcref", &t64_wasm, &t64_calls, 0);
}

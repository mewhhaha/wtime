use super::*;

#[test]
fn stage7_f64_axpy_vectorizes_matmul_and_edge_module() {
    for (name, wasm) in [
        (
            "matmul_f64",
            std::fs::read(
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/matmul_f64.wasm"),
            )
            .expect("read fixtures/matmul_f64.wasm"),
        ),
        ("axpy_edge", build_axpy_edge_test_wasm()),
    ] {
        let val = wtime_validate::validate(
            &wasm,
            &crate::x64::x64_validate_features(),
            &crate::x64::x64_validate_limits(),
        )
        .unwrap();
        let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs = Vec::new();
        for bi in 0..val.decoded().code.len() {
            let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap();
            crate::x64::opt::prune_early_block_params(&mut ir, None).unwrap();
            irs.push(ir);
        }
        let effects = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
        let mut any_axpy = false;
        for ir0 in &irs {
            let mut ir = ir0.clone();
            crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
            crate::x64::verify::verify_ir(&ir, &module).unwrap();
            if ir.blocks.iter().any(|b| {
                b.insts
                    .iter()
                    .any(|ins| matches!(ins.op, crate::x64::ir::Op::F64AxpyLoop { .. }))
            }) {
                any_axpy = true;
            }
        }
        assert!(any_axpy, "{name} must emit Op::F64AxpyLoop");
    }
}

#[test]
fn x64_avx512_evex_and_general_counted_loop_autovec() {
    // 1. Verify key EVEX encodings via byte patterns & optional llvm-objdump disassembly.
    {
        use crate::x64::asm::{Asm, Gp, Mem, Xmm};
        let mut a = Asm::new();
        a.vpternlogd_xxx(Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2, 0xe4);
        a.vbroadcastsd_zx(Xmm::Xmm0, Xmm::Xmm15);
        a.vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 64));
        a.vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
        a.vmovupd_mz(Mem::base_disp(Gp::Rax, 64), Xmm::Xmm1);
        a.vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base_disp(Gp::Rax, 64));
        a.vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
        a.vextracti64x4_yz(Xmm::Xmm1, Xmm::Xmm0, 1);
        a.vzeroupper();
        assert!(!a.code.is_empty());
        // Compressed disp8*64: [rdx + 64] must encode disp8 = 1 (NOT 64)!
        // Check vpternlogd xmm0, xmm1, xmm2, 0xe4 starts with EVEX 0x62 ... 0x25 ... 0xe4.
        assert_eq!(a.code[0], 0x62);
        assert_eq!(a.code[4], 0x25);
        assert_eq!(a.code[6], 0xe4);

        // If GNU `objdump` is present on an x86-64 host, verify exact EVEX disassembly & disp8*64 (`+ 0x40`)!
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Ok(status) = std::process::Command::new("objdump")
            .arg("--version")
            .output()
            && status.status.success()
        {
            let root = crate::build::create_fresh_test_root("wtime-aot-evex-disasm");
            let bin = root.0.join("evex.bin");
            std::fs::write(&bin, &a.code).unwrap();
            let out = std::process::Command::new("objdump")
                .args(["-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel"])
                .arg(&bin)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "objdump failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8(out.stdout).unwrap();
            for needle in [
                "vpternlogd",
                "vbroadcastsd",
                "vmulpd",
                "vaddpd",
                "vmovupd",
                "vpaddd",
                "vpmulld",
                "vextracti64x4",
                "0x40",
            ] {
                assert!(
                    text.contains(needle),
                    "expected `{needle}` in EVEX disassembly:\n{text}"
                );
            }
            assert!(
                !text.contains("(bad)") && !text.contains(".byte"),
                "EVEX disassembly had undecoded bytes:\n{text}"
            );
        }
    }

    // 2. Build a Wasm module exercising BOTH `VecElemLoop` (i32 array-array add, f32 scalar mul)
    //    AND `VecReduceLoop` (i32 dot product + i32 sum) with exact parity across x64-v2/v3/v4 and AArch64!
    // Memory layout (1 page = 64 KiB):
    //   a[0..n] at 0x0000 (i32)
    //   b[0..n] at 0x1000 (i32)
    //   c[0..n] at 0x2000 (i32)
    // f0(n: i32) -> i32:
    //   init a[i] = i*3 + 1, b[i] = i*5 + 2
    //   loop1 (VecElemLoop I32Add): c[i] = a[i] + b[i]
    //   loop2 (VecElemLoop I32Xor scalar): c[i] = c[i] ^ 0x55
    //   loop3 (VecReduceLoop I32Dot): dot = sum(c[i] * b[i])
    //   loop4 (VecReduceLoop I32Sum): s = sum(c[i])
    //   return dot ^ s
    let mut body = Vec::new();
    // Init loop: for i in 0..n { a[i] = i*3+1; b[i] = i*5+2; }
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if 1 (i >=u n)
        // a[i] at 0 + (i << 2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x36, 2, 0,
        // b[i] at 0x1000 (4096 = 0x80 0x20 uleb) + (i << 2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0x36, 2, 0x80, 0x20, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 1: c[i] = a[i] + b[i]  (offset c = 0x2000 = 8192 = 0x80 0x40 uleb)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20,
        0x6a, 0x36, 2, 0x80, 0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 2: c[i] = c[i] ^ 0x25 (scalar RHS)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x41, 0x25, 0x73, 0x36, 2, 0x80,
        0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 3: dot = sum(c[i] * b[i]) (local 2)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x20, 1, 0x41, 2, 0x74, 0x28, 2,
        0x80, 0x20, 0x6c, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 4: s = sum(c[i]) (local 3)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x6a, 0x21, 3, 0x20, 1, 0x41, 1,
        0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // return dot ^ s
    body.extend_from_slice(&[0x20, 2, 0x20, 3, 0x73]);

    let vec_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7f)], &body)]),
    ]);

    let val = wtime_validate::validate(&vec_wasm, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let eff = crate::x64::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
    verify_ir(&ir, &module).unwrap();
    let elem_cnt = ir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::VecElemLoop { .. }))
        .count();
    let red_cnt = ir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::VecReduceLoop { .. }))
        .count();
    assert!(
        elem_cnt >= 2,
        "expected >= 2 VecElemLoop ops (got {elem_cnt})"
    );
    assert!(
        red_cnt >= 2,
        "expected >= 2 VecReduceLoop ops (got {red_cnt})"
    );

    // Compile for AArch64 too (verifying NEON lowering!).
    let _a64_elf = crate::aarch64::compile_wasm_to_aarch64(
        &vec_wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();

    // Expected helper (used on Linux x86_64 native oracle execution).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let expected_for = |n: u32| -> u32 {
        let mut dot = 0u32;
        let mut sum = 0u32;
        for i in 0..n {
            let a = i.wrapping_mul(3).wrapping_add(1);
            let b = i.wrapping_mul(5).wrapping_add(2);
            let c = a.wrapping_add(b) ^ 0x25;
            dot = dot.wrapping_add(c.wrapping_mul(b));
            sum = sum.wrapping_add(c);
        }
        dot ^ sum
    };

    // Execute natively across x64-v2 (SSE2), x64-v3 (AVX2), and x64-v4 (AVX-512 if supported)!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-vec-m4");
        let mut configs = vec![
            ("v2", TargetIsa::default()),
            (
                "v3",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: false,
                },
            ),
        ];
        if std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512dq")
            && std::is_x86_feature_detected!("avx512bw")
            && std::is_x86_feature_detected!("avx512vl")
        {
            configs.push((
                "v4",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: true,
                },
            ));
        }
        for (tag, isa) in configs {
            let so = compile_wasm_to_x64_so(
                &vec_wasm,
                &X64CompileOptions {
                    isa,
                    verify: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let path = root.0.join(format!("vec_{tag}.so"));
            std::fs::write(&path, so).unwrap();
            let mut child = Command::new(driver)
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // Test counts covering scalar fallback (0, 3), SSE2/AVX2/AVX-512 boundaries (4, 15, 16, 33, 73 = 0x49)!
            let counts = [0u32, 3, 4, 15, 16, 33, 73];
            let mut input = String::new();
            let mut expected = String::from("NEW_OK\n");
            for &n in &counts {
                input.push_str(&format!("call run {n:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_for(n)));
            }
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "vec_{tag} failed");
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                expected,
                "vec_{tag} parity mismatch"
            );
        }
    }
}

/// Pillar 1 tests:
/// - `V128Shift` constant-immediate lowering across all 8 lane-shift opcodes & modulo masks (`0, 1, 15, 16, 31, 32, 63, 64, -1`)
/// - `V128_UN_I32X4_EXTEND_LOW_I8X16_U` (`vpmovzxbd`/`pmovzxbd`) fusion for both extend-chain AND 4-lane extract+splat/replace
///   plus `GvnKey::V128Un` deduplication
/// - Variable-stride 4× loop unrolling (`UnrollStep::VarInc`) with wrap-around boundary edge cases (`u32::MAX` near-wrap, step=0, remainders)
#[test]
fn x64_final_stretch_p1_simd_shift_pmovzxbd_and_var_stride_unroll() {
    use crate::x64::ir::{Op, V128_UN_I32X4_EXTEND_LOW_I8X16_U};
    use crate::x64::lower::TargetIsa;

    let enc_simd_op = |buf: &mut Vec<u8>, op: u32| {
        buf.push(0xfd);
        leb_u32(buf, op);
    };

    // f0(arg: i32) -> i32: tests both `vpmovzxbd` patterns on the SAME vector (GVN must deduplicate
    // to ONE `V128Un(0xfe01)`) AND all 8 constant-immediate SIMD shifts including edge counts!
    let mut b0 = Vec::new();
    // Load 4 bytes from mem[0] (write `arg` and `arg ^ 0x5a3c91e7` into mem[0..8] first).
    b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0x36, 2, 0]); // mem[0] = arg
    b0.push(0x41);
    b0.push(4);
    b0.push(0x20);
    b0.push(0);
    b0.push(0x41);
    leb_i32(&mut b0, 0x5a3c_91e7u32 as i32);
    b0.extend_from_slice(&[0x73, 0x36, 2, 0]); // mem[4] = arg ^ 0x5a3c91e7
    // local 1 (v128) = v128.load(0)
    b0.push(0x41);
    b0.push(0);
    enc_simd_op(&mut b0, 0); // v128.load
    b0.extend_from_slice(&[2, 0, 0x21, 1]);
    // Pattern A: i32x4.splat(i8x16.extract_lane_u 0) + replace_lane 1,2,3 -> local 2 (v128)
    b0.extend_from_slice(&[0x20, 1]);
    enc_simd_op(&mut b0, 22); // i8x16.extract_lane_u 0
    b0.push(0);
    enc_simd_op(&mut b0, 17); // i32x4.splat
    for lane in 1u8..4 {
        b0.extend_from_slice(&[0x20, 1]);
        enc_simd_op(&mut b0, 22); // i8x16.extract_lane_u
        b0.push(lane);
        enc_simd_op(&mut b0, 28); // i32x4.replace_lane
        b0.push(lane);
    }
    b0.extend_from_slice(&[0x21, 2]);
    // Pattern B: i32x4.extend_low_i16x8_u(i16x8.extend_low_i8x16_u(local 1)) -> local 3 (v128)
    // Must fuse to V128Un(0xfe01) AND GVN-deduplicate with local 2!
    b0.extend_from_slice(&[0x20, 1]);
    enc_simd_op(&mut b0, 137); // i16x8.extend_low_i8x16_u (0xfd89)
    enc_simd_op(&mut b0, 169); // i32x4.extend_low_i16x8_u (0xfda9)
    b0.extend_from_slice(&[0x21, 3]);
    // Apply constant-immediate shifts: shl 31 -> shr_s 31 -> shr_u 5 -> i16x8.shl 0 (elided!)
    // -> i16x8.shr_s 19 (masks to 3) -> i16x8.shr_u 32 (masks to 0!) -> i64x2.shl 65 (masks to 1)
    // -> i64x2.shr_u -1 (masks to 63).
    b0.extend_from_slice(&[0x20, 2]);
    for &(sop, cnt) in &[
        (171u32, 31i32), // i32x4.shl
        (172, 31),       // i32x4.shr_s
        (173, 5),        // i32x4.shr_u
        (139, 0),        // i16x8.shl 0
        (140, 19),       // i16x8.shr_s 19 -> 3
        (141, 32),       // i16x8.shr_u 32 -> 0
        (203, 65),       // i64x2.shl 65 -> 1
        (205, -1),       // i64x2.shr_u -1 -> 63
    ] {
        b0.push(0x41);
        leb_i32(&mut b0, cnt);
        enc_simd_op(&mut b0, sop);
    }
    b0.extend_from_slice(&[0x20, 3]);
    enc_simd_op(&mut b0, 174); // i32x4.add
    b0.extend_from_slice(&[0x21, 2]);
    // Sum all 4 i32 lanes of local 2.
    b0.extend_from_slice(&[0x20, 2]);
    enc_simd_op(&mut b0, 27); // i32x4.extract_lane 0
    b0.push(0);
    for lane in 1u8..4 {
        b0.extend_from_slice(&[0x20, 2]);
        enc_simd_op(&mut b0, 27);
        b0.push(lane);
        b0.push(0x6a); // i32.add
    }

    // f1(packed: i32) -> i32: variable-stride arithmetic loop `i = start; while i <u lim { acc += i; i += step }`
    // Packed input selects `(start, lim, step)` test cases including near-u32::MAX boundaries!
    // Use 3 separate helpers? Easier: f1(mode) -> i32 where mode selects `(start, lim, step)`:
    // mode 0: (0, 257, 3)         -> dynamic unroll + rem
    // mode 1: (5, 1000, 7)        -> dynamic unroll + rem
    // mode 2: (10, 10, 0)         -> step = 0, 0 iters (must fail Guard 1 and exit via scalar)
    // mode 3: (0xffff_fff8, 0xffff_ffff, 1) -> L == 2^32 - 1, S == 1 (passes Guard 3!)
    // mode 4: (0xffff_fff4, 0xffff_fffe, 2) -> L == 2^32 - 2, S == 2 (L == 0 - S boundary!)
    // mode 5: (0xffff_fff5, 0xffff_ffff, 2) -> L == 2^32 - 1, S == 2 (fails Guard 3 -> scalar!)
    // mode 6: (0, 3, 1)           -> L < 4 (fails Guard 2 -> scalar)
    // mode 7: (2, 100, 30)        -> S > L/4 (fails Guard 2 -> scalar)
    // Wait: f1 takes (start, lim, step) inside mem[16..28] set by a tiny helper, OR just decode `mode`
    // into `(local 1=i, local 2=lim, local 3=step)` via simple branches! Even cleaner: use a
    // non-inlined (or directly exported) 3-param internal helper? No, `bench`/`oracle_driver` calls
    // `(i32) -> i32`, so decoding `mode` into locals `(i, lim, step)` in `f1` works cleanly and
    // keeps `lim` and `step` dynamic loop-invariants!
    let mut b1 = Vec::new();
    // Write 8 test triples `(start, lim, step)` into mem[64..] and load by `mode & 7`.
    let cases: [(u32, u32, u32); 8] = [
        (0, 257, 3),
        (5, 1000, 7),
        (10, 10, 0),
        (0xffff_fff8, 0xffff_ffff, 1),
        (0xffff_fff4, 0xffff_fffe, 2),
        (0xffff_fff5, 0xffff_ffff, 2),
        (0, 3, 1),
        (2, 100, 30),
    ];
    for (ci, &(st, lm, sp)) in cases.iter().enumerate() {
        let base = 64 + ci * 12;
        for (k, val) in [st, lm, sp].iter().enumerate() {
            b1.push(0x41);
            leb_i32(&mut b1, (base + k * 4) as i32);
            b1.push(0x41);
            leb_i32(&mut b1, *val as i32);
            b1.extend_from_slice(&[0x36, 2, 0]);
        }
    }
    // local 4 = 64 + (arg & 7) * 12 (64 in signed LEB128 is [0xc0, 0x00])
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 7, 0x71, 0x41, 12, 0x6c, 0x41, 0xc0, 0x00, 0x6a, 0x21, 4,
    ]);
    // local 1 = start, local 2 = lim, local 3 = step, local 5 = acc = 0
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 0, 0x21, 1]);
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 4, 0x21, 2]);
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 8, 0x21, 3]);
    b1.extend_from_slice(&[0x41, 0, 0x21, 5]);
    // if start <u lim { do { acc = acc*31 + i; i += step; } while i <u lim }
    b1.extend_from_slice(&[
        0x20, 1, 0x20, 2, 0x49, 0x04, 0x40, // if i <u lim
        0x03, 0x40, // loop
        0x20, 5, 0x41, 31, 0x6c, 0x20, 1, 0x6a, 0x21, 5, // acc = acc * 31 + i
        0x20, 1, 0x20, 3, 0x6a, 0x22, 1, // i = i + step
        0x20, 2, 0x49, 0x0d, 0, // br_if 0 (i <u lim)
        0x0b, 0x0b, // end loop, end if
        0x20, 5, // return acc
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("simd_f", 0, 0), ("var_unroll", 0, 1), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7b)], &b0), enc_body(&[(5, 0x7f)], &b1)]),
    ]);

    // 1. Verify Stage 2 IR: f0 has EXACTLY ONE `V128Un(V128_UN_I32X4_EXTEND_LOW_I8X16_U)` (fused + GVN-deduped!)
    //    and f1 has 4× unrolled variable-stride loop (4× `I32BinImm(Mul, _, 31)` in one block)!
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    let zxbd_cnt: usize = irs[0]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::V128Un {
                    op: V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        zxbd_cnt, 1,
        "f0 must fuse both patterns and GVN-deduplicate to exactly 1 V128_UN_I32X4_EXTEND_LOW_I8X16_U"
    );
    let has_4x_var_unroll = irs[1].blocks.iter().any(|bb| {
        bb.is_loop_header
            && bb
                .insts
                .iter()
                .filter(|i| matches!(i.op, Op::I32BinImm(crate::x64::ir::IntBinOp::Mul, _, 31)))
                .count()
                == 4
    });
    assert!(
        has_4x_var_unroll,
        "f1 dynamic variable-stride loop must be 4× unrolled by unroll_counted_loops_4x"
    );

    // 2. Compile for x86-64-v2 (SSE2/SSE4.1), x86-64-v3 (AVX2), and x86-64-v4 (AVX-512) and check
    //    disasm + native oracle parity!
    let isa_v2 = TargetIsa::default();
    let isa_v3 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
    };
    let isa_v4 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: true,
    };
    let mk_opts = |isa: TargetIsa| crate::x64::X64CompileOptions {
        isa,
        verify: true,
        ..Default::default()
    };
    let so_v2 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2)).unwrap();
    let so_v3 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3)).unwrap();
    let so_v4 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-p1-parity");
        let disasm_so = |name: &str, bytes: &[u8]| -> String {
            let p = root.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            let out = std::process::Command::new("objdump")
                .args(["-d", "-M", "intel"])
                .arg(&p)
                .output()
                .expect("objdump must succeed");
            assert!(out.status.success());
            let txt = String::from_utf8(out.stdout).unwrap();
            assert!(!txt.contains("(bad)"), "{name} has (bad) disasm:\n{txt}");
            txt
        };
        let d_v2 = disasm_so("v2.so", &so_v2);
        let d_v3 = disasm_so("v3.so", &so_v3);
        let _d_v4 = disasm_so("v4.so", &so_v4);
        assert!(d_v2.contains("pmovzxbd"), "v2 must emit pmovzxbd");
        assert!(d_v2.contains("pslld"), "v2 must emit immediate pslld");
        assert!(d_v3.contains("vpmovzxbd"), "v3 must emit vpmovzxbd");
        assert!(d_v3.contains("vpslld"), "v3 must emit immediate vpslld");
        assert!(d_v3.contains("vpsrad"), "v3 must emit immediate vpsrad");

        if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let calls: Vec<(&str, u32)> = vec![
                ("simd_f", 0x0000_0000),
                ("simd_f", 0x80ff_017f),
                ("simd_f", 0xdead_beef),
                ("var_unroll", 0),
                ("var_unroll", 1),
                ("var_unroll", 2),
                ("var_unroll", 3),
                ("var_unroll", 4),
                ("var_unroll", 5),
                ("var_unroll", 6),
                ("var_unroll", 7),
            ];
            let cfg = wtime_runtime::Config {
                features: crate::x64::module::x64_validate_features(),
                limits: crate::x64::module::x64_validate_limits(),
            };
            let engine = wtime_runtime::Engine::new(cfg).unwrap();
            let rt_mod = engine.compile(&wasm).unwrap();
            let mut store = wtime_runtime::Store::new(&engine);
            let inst = wtime_runtime::Linker::new(&engine)
                .instantiate(&mut store, &rt_mod)
                .unwrap();
            let mut expected = Vec::new();
            for &(name, arg) in &calls {
                let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                    unreachable!()
                };
                match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
                    Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                        wtime_runtime::Value::I32(v) => expected.push(v as u32),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{name}({arg:#x}) unexpected {other:?}"),
                }
            }
            let mut script = String::new();
            for &(name, arg) in &calls {
                script.push_str(&format!("call {name} {arg:x}\n"));
            }
            let mut variants: Vec<&str> = vec!["v2.so"];
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                variants.push("v3.so");
            }
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512dq")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
            {
                variants.push("v4.so");
            }
            for vname in variants {
                let p = root.0.join(vname);
                let mut child = Command::new(driver)
                    .arg(&p)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(script.as_bytes())
                    .unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "{vname} failed: {out:?}");
                let stdout = std::str::from_utf8(&out.stdout).unwrap();
                let mut lines = stdout.lines();
                assert_eq!(lines.next(), Some("NEW_OK"));
                for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                    let line = lines.next().unwrap();
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let rc: i32 = parts[1].parse().unwrap();
                    let res = u64::from_str_radix(parts[2], 16).unwrap();
                    let trap: u8 = parts[3].parse().unwrap();
                    assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(exp)),
                        "{vname} #{idx} {cname}({arg:#x}) mismatch"
                    );
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4);
}

/// Pillar 2 tests:
/// - Pure nested `f32` outer-loop SIMD vectorization (`Op::SimdOuterLoop`) across SSE2 (`v2`),
///   AVX2 (`v3`), AVX-512 (`v4`), and Spectre (must NOT emit `SimdOuterLoop`)
/// - Tests 2×-unrolled Mandelbrot-style loop (constant `0..35` non-multiple of 4/8/16!) AND
///   dynamic-bound loop testing trip counts `0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33`, plus
///   **NaN, +Inf, -Inf, ±0.0** inputs across ALL 6 FP break comparisons (`gt`, `ge`, `lt`, `le`, `eq`, `ne`),
///   both `break_on_true = true` and `break_on_true = false`, and caller `Xmm8..Xmm13` preservation!
#[test]
fn x64_final_stretch_p2_outer_simd_loop_disasm_nan_and_parity() {
    use crate::x64::ir::Op;
    use crate::x64::lower::TargetIsa;

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };

    // Helper: builds a pure nested f32 loop `(end_or_mode: i32) -> i32` where `px in start..end`,
    // `x0 = f32.convert_i32_u(px) * 0.1 - 1.5 + cy`, running an inner loop up to `max_it = 20`:
    //   `if cmp_op(x, thresh) { break with it }` (if `break_on_true`), or `if !cmp_op { break }`
    //   `x = x * x + x0; it += 1`
    // When `arg == -1`, sets `cy = f32::NAN`; when `arg == -2`, `cy = f32::INFINITY`;
    // when `arg == -3`, `cy = -0.0`; otherwise `end = arg` (with `start = 0`, `cy = 0.05`)!
    // Wait: for `arg < 0`, we fix `end = 19` (tests partial tails across W=4/8/16 with NaN/Inf/-0.0!).
    let make_cmp_loop_body = |cmp_opcode: u8, break_on_true: bool, thresh: f32| -> Vec<u8> {
        // param 0: mode_or_end (i32)
        // locals: 1=end(i32), 2=px(i32), 3=total(i32), 4=it(i32), 5=cy(f32), 6=x0(f32), 7=x(f32)
        let mut b = Vec::new();
        // if mode == -1 -> cy = NaN, end = 19; else if mode == -2 -> cy = +Inf, end = 19;
        // else if mode == -3 -> cy = -0.0, end = 19; else -> cy = 0.05, end = mode
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40]); // if arg == -1
        enc_f32(&mut b, f32::NAN);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7e, 0x46, 0x04, 0x40]); // if arg == -2
        enc_f32(&mut b, f32::INFINITY);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7d, 0x46, 0x04, 0x40]); // if arg == -3
        enc_f32(&mut b, -0.0f32);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        enc_f32(&mut b, 0.05f32);
        b.extend_from_slice(&[0x21, 5, 0x20, 0, 0x21, 1, 0x0b, 0x0b, 0x0b]);

        // if end >u 0: bottom-tested outer loop `px = 0..end`
        b.extend_from_slice(&[
            0x41, 0, 0x21, 3, 0x20, 1, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b,
        ]);
        b.extend_from_slice(&[0x41, 0, 0x21, 2]);
        // loop $outer
        b.extend_from_slice(&[0x03, 0x40]);
        // x0 = (f32)px * 0.1 - 1.5 + cy
        b.extend_from_slice(&[0x20, 2, 0xb3]); // f32.convert_i32_u
        enc_f32(&mut b, 0.1f32);
        b.push(0x94); // f32.mul
        enc_f32(&mut b, -1.5f32);
        b.push(0x92); // f32.add
        b.extend_from_slice(&[0x20, 5, 0x92, 0x21, 6]); // + cy -> x0
        b.extend_from_slice(&[0x41, 0, 0x21, 4]); // it = 0
        b.extend_from_slice(&[0x20, 6, 0x21, 7]); // x = x0
        // block $inner_done (result i32)
        b.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40]);
        // Check `cmp_opcode(x, thresh)`
        b.extend_from_slice(&[0x20, 7]);
        enc_f32(&mut b, thresh);
        b.push(cmp_opcode);
        if !break_on_true {
            b.push(0x45); // i32.eqz -> invert branch condition (tests break_on_true = false!)
        }
        b.extend_from_slice(&[0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b]); // if break -> br $inner_done(it)
        // x = x * x + x0; it += 1; if it != 20 -> br $inner; else br $inner_done(20)
        b.extend_from_slice(&[
            0x20, 7, 0x20, 7, 0x94, 0x20, 6, 0x92, 0x21, 7, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41,
            20, 0x47, 0x0d, 0, 0x0b, 0x41, 20,
            0x0b, // end loop, fallthrough 20, end block -> leaves res_it on stack
        ]);
        // total += res_it; px += 1; if px != end -> br $outer
        b.extend_from_slice(&[
            0x20, 3, 0x6a, 0x21, 3, 0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x20, 1, 0x47, 0x0d, 0,
            0x0b, // end $outer
            0x20, 3,
        ]);
        b
    };

    // Build a 2×-unrolled Mandelbrot-style constant-bound loop `0..35` (non-multiple of 4, 8, 16!)
    // plus a caller function that holds 6 live f32 values across a call to `mandel_35` to verify
    // `Xmm8..Xmm13` callee-save preservation!
    let mut bm = Vec::new();
    // param 0: py (i32)
    // locals: 1=px(i32), 2=total(i32), 3=it(i32), 4=cy(f32), 5=cx(f32), 6=zr(f32), 7=zi(f32), 8=zr2(f32), 9=zi2(f32), 10=zr1(f32), 11=zi1(f32)
    bm.extend_from_slice(&[0x20, 0, 0xb3]);
    enc_f32(&mut bm, 0.03f32);
    bm.push(0x94);
    enc_f32(&mut bm, -0.5f32);
    bm.extend_from_slice(&[0x92, 0x21, 4]); // cy
    bm.extend_from_slice(&[0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2]);
    bm.extend_from_slice(&[0x03, 0x40]); // $outer (0..35)
    bm.extend_from_slice(&[0x20, 1, 0xb3]);
    enc_f32(&mut bm, 0.08f32);
    bm.push(0x94);
    enc_f32(&mut bm, -2.0f32);
    bm.extend_from_slice(&[0x92, 0x21, 5]); // cx
    bm.extend_from_slice(&[0x41, 0, 0x21, 3]);
    enc_f32(&mut bm, 0.0);
    bm.extend_from_slice(&[0x21, 6]);
    enc_f32(&mut bm, 0.0);
    bm.extend_from_slice(&[0x21, 7]);
    bm.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40]); // block $done(i32) { loop $in
    // Step 0: zr2 = zr*zr, zi2 = zi*zi; if zr2 + zi2 > 4.0 -> br $done(it)
    bm.extend_from_slice(&[
        0x20, 6, 0x20, 6, 0x94, 0x21, 8, 0x20, 7, 0x20, 7, 0x94, 0x21, 9, 0x20, 8, 0x20, 9, 0x92,
    ]);
    enc_f32(&mut bm, 4.0);
    bm.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b]); // f32.gt
    // Step 1: zi1 = (zr + zr)*zi + cy; zr1 = (zr2 - zi2) + cx; if zr1^2 + zi1^2 > 4.0 -> br $done(it + 1)
    bm.extend_from_slice(&[
        0x20, 6, 0x20, 6, 0x92, 0x20, 7, 0x94, 0x20, 4, 0x92, 0x21, 11, 0x20, 8, 0x20, 9, 0x93,
        0x20, 5, 0x92, 0x21, 10, 0x20, 10, 0x20, 10, 0x94, 0x21, 8, 0x20, 11, 0x20, 11, 0x94, 0x21,
        9, 0x20, 8, 0x20, 9, 0x92,
    ]);
    enc_f32(&mut bm, 4.0);
    bm.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x0c, 2, 0x0b]);
    // Update zr, zi; it += 2; if it != 40 -> br $in; else br $done(40)
    bm.extend_from_slice(&[
        0x20, 8, 0x20, 9, 0x93, 0x20, 5, 0x92, 0x21, 6, 0x20, 10, 0x20, 10, 0x92, 0x20, 11, 0x94,
        0x20, 4, 0x92, 0x21, 7, 0x20, 3, 0x41, 2, 0x6a, 0x22, 3, 0x41, 40, 0x47, 0x0d, 0, 0x0b,
        0x41, 40, 0x0b, // end loop, fallthrough 40, end block
        0x20, 2, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 35, 0x47, 0x0d, 0, 0x0b,
        0x20, 2,
    ]);

    // Caller `call_mandel_preserve(py)` holding 6 live f32s across `call mandel_35` to test Xmm8..13 save/restore!
    let mut bc = Vec::new();
    // locals 1..=6 (f32), 7 (i32)
    for k in 0..6u8 {
        bc.extend_from_slice(&[0x20, 0, 0x41, k + 1, 0x6a, 0xb2]); // f32.convert_i32_s(py + k + 1)
        enc_f32(&mut bc, 0.25f32);
        bc.extend_from_slice(&[0x94, 0x21, k + 1]);
    }
    bc.extend_from_slice(&[0x20, 0, 0x10, 0, 0x21, 7]); // call f0 (mandel_35)
    // Fold all 6 preserved f32s into return i32!
    bc.extend_from_slice(&[0x20, 7]);
    for k in 1..=6u8 {
        bc.extend_from_slice(&[0x20, k, 0xbc, 0x73]); // i32.reinterpret_f32, xor
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0, 0, 0]),
        export_sec(&[
            ("mandel_35", 0, 0),
            ("call_preserve", 0, 1),
            ("cmp_gt", 0, 2),
            ("cmp_ge", 0, 3),
            ("cmp_lt", 0, 4),
            ("cmp_le", 0, 5),
            ("cmp_eq", 0, 6),
            ("cmp_ne", 0, 7),
            ("cmp_not_le", 0, 8),
        ]),
        code_sec(&[
            enc_body(&[(3, 0x7f), (8, 0x7d)], &bm),
            enc_body(&[(6, 0x7d), (1, 0x7f)], &bc),
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5e, true, 4.0),
            ), // f32.gt
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x60, true, 4.0),
            ), // f32.ge
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5d, true, -0.5),
            ), // f32.lt
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5f, true, -0.5),
            ), // f32.le
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5b, true, 0.0),
            ), // f32.eq
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5c, true, 0.0),
            ), // f32.ne
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5f, false, 4.0),
            ), // !(x <= 4.0)
        ]),
    ]);

    // 1. Verify Stage 2 IR emits `Op::SimdOuterLoop` on `mandel_35` AND all 7 `cmp_*` functions,
    //    and does NOT emit `Op::SimdOuterLoop` under `--spectre-mitigations`!
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    for fi in [0usize, 2, 3, 4, 5, 6, 7, 8] {
        let has_outer = irs[fi]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, Op::SimdOuterLoop { .. }));
        assert!(has_outer, "func {fi} must emit Op::SimdOuterLoop");
    }

    let mut irs_sp: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let mut sc = crate::x64::opt::Stage2Scratch::default();
    for ir in &mut irs_sp {
        crate::x64::opt::optimize_func_stage2_with_options(ir, &module, &eff, true, None, &mut sc)
            .unwrap();
        assert!(
            !ir.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i.op, Op::SimdOuterLoop { .. })),
            "Spectre mode must not emit Op::SimdOuterLoop"
        );
    }

    // 2. Compile v2, v3, v4, and Spectre `.so`s + verify disasm + full native oracle parity!
    let isa_v2 = TargetIsa::default();
    let isa_v3 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
    };
    let isa_v4 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: true,
    };
    let mk_opts = |isa: TargetIsa, sp: bool| crate::x64::X64CompileOptions {
        isa,
        spectre_mitigations: sp,
        verify: true,
        ..Default::default()
    };
    let so_v2 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2, false)).unwrap();
    let so_v3 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3, false)).unwrap();
    let so_v4 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4, false)).unwrap();
    let so_sp = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2, true)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-p2-parity");
        let disasm_so = |name: &str, bytes: &[u8]| -> String {
            let p = root.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            let out = std::process::Command::new("objdump")
                .args(["-d", "-M", "intel"])
                .arg(&p)
                .output()
                .expect("objdump must succeed");
            assert!(out.status.success());
            let txt = String::from_utf8(out.stdout).unwrap();
            assert!(!txt.contains("(bad)"), "{name} has (bad) disasm:\n{txt}");
            txt
        };
        let d_v2 = disasm_so("v2.so", &so_v2);
        let d_v3 = disasm_so("v3.so", &so_v3);
        let d_v4 = disasm_so("v4.so", &so_v4);
        let _d_sp = disasm_so("sp.so", &so_sp);
        assert!(d_v2.contains("movmskps"), "v2 must emit SSE2 movmskps");
        assert!(d_v3.contains("vptest"), "v3 must emit AVX2 vptest");
        assert!(d_v4.contains("kortestw"), "v4 must emit AVX-512 kortestw");
        assert!(
            d_v4.contains("vcmpnlt_uqps") || d_v4.contains("c2 cf 15"),
            "v4 must emit quiet unordered vcmpnlt_uqps (0x15) for NaN-exact break-if-gt"
        );

        if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let mut calls: Vec<(&str, i32)> = vec![
                ("mandel_35", 0),
                ("mandel_35", 7),
                ("mandel_35", 19),
                ("call_preserve", 3),
                ("call_preserve", 15),
            ];
            for cname in [
                "cmp_gt",
                "cmp_ge",
                "cmp_lt",
                "cmp_le",
                "cmp_eq",
                "cmp_ne",
                "cmp_not_le",
            ] {
                for &arg in &[0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33, -1, -2, -3] {
                    calls.push((cname, arg));
                }
            }
            let cfg = wtime_runtime::Config {
                features: crate::x64::module::x64_validate_features(),
                limits: crate::x64::module::x64_validate_limits(),
            };
            let engine = wtime_runtime::Engine::new(cfg).unwrap();
            let rt_mod = engine.compile(&wasm).unwrap();
            let mut store = wtime_runtime::Store::new(&engine);
            let inst = wtime_runtime::Linker::new(&engine)
                .instantiate(&mut store, &rt_mod)
                .unwrap();
            let mut expected = Vec::new();
            for &(name, arg) in &calls {
                let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                    unreachable!()
                };
                match store.invoke(f, &[wtime_runtime::Value::I32(arg)]) {
                    Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                        wtime_runtime::Value::I32(v) => expected.push(v as u32),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{name}({arg}) unexpected {other:?}"),
                }
            }
            let mut script = String::new();
            for &(name, arg) in &calls {
                script.push_str(&format!("call {name} {:x}\n", arg as u32));
            }
            let mut variants: Vec<&str> = vec!["v2.so", "sp.so"];
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                variants.push("v3.so");
            }
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512dq")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
            {
                variants.push("v4.so");
            }
            for vname in variants {
                let p = root.0.join(vname);
                let mut child = Command::new(driver)
                    .arg(&p)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(script.as_bytes())
                    .unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "{vname} failed: {out:?}");
                let stdout = std::str::from_utf8(&out.stdout).unwrap();
                let mut lines = stdout.lines();
                assert_eq!(lines.next(), Some("NEW_OK"));
                for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                    let line = lines.next().unwrap();
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let rc: i32 = parts[1].parse().unwrap();
                    let res = u64::from_str_radix(parts[2], 16).unwrap();
                    let trap: u8 = parts[3].parse().unwrap();
                    assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(exp)),
                        "{vname} #{idx} {cname}({arg}) mismatch"
                    );
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, so_sp);
}

/// Regression tests for all 5 concrete soundness findings from the independent final-stretch audit:
/// 1. `optimize_sift_down_loops`: 0-swap early exit (both 2-child and 1-child leaf) must NOT
///    overwrite `a[init_cur]` when `root_val != a[init_cur]`.
/// 2. `dominates_sift_bounds`: diamond CFG `if cur <u end { .. } else { .. }` before sift loop
///    must NOT falsely infer `cur <u end` and must preserve exact OOB trap on `cur = 0x8000_0000`.
/// 3. `version_dynamic_counted_loops` cloning an enclosing counted loop containing
///    `Op::SimdOuterLoop` must remap `args: ValRange` (2D row loop storing `SimdOuterLoop` sums).
/// 4. Sequential multi-loop `vectorize_pure_outer_loops` where Loop 1's `total_next` feeds
///    Loop 2 must keep `def_op` and SSA dominance valid.
#[test]
fn x64_final_stretch_audit_regressions() {
    use crate::x64::ir::Op;
    use crate::x64::lower::TargetIsa;

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };

    // f0: `sift_zero_swap(case: i32) -> i32`
    // end = arg >>u 4 (guarded `<=u 100` BEFORE writing `a[0..3]` so `pre` is a non-empty `Jump`
    // preheader dominated by `end <=u 100` -> `optimize_sift_down_loops` MUST fire!).
    // Initializes mem[32768..] = [999, 10, 20], root_val = (arg & 1) ? 5 : 100.
    // (3<<4):     end=3, root_val=100 (2-child 0-swap -> a[0] MUST remain 999!)
    // (2<<4):     end=2, root_val=100 (1-child leaf 0-swap -> a[0] MUST remain 999!)
    // (3<<4) | 1: end=3, root_val=5   (1 swap -> a[0]=20, a[1]=10, a[2]=5!)
    // locals: 1=end, 2=cur, 3=child, 4=swap, 5=v_swap, 6=v_child, 7=v_right, 8=root_val
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[0x20, 0, 0x41, 4, 0x76, 0x21, 1]); // end = arg >>u 4
    b0.push(0x41);
    leb_i32(&mut b0, 100);
    b0.extend_from_slice(&[
        0x21, 8, // root_val = 100
        0x20, 0, 0x41, 1, 0x71, 0x04, 0x40, 0x41, 5, 0x21, 8, 0x0b, // if arg & 1 -> 5
        0x20, 1, 0x41,
    ]);
    leb_i32(&mut b0, 100);
    b0.extend_from_slice(&[0x4b, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b]); // if end >u 100 return 0
    for (vi, &v) in [999i32, 10, 20].iter().enumerate() {
        b0.push(0x41);
        leb_i32(&mut b0, (vi * 4) as i32);
        b0.push(0x41);
        leb_i32(&mut b0, v);
        b0.extend_from_slice(&[0x36, 2, 0x80, 0x80, 0x02]);
    }
    // sift_down(0, end) using `root_val` (NOT a[0]) as the hoisted root value:
    b0.extend_from_slice(&[
        0x41, 0, 0x21, 2, // cur = 0
        0x02, 0x40, 0x03, 0x40, // block $done { loop $sift
        0x20, 2, 0x41, 1, 0x74, 0x41, 1, 0x6a, 0x22, 3, // child = (cur << 1) + 1
        0x20, 1, 0x4f, 0x0d, 1, // br_if $done (child >=u end)
        0x20, 2, 0x21, 4, // swap = cur
        0x20, 8, 0x21, 5, // v_swap = root_val
        0x20, 3, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 6, // v_child = a[child]
        0x20, 5, 0x20, 6, 0x48, 0x04, 0x40, // if v_swap <s v_child
        0x20, 3, 0x21, 4, 0x20, 6, 0x21, 5, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x20, 1, 0x49, 0x04,
        0x40, // if child+1 <u end
        0x20, 3, 0x41, 1, 0x6a, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 7, 0x20, 5, 0x20,
        7, 0x48, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x21, 4, 0x20, 7, 0x21, 5, 0x0b, 0x0b, 0x20,
        4, 0x20, 2, 0x46, 0x0d, 1, // br_if $done (swap == cur)
        0x20, 2, 0x41, 2, 0x74, 0x20, 5, 0x36, 2, 0x80, 0x80, 0x02, // a[cur] = v_swap
        0x20, 4, 0x41, 2, 0x74, 0x20, 8, 0x36, 2, 0x80, 0x80, 0x02, // a[swap] = root_val
        0x20, 4, 0x21, 2, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Return a[0] ^ (a[1] * 31) ^ (a[2] * 961)
    b0.extend_from_slice(&[
        0x41, 0, 0x28, 2, 0x80, 0x80, 0x02, 0x41, 4, 0x28, 2, 0x80, 0x80, 0x02, 0x41, 31, 0x6c,
        0x73, 0x41, 8, 0x28, 2, 0x80, 0x80, 0x02, 0x41,
    ]);
    leb_i32(&mut b0, 961);
    b0.extend_from_slice(&[0x6c, 0x73]);

    // f1: `sift_diamond(init_cur: i32) -> i32`
    // Diamond CFG `if init_cur <u 10 {} else { mem[0] = 1 }` followed by sift_down(init_cur, 10).
    // On `init_cur = 0x8000_0000`, `2*init_cur + 1 == 1 <u 10`, so `a[init_cur]` MUST trap OOB!
    let mut b1 = Vec::new();
    for (vi, &v) in [1i32, 10, 20, 3, 4, 5, 6, 7, 8, 9].iter().enumerate() {
        b1.push(0x41);
        leb_i32(&mut b1, (vi * 4) as i32);
        b1.push(0x41);
        leb_i32(&mut b1, v);
        b1.extend_from_slice(&[0x36, 2, 0x80, 0x80, 0x02]);
    }
    b1.extend_from_slice(&[
        0x41, 10, 0x21, 1, // end = 10
        0x20, 0, 0x20, 1, 0x49, 0x04, 0x40, // if init_cur <u end
        0x05, 0x41, 0, 0x41, 1, 0x36, 2, 0, 0x0b, // else mem[0] = 1
        0x20, 0, 0x21, 2, // cur = init_cur
        0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x41, 1, 0x74, 0x41, 1, 0x6a, 0x22, 3, 0x20, 1, 0x4f,
        0x0d, 1, 0x20, 2, 0x21, 4, 0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 5,
        0x20, 3, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 6, 0x20, 5, 0x20, 6, 0x48, 0x04,
        0x40, 0x20, 3, 0x21, 4, 0x20, 6, 0x21, 5, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x20, 1, 0x49,
        0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 7,
        0x20, 5, 0x20, 7, 0x48, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x21, 4, 0x20, 7, 0x21, 5,
        0x0b, 0x0b, 0x20, 4, 0x20, 2, 0x46, 0x0d, 1, 0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80,
        0x02, 0x21, 8, 0x20, 2, 0x41, 2, 0x74, 0x20, 5, 0x36, 2, 0x80, 0x80, 0x02, 0x20, 4, 0x41,
        2, 0x74, 0x20, 8, 0x36, 2, 0x80, 0x80, 0x02, 0x20, 4, 0x21, 2, 0x0c, 0, 0x0b, 0x0b, 0x41,
        0, 0x28, 2, 0x80, 0x80, 0x02,
    ]);

    // f2: `mandel_2d_row_bce(rows: i32) -> i32`
    // Enclosing counted loop `py = 0..rows` with `mem[py*4] = row_sum` (BCE-versioned!) around
    // an inner `SimdOuterLoop` `(px = 0..20, it = 0..16)` taking `cy = f32(py) * 0.1 - 0.5`.
    // locals: 1=py, 2=px, 3=row_sum, 4=it, 5=grand, 6=cy(f32), 7=x0(f32), 8=x(f32)
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 5, // grand = 0
        0x20, 0, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b, // if rows == 0 return 0
        0x41, 0, 0x21, 1, // py = 0
        0x03, 0x40, // loop $rows
        0x20, 1, 0xb3, // f32.convert_i32_u(py)
    ]);
    enc_f32(&mut b2, 0.1);
    b2.push(0x94);
    enc_f32(&mut b2, -0.5);
    b2.extend_from_slice(&[0x92, 0x21, 6]); // cy
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 2, // px = 0
        0x41, 0, 0x21, 3, // row_sum = 0
        0x03, 0x40, // loop $px (0..20)
        0x20, 2, 0xb3,
    ]);
    enc_f32(&mut b2, 0.08);
    b2.push(0x94);
    enc_f32(&mut b2, -1.2);
    b2.extend_from_slice(&[0x92, 0x20, 6, 0x92, 0x21, 7]); // x0
    b2.extend_from_slice(&[0x41, 0, 0x21, 4, 0x20, 7, 0x21, 8]); // it=0, x=x0
    b2.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 8]);
    enc_f32(&mut b2, 4.0);
    b2.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b, 0x20, 8, 0x20, 8, 0x94, 0x20, 7, 0x92, 0x21, 8,
        0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41, 16, 0x47, 0x0d, 0, 0x0b, 0x41, 16, 0x0b, 0x20, 3,
        0x6a, 0x21, 3, // row_sum += res_it
        0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x41, 20, 0x47, 0x0d, 0, 0x0b, // end $px
        // mem[py * 4] = row_sum
        0x20, 1, 0x41, 2, 0x74, 0x20, 3, 0x36, 2, 0, // grand += mem[py * 4]
        0x20, 5, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x6a, 0x21, 5, 0x20, 1, 0x41, 1, 0x6a, 0x22,
        1, 0x20, 0, 0x49, 0x0d, 0, 0x0b, // end $rows
        0x20, 5,
    ]);

    // f3: `chained_outer_simd(n: i32) -> i32`
    // Two sequential vectorizable outer loops where Loop 1's `total_next` feeds Loop 2's `init_total`!
    // locals: 1=px, 2=total, 3=it, 4=x0(f32), 5=x(f32)
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[
        0x41, 0, 0x21, 2, // total = 0
        0x20, 0, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b, // if n == 0 return 0
        0x41, 0, 0x21, 1, // px = 0
        0x03, 0x40, // Loop 1: dynamic 0..n
        0x20, 1, 0xb3,
    ]);
    enc_f32(&mut b3, 0.09);
    b3.push(0x94);
    enc_f32(&mut b3, -1.0);
    b3.extend_from_slice(&[0x92, 0x21, 4, 0x41, 0, 0x21, 3, 0x20, 4, 0x21, 5]);
    b3.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 5]);
    enc_f32(&mut b3, 4.0);
    b3.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b, 0x20, 5, 0x20, 5, 0x94, 0x20, 4, 0x92, 0x21, 5,
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x41, 12, 0x47, 0x0d, 0, 0x0b, 0x41, 12, 0x0b, 0x20, 2,
        0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 0, 0x47, 0x0d, 0,
        0x0b, // end Loop 1
        // Loop 2: static 0..20 starting from `total` produced by Loop 1!
        0x41, 0, 0x21, 1, 0x03, 0x40, 0x20, 1, 0xb3,
    ]);
    enc_f32(&mut b3, 0.07);
    b3.push(0x94);
    enc_f32(&mut b3, -0.8);
    b3.extend_from_slice(&[0x92, 0x21, 4, 0x41, 0, 0x21, 3, 0x20, 4, 0x21, 5]);
    b3.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 5]);
    enc_f32(&mut b3, 4.0);
    b3.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b, 0x20, 5, 0x20, 5, 0x94, 0x20, 4, 0x92, 0x21, 5,
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x41, 12, 0x47, 0x0d, 0, 0x0b, 0x41, 12, 0x0b, 0x20, 2,
        0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 20, 0x47, 0x0d, 0,
        0x0b, // end Loop 2
        0x20, 2,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("sift_zero_swap", 0, 0),
            ("sift_diamond", 0, 1),
            ("mandel_2d_row_bce", 0, 2),
            ("chained_outer_simd", 0, 3),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(8, 0x7f)], &b0),
            enc_body(&[(8, 0x7f)], &b1),
            enc_body(&[(5, 0x7f), (3, 0x7d)], &b2),
            enc_body(&[(3, 0x7f), (2, 0x7d)], &b3),
        ]),
    ]);

    // 1. Verify Stage 2 IR passes `verify_ir` on all 4 functions, `f0` triggers
    //    `optimize_sift_down_loops` (with guarded sunk exit store), and `f2` emits BOTH
    //    `Op::SimdOuterLoop` and `Op::StoreScaled` / `Op::StoreUnchecked` (BCE-cloned)!
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    assert!(
        irs[0]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                Op::LoadScaled {
                    scale: 4,
                    offset: 32772,
                    ..
                }
            )),
        "f0 must exercise optimize_sift_down_loops with 0-swap guard"
    );
    let f2_simd_cnt = irs[2]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::SimdOuterLoop { .. }))
        .count();
    assert!(
        f2_simd_cnt >= 2,
        "f2 must emit Op::SimdOuterLoop AND clone it into BCE fast row loop (found {f2_simd_cnt})"
    );
    let f3_simd_cnt = irs[3]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::SimdOuterLoop { .. }))
        .count();
    assert!(
        f3_simd_cnt >= 1,
        "f3 must emit Op::SimdOuterLoop on sequential chained loops"
    );

    // 2. Compile for v2, v3, v4 and verify native oracle parity (including OOB trap on diamond)!
    let isa_v2 = TargetIsa::default();
    let isa_v3 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
    };
    let isa_v4 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: true,
    };
    let mk_opts = |isa: TargetIsa| crate::x64::X64CompileOptions {
        isa,
        verify: true,
        ..Default::default()
    };
    let so_v2 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2)).unwrap();
    let so_v3 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3)).unwrap();
    let so_v4 = crate::x64::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let calls: Vec<(&str, u32)> = vec![
            ("sift_zero_swap", 3 << 4),       // end=3, root_val=100 (2-child 0-swap)
            ("sift_zero_swap", 2 << 4),       // end=2, root_val=100 (1-child leaf 0-swap)
            ("sift_zero_swap", (3 << 4) | 1), // end=3, root_val=5   (1 swap)
            ("sift_diamond", 0),
            ("sift_diamond", 0x8000_0000),
            ("mandel_2d_row_bce", 0),
            ("mandel_2d_row_bce", 1),
            ("mandel_2d_row_bce", 5),
            ("mandel_2d_row_bce", 17),
            ("chained_outer_simd", 0),
            ("chained_outer_simd", 1),
            ("chained_outer_simd", 5),
            ("chained_outer_simd", 17),
            ("chained_outer_simd", 25),
        ];
        let cfg = wtime_runtime::Config {
            features: crate::x64::module::x64_validate_features(),
            limits: crate::x64::module::x64_validate_limits(),
        };
        let engine = wtime_runtime::Engine::new(cfg).unwrap();
        let rt_mod = engine.compile(&wasm).unwrap();
        let mut store = wtime_runtime::Store::new(&engine);
        let inst = wtime_runtime::Linker::new(&engine)
            .instantiate(&mut store, &rt_mod)
            .unwrap();
        let mut expected: Vec<Result<u32, u8>> = Vec::new();
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
            let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                unreachable!()
            };
            match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
                Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                    wtime_runtime::Value::I32(v) => expected.push(Ok(v as u32)),
                    other => panic!("{other:?}"),
                },
                Err(e) => {
                    let code = match e.trap_code {
                        Some(wtime_types::TrapCode::MemoryOutOfBounds) => 2u8,
                        other => panic!("{name}({arg:#x}) unexpected trap {other:?}"),
                    };
                    expected.push(Err(code));
                }
                other => panic!("{name}({arg:#x}) unexpected {other:?}"),
            }
        }
        let root = crate::build::create_fresh_test_root("wtime-aot-final-audit");
        let mut variants: Vec<(&str, &[u8])> = vec![("v2.so", &so_v2)];
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            variants.push(("v3.so", &so_v3));
        }
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512dq")
            && std::arch::is_x86_feature_detected!("avx512bw")
            && std::arch::is_x86_feature_detected!("avx512vl")
        {
            variants.push(("v4.so", &so_v4));
        }
        for (vname, bytes) in variants {
            let p = root.0.join(vname);
            std::fs::write(&p, bytes).unwrap();
            let mut child = Command::new(driver)
                .arg(&p)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{vname} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"));
            for (&(cname, arg), &exp) in calls.iter().zip(&expected) {
                let line = lines.next().unwrap();
                let parts: Vec<&str> = line.split_whitespace().collect();
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{vname} {cname}({arg:#x}) mismatch"
                    ),
                    Err(et) => {
                        assert_ne!(rc, 0, "{vname} {cname}({arg:#x}) must trap");
                        assert_eq!(trap, et, "{vname} {cname}({arg:#x}) trap code");
                    }
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4);
}

#[test]
fn x64_wave_b_mul_wide_widen_reduce_and_spill_cache_parity() {
    use crate::x64::ir::VecReduceKind;

    let push_i64 = |v: &mut Vec<u8>, mut val: i64| {
        v.push(0x42);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    // Helper emitting exact schoolbook 64x64->128 `(lo, hi)` using locals `[a, b, alo, ahi, blo, bhi, p1, p2]`:
    // Leaves `(lo, hi)` on the stack (actually stores `lo` into `lo_loc`, `hi` into `hi_loc`).
    let emit_schoolbook_mul_wide = |out: &mut Vec<u8>,
                                    a: u8,
                                    b: u8,
                                    alo: u8,
                                    ahi: u8,
                                    blo: u8,
                                    bhi: u8,
                                    p1: u8,
                                    p2: u8,
                                    lo_out: u8,
                                    hi_out: u8| {
        // lo = a * b
        out.extend_from_slice(&[0x20, a, 0x20, b, 0x7e, 0x21, lo_out]);
        // blo = b & 0xffff_ffff; bhi = b >>u 32
        out.extend_from_slice(&[0x20, b]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, blo, 0x20, b, 0x42, 32, 0x88, 0x21, bhi]);
        // alo = a & 0xffff_ffff; ahi = a >>u 32
        out.extend_from_slice(&[0x20, a]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, alo, 0x20, a, 0x42, 32, 0x88, 0x21, ahi]);
        // p1 = alo * bhi; p2 = ahi * blo
        out.extend_from_slice(&[
            0x20, alo, 0x20, bhi, 0x7e, 0x21, p1, 0x20, ahi, 0x20, blo, 0x7e, 0x21, p2,
        ]);
        // mid = ((alo * blo) >>u 32) + (p1 & mask) + (p2 & mask)
        out.extend_from_slice(&[0x20, alo, 0x20, blo, 0x7e, 0x42, 32, 0x88, 0x20, p1]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c, 0x20, p2]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c]);
        // hi = (mid >>u 32) + (p1 >>u 32) + (p2 >>u 32) + (ahi * bhi)
        out.extend_from_slice(&[
            0x42, 32, 0x88, 0x20, p1, 0x42, 32, 0x88, 0x7c, 0x20, p2, 0x42, 32, 0x88, 0x7c, 0x20,
            ahi, 0x20, bhi, 0x7e, 0x7c, 0x21, hi_out,
        ]);
    };

    // f0: `mul_wide_suite(case_id: i32) -> i32`
    // Tests runtime 4-term `mul_wide` (including carry=2 & squaring), constant `b = 10` collapsed
    // 2-term `mul_wide`, constant 64-bit `b = 0x1234_5678_9abc_def1` `mul_wide`, and `add_carry`
    // `Select(1i64, 0i64, lt_u)` on inputs loaded from linear memory (`[0..16]`), writing exact
    // 128-bit results back to memory and returning a folded 32-bit digest.
    // Locals: 0=case(i32), 1..=14=i64 (1=a, 2=b, 3=alo, 4=ahi, 5=blo, 6=bhi, 7=p1, 8=p2,
    //         9=lo, 10=hi, 11=acc_lo, 12=acc_hi, 13=sum, 14=carry)
    let mut b0 = Vec::new();
    // Load `a` from mem[case*16], `b` from mem[case*16 + 8]
    b0.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 0, 0x21, 1, // a = load64(case*16)
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 8, 0x21, 2, // b = load64(case*16 + 8)
    ]);
    // 1) Runtime (a, b)
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    // add_carry test: sum = lo + b; carry = select(1i64, 0i64, sum <u lo)
    b0.extend_from_slice(&[
        0x20, 9, 0x20, 2, 0x7c, 0x21, 13, // sum = lo + b
        0x42, 1, 0x42, 0, 0x20, 13, 0x20, 9, 0x54, 0x1b, 0x21,
        14, // carry = select(1,0,sum<u lo)
        0x20, 13, 0x21, 11, // acc_lo = sum
        0x20, 10, 0x20, 14, 0x7c, 0x21, 12, // acc_hi = hi + carry
    ]);
    // 2) Squaring (a, a)
    emit_schoolbook_mul_wide(&mut b0, 1, 1, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x21, 11, // acc_lo ^= lo
        0x20, 12, 0x20, 10, 0x85, 0x21, 12, // acc_hi ^= hi
    ]);
    // 3) Collapsed 2-term constant b = 10
    b0.extend_from_slice(&[0x42, 10, 0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x7c, 0x21, 11, // acc_lo += lo
        0x20, 12, 0x20, 10, 0x7c, 0x21, 12, // acc_hi += hi
    ]);
    // 4) 64-bit constant b = 0x1234_5678_9abc_def1
    push_i64(&mut b0, 0x1234_5678_9abc_def1u64 as i64);
    b0.extend_from_slice(&[0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x21, 11, // acc_lo ^= lo
        0x20, 12, 0x20, 10, 0x85, 0x21, 12, // acc_hi ^= hi
        // Return 32-bit folded digest of `(acc_lo, acc_hi)`
        0x20, 11, 0x20, 11, 0x42, 32, 0x88, 0x85, 0x20, 12, 0x42, 7, 0x89, 0x85, 0x20, 12, 0x42, 29,
        0x88, 0x85, 0xa7,
    ]);

    // f1: `widen_reduce_suite(n: i32) -> i32`
    // Initializes `n` u32 elements at addr 4096 (including high-bit values >= 0x8000_0000 and
    // 0xffff_ffff so sum exceeds u32::MAX!), then runs:
    //   1. `U32ZextSum`: sum_{i=0..n} (arr[i] as u64)
    //   2. `U32XorZextSum` (runtime mask = (n * 0x9e3779b1) | 0x8000_0001): sum_{i=0..n} ((arr[i] ^ mask) as u64)
    //   3. `U32XorZextSum` (const mask = 0x5a5a_a5a5): sum_{i=0..n} ((arr[i] ^ 0x5a5a_a5a5) as u64)
    // Locals: 0=n, 1=i, 2=mask (i32), 3=sum1, 4=sum2, 5=sum3 (i64)
    let mut b1 = Vec::new();
    // Init arr[i] at 4096 + (i<<2) = (i * 0x7f4a7c15) ^ 0x8000_0005
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1,
    ]);
    b1.extend_from_slice(&[0x20, 1, 0x41, 2, 0x74, 0x20, 1]);
    b1.push(0x41);
    leb_i32(&mut b1, 0x7f4a_7c15u32 as i32);
    b1.push(0x6c);
    b1.push(0x41);
    leb_i32(&mut b1, 0x8000_0005u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0x36, 2, 0x80, 0x20, // store at offset 4096
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // mask = (n * 0x9e37_79b1) | 0x8000_0001
    b1.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b1, 0x9e37_79b1u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0001u32 as i32);
    b1.extend_from_slice(&[0x72, 0x21, 2]);
    // Loop 1: sum1 = 17 + sum(i64.extend_i32_u(arr[i]))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 17, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0xad, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 2: sum2 = 29 + sum(i64.extend_i32_u(arr[i] ^ mask))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 29, 0x21, 4, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 4, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x20, 2, 0x73, 0xad, 0x7c, 0x21,
        4, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 3: sum3 = 41 + sum(i64.extend_i32_u(arr[i] ^ 0x5a5a_a5a5))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 41, 0x21, 5, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 5, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x41,
    ]);
    leb_i32(&mut b1, 0x5a5a_a5a5u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0xad, 0x7c, 0x21, 5, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Fold all 64 bits of sum1, sum2, sum3 into i32 return
    b1.extend_from_slice(&[
        0x20, 3, 0x20, 4, 0x42, 3, 0x89, 0x85, 0x20, 5, 0x42, 11, 0x89, 0x85, 0x21, 3, 0x20, 3,
        0x20, 3, 0x42, 32, 0x88, 0x85, 0xa7,
    ]);

    // f2: `spill_cache_stress(x: i32) -> i32`
    // Keeps 18 live i32 values across loads, stores, muls (including imm=7/31/33), and cmps
    // so multi-instruction `SpillRegCache` forwarding and invalidation are heavily exercised!
    let mut b2 = Vec::new();
    for k in 1u8..=18 {
        // local k = (x * (k*2 + 1)) ^ (k * 17)
        b2.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b2, i32::from(k) * 2 + 1);
        b2.extend_from_slice(&[0x6c, 0x41]);
        leb_i32(&mut b2, i32::from(k) * 17);
        b2.extend_from_slice(&[0x73, 0x21, k]);
    }
    // Store all 18 to mem[256 + k*4], then read back with interleaved ops across all 18 live locals.
    for k in 1u8..=18 {
        b2.extend_from_slice(&[0x41]);
        leb_i32(&mut b2, 256 + i32::from(k) * 4);
        b2.extend_from_slice(&[0x20, k, 0x36, 2, 0]);
    }
    b2.extend_from_slice(&[0x20, 1]);
    for k in 2u8..=18 {
        // acc = ((acc * 7 + mem[256 + k*4]) ^ (local[k] % 287)) + (local[k] <u local[k-1])
        // Exercises multi-inst spill forwarding AND non-preserving magic `rem_u(287)` on spilled values!
        b2.extend_from_slice(&[0x41, 7, 0x6c, 0x41]);
        leb_i32(&mut b2, 256 + i32::from(k) * 4);
        b2.extend_from_slice(&[0x28, 2, 0, 0x6a, 0x20, k, 0x41]);
        leb_i32(&mut b2, 287);
        b2.extend_from_slice(&[0x70, 0x73, 0x20, k, 0x20, k - 1, 0x49, 0x6a]);
    }

    // Populate 6 edge-case (a, b) pairs in data segment at memory offset 0 (96 bytes):
    let pairs: [(u64, u64); 6] = [
        (0, 0),
        (1, u64::MAX),
        (u64::MAX, u64::MAX),
        (0xffff_ffff_0000_0000, 0x0000_0000_ffff_ffff),
        (0x8000_0000_ffff_ffff, 0xdead_beef_cafe_babe),
        (0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff01),
    ];
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, (pairs.len() * 16) as u32);
    for (a, b) in pairs {
        data_payload.extend_from_slice(&a.to_le_bytes());
        data_payload.extend_from_slice(&b.to_le_bytes());
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("mul_wide", 0, 0),
            ("widen_reduce", 0, 1),
            ("spill_stress", 0, 2),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(14, 0x7e)], &b0),
            enc_body(&[(2, 0x7f), (3, 0x7e)], &b1),
            enc_body(&[(18, 0x7f)], &b2),
        ]),
        section(11, &data_payload),
    ]);

    // 1. Verify Stage 2 IR emits `IntBinOp::MulHiU` (>= 4 times in f0), `U32ZextSum` & `U32XorZextSum` in f1!
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    let mul_hi_cnt = irs[0]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::I64Bin(IntBinOp::MulHiU, _, _)))
        .count();
    assert_eq!(
        mul_hi_cnt, 4,
        "expected all 4 schoolbook mul_wide patterns (runtime, square, const10, const64) to fold to MulHiU"
    );
    let has_zext_sum = irs[1].blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i.op,
            Op::VecReduceLoop {
                kind: VecReduceKind::U32ZextSum,
                ..
            }
        )
    });
    let xor_zext_cnt = irs[1]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::VecReduceLoop {
                    kind: VecReduceKind::U32XorZextSum,
                    ..
                }
            )
        })
        .count();
    assert!(has_zext_sum, "expected VecReduceKind::U32ZextSum in f1 IR");
    assert!(
        xor_zext_cnt >= 2,
        "expected both runtime-mask and const-mask VecReduceKind::U32XorZextSum in f1 IR (got {xor_zext_cnt})"
    );

    // 2. Execute natively across ALL THREE x64 ISA tiers (SSE2 v2, AVX2 v3, AVX-512 v4)!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        // Reference Rust expectations (100% independent of compiler):
        let expected_mul = |cid: usize| -> u32 {
            let (a, b) = pairs[cid];
            let p0 = u128::from(a) * u128::from(b);
            let lo0 = p0 as u64;
            let hi0 = (p0 >> 64) as u64;
            let sum = lo0.wrapping_add(b);
            let carry = u64::from(sum < lo0);
            let mut acc_lo = sum;
            let mut acc_hi = hi0.wrapping_add(carry);
            let p1 = u128::from(a) * u128::from(a);
            acc_lo ^= p1 as u64;
            acc_hi ^= (p1 >> 64) as u64;
            let p2 = u128::from(a) * 10u128;
            acc_lo = acc_lo.wrapping_add(p2 as u64);
            acc_hi = acc_hi.wrapping_add((p2 >> 64) as u64);
            let p3 = u128::from(a) * 0x1234_5678_9abc_def1u128;
            acc_lo ^= p3 as u64;
            acc_hi ^= (p3 >> 64) as u64;
            (acc_lo ^ (acc_lo >> 32) ^ acc_hi.rotate_left(7) ^ (acc_hi >> 29)) as u32
        };
        let expected_widen = |n: u32| -> u32 {
            let mask = n.wrapping_mul(0x9e37_79b1) | 0x8000_0001;
            let mut s1 = 17u64;
            let mut s2 = 29u64;
            let mut s3 = 41u64;
            for i in 0..n {
                let v = i.wrapping_mul(0x7f4a_7c15) ^ 0x8000_0005;
                s1 = s1.wrapping_add(u64::from(v));
                s2 = s2.wrapping_add(u64::from(v ^ mask));
                s3 = s3.wrapping_add(u64::from(v ^ 0x5a5a_a5a5));
            }
            let f = s1 ^ s2.rotate_left(3) ^ s3.rotate_left(11);
            (f ^ (f >> 32)) as u32
        };
        let expected_spill = |x: u32| -> u32 {
            let mut loc = [0u32; 19];
            for k in 1u32..=18 {
                loc[k as usize] = x.wrapping_mul(k * 2 + 1) ^ (k * 17);
            }
            let mut acc = loc[1];
            for k in 2usize..=18 {
                acc = (acc.wrapping_mul(7).wrapping_add(loc[k]) ^ (loc[k] % 287))
                    .wrapping_add(u32::from(loc[k] < loc[k - 1]));
            }
            acc
        };

        let root = crate::build::create_fresh_test_root("wtime-aot-wave-b");
        let mut configs = vec![
            ("v2", TargetIsa::default()),
            (
                "v3",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: false,
                },
            ),
        ];
        if std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512dq")
            && std::is_x86_feature_detected!("avx512bw")
            && std::is_x86_feature_detected!("avx512vl")
        {
            configs.push((
                "v4",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: true,
                },
            ));
        }
        for (tag, isa) in configs {
            let so = compile_wasm_to_x64_so(
                &wasm,
                &X64CompileOptions {
                    isa,
                    verify: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let path = root.0.join(format!("wave_b_{tag}.so"));
            std::fs::write(&path, so).unwrap();
            let mut child = Command::new(driver)
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = String::new();
            let mut expected = String::from("NEW_OK\n");
            for cid in 0..pairs.len() {
                input.push_str(&format!("call mul_wide {cid:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_mul(cid)));
            }
            for &n in &[0u32, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 67] {
                input.push_str(&format!("call widen_reduce {n:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_widen(n)));
            }
            for &x in &[0u32, 1, 42, 0xdead_beef, 0xffff_ffff] {
                input.push_str(&format!("call spill_stress {x:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_spill(x)));
            }
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "wave_b_{tag} failed");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "wave_b_{tag} oracle mismatch"
            );
        }
    }
}

#[test]
fn avx2_byte_mask32_fusion_disasm_vzeroupper_and_native_parity() {
    // Helper to encode a SIMD prefix opcode `0xfd <uleb>`
    let push_simd = |out: &mut Vec<u8>, op: u32| {
        out.push(0xfd);
        leb_u32(out, op);
    };
    // Helper: v128.load align=0 offset=off mem=mem_idx
    let push_v128_load = |out: &mut Vec<u8>, mem: u32, off: u32| {
        out.push(0xfd);
        out.push(0x00);
        if mem == 0 {
            out.push(0x00);
        } else {
            out.push(0x40);
            leb_u32(out, mem);
        }
        leb_u32(out, off);
    };
    // Build a 1-stream 32B scan body using immediate memarg offset +16:
    // (param base: i32, needle: i32) -> i32
    let mut b_scan1 = Vec::new();
    // l2 = i8x16.splat(needle)
    b_scan1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut b_scan1, 0x0f);
    b_scan1.extend_from_slice(&[0x21, 2]);
    // lo = i8x16.bitmask(i8x16.eq(v128.load(base, 0), l2))
    b_scan1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut b_scan1, 0, 0);
    b_scan1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut b_scan1, 0x23);
    push_simd(&mut b_scan1, 0x64);
    // hi = i8x16.bitmask(i8x16.eq(v128.load(base, 16), l2)) << 16
    b_scan1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut b_scan1, 0, 16);
    b_scan1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut b_scan1, 0x23);
    push_simd(&mut b_scan1, 0x64);
    b_scan1.extend_from_slice(&[0x41, 16, 0x74, 0x72]); // shl 16; i32.or

    // Build a 2-stream 32B scan body matching exact `ripgrep/scan.sq` address form:
    // (param ptr: i32, at: i32, off: i32, c0: i32, c1: i32) -> i32
    let build_scan2 = |comb_op: u32, use_add16_form: bool| -> Vec<u8> {
        let mut b = Vec::new();
        // l5 = splat(c0), l6 = splat(c1)
        b.extend_from_slice(&[0x20, 3]);
        push_simd(&mut b, 0x0f);
        b.extend_from_slice(&[0x21, 5]);
        b.extend_from_slice(&[0x20, 4]);
        push_simd(&mut b, 0x0f);
        b.extend_from_slice(&[0x21, 6]);
        // Low 16B:
        // a_lo = v128.load(ptr + at, 0)
        b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a]);
        push_v128_load(&mut b, 0, 0);
        b.extend_from_slice(&[0x20, 5]);
        push_simd(&mut b, 0x23);
        // b_lo = v128.load(ptr + (at + off), 0)
        b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x6a]);
        push_v128_load(&mut b, 0, 0);
        b.extend_from_slice(&[0x20, 6]);
        push_simd(&mut b, 0x23);
        push_simd(&mut b, comb_op);
        push_simd(&mut b, 0x64);
        // High 16B:
        if use_add16_form {
            // a_hi = v128.load(ptr + (at + 16), 0)
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x41, 16, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 0);
        } else {
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a]);
            push_v128_load(&mut b, 0, 16);
        }
        b.extend_from_slice(&[0x20, 5]);
        push_simd(&mut b, 0x23);
        if use_add16_form {
            // b_hi = v128.load(ptr + ((at + off) + 16), 0)
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x41, 16, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 0);
        } else {
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 16);
        }
        b.extend_from_slice(&[0x20, 6]);
        push_simd(&mut b, 0x23);
        push_simd(&mut b, comb_op);
        push_simd(&mut b, 0x64);
        b.extend_from_slice(&[0x41, 16, 0x74, 0x72]); // (hi << 16) | lo
        b
    };

    // f0: scan1_off, f1: scan2_minu (add16), f2: scan2_and, f3: scan2_or, f4: scan2_xor, f5: scan2_maxu
    // f6: dispatch(case_id: i32) -> i32 for oracle/native parity testing!
    let b_minu = build_scan2(0x77, true);
    let b_and = build_scan2(0x4e, true);
    let b_or = build_scan2(0x50, false);
    let b_xor = build_scan2(0x51, false);
    let b_maxu = build_scan2(0x79, true);

    // Dispatcher `run(case_id: i32) -> i32` calling f0..f5 on deterministic active-data bytes.
    // Active data at offset 0..80:
    //   byte[i] = b'a' if i in {0, 7, 15, 16, 23, 31, 32, 33} else b'x'
    //   offset 40..80 has overlapping pattern for stream B.
    let mut mem_init = vec![b'x'; 96];
    for &i in &[0usize, 5, 15, 16, 22, 31, 32, 35, 45, 50, 62] {
        mem_init[i] = b'A';
    }
    for &i in &[3usize, 8, 18, 19, 25, 34, 38, 48, 65] {
        mem_init[i] = b'Z';
    }
    let mut b_run = Vec::new();
    let cases: &[(u32, &[i32])] = &[
        (0, &[0, b'A' as i32]), // 0: 1-stream aligned, hits bits 0,5,15,16,22,31
        (0, &[3, b'A' as i32]), // 1: 1-stream unaligned (+3), hits across 16B boundary
        (0, &[0, b'Q' as i32]), // 2: 1-stream zero matches
        (1, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 3: 2-stream min_u (ripgrep pattern!)
        (1, &[2, 1, 3, b'A' as i32, b'Z' as i32]), // 4: 2-stream min_u unaligned
        (2, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 5: 2-stream and
        (3, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 6: 2-stream or
        (4, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 7: 2-stream xor
        (5, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 8: 2-stream max_u
        (0, &[65505, b'A' as i32]), // 9: OOB trap (65505 + 32 == 65537 > 65536)
        (0, &[65504, b'A' as i32]), // 10: exact last valid 32B window (65504..65536)
    ];
    for (ci, &(fidx, args)) in cases.iter().enumerate() {
        b_run.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b_run, ci as i32);
        b_run.extend_from_slice(&[0x46, 0x04, 0x40]); // i32.eq; if
        for &a in args {
            b_run.push(0x41);
            leb_i32(&mut b_run, a);
        }
        b_run.push(0x10);
        leb_u32(&mut b_run, fidx);
        b_run.extend_from_slice(&[0x0f, 0x0b]); // return; end
    }
    b_run.extend_from_slice(&[0x41, 0]);

    let ty_body = vec![
        3u8, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 0: (i32, i32) -> i32
        0x60, 5, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, // type 1: (5×i32) -> i32
        0x60, 1, 0x7f, 1, 0x7f, // type 2: (i32) -> i32
    ];
    let mut code = vec![7u8];
    code.extend_from_slice(&enc_body(&[(1, 0x7b)], &b_scan1));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_minu));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_and));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_or));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_xor));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_maxu));
    code.extend_from_slice(&enc_body(&[], &b_run));
    let mut data_payload = vec![1u8, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, mem_init.len() as u32);
    data_payload.extend_from_slice(&mem_init);
    // Memory with explicit max=2 (< 65536 so add16 wrap-free proof applies!)
    let mem_sec = section(5, &[1, 1, 1, 2]);
    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0, 1, 1, 1, 1, 1, 2]),
        mem_sec,
        export_sec(&[
            ("scan1", 0, 0),
            ("scan2_minu", 0, 1),
            ("scan2_and", 0, 2),
            ("scan2_or", 0, 3),
            ("scan2_xor", 0, 4),
            ("scan2_maxu", 0, 5),
            ("run", 0, 6),
        ]),
        section(10, &code),
        section(11, &data_payload),
    ]);

    // 1. Verify Stage 2 emits `Op::Avx2ByteMask32` on ALL 6 scan functions!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let irs_raw: Vec<IrFunc> = (0..6)
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    let effects = crate::x64::opt::compute_module_effects(&irs_raw, &module, None).unwrap();
    for (bi, raw) in irs_raw.iter().enumerate() {
        let mut ir = raw.clone();
        crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
        verify_ir(&ir, &module).unwrap();
        assert!(
            ir.blocks.iter().any(|bb| bb
                .insts
                .iter()
                .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
            "expected func {bi} to emit Op::Avx2ByteMask32"
        );
    }

    // 2. Wrap-guard negative test: memory with max=65536 (no explicit max) must NOT fuse
    //    `addr + 16` (wrap risk at 0xffff_fff0), while immediate memarg `offset=16` STILL fuses!
    let wasm_4gib = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0, 1]),
        section(5, &[1, 0, 1]), // min=1, no max -> eff_max = 65536
        export_sec(&[("scan1", 0, 0), ("scan2_minu", 0, 1)]),
        section(10, &{
            let mut c = vec![2u8];
            c.extend_from_slice(&enc_body(&[(1, 0x7b)], &b_scan1));
            c.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_minu));
            c
        }),
    ]);
    let val4 =
        wtime_validate::validate(&wasm_4gib, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let mod4 = admit_x64_module(val4.decoded()).unwrap();
    let ir4: Vec<IrFunc> = (0..2)
        .map(|bi| lower_wasm_to_ir(val4.decoded(), &mod4, bi).unwrap())
        .collect();
    let eff4 = crate::x64::opt::compute_module_effects(&ir4, &mod4, None).unwrap();
    let mut ir4_0 = ir4[0].clone();
    crate::x64::opt::optimize_func_stage2(&mut ir4_0, &mod4, &eff4, None).unwrap();
    assert!(
        ir4_0.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
        "memarg offset+16 must still fuse when max_pages == 65536"
    );
    let mut ir4_1 = ir4[1].clone();
    crate::x64::opt::optimize_func_stage2(&mut ir4_1, &mod4, &eff4, None).unwrap();
    assert!(
        !ir4_1.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
        "wrapping addr+16 must NOT fuse when max_pages == 65536"
    );

    // 3. Compile x64-v2 (SSE2 fallback) and x64-v3 (AVX2) and inspect AVX2 disassembly!
    let isa_v2 = TargetIsa::default();
    let isa_v3 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
    };
    let so_v2 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v2,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!so_v2.is_empty());
    let so_v3 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v3,
            ..Default::default()
        },
    )
    .unwrap();

    // Verify `objdump` decodes valid AVX2 instructions including `vinserti128`, `vpcmpeqb`,
    // `vpminub`, `vpmovmskb`, and `vzeroupper`!
    let root = crate::build::create_fresh_test_root("wtime-aot-avx2-bytemask32");
    let v3_path = root.0.join("v3.so");
    std::fs::write(&v3_path, &so_v3).unwrap();
    if let Ok(od) = std::process::Command::new("objdump")
        .args(["-d", v3_path.to_str().unwrap()])
        .output()
        && od.status.success()
    {
        let dis = String::from_utf8_lossy(&od.stdout);
        for mnem in [
            "vinserti128",
            "vpcmpeqb",
            "vpminub",
            "vpand",
            "vpor",
            "vpxor",
            "vpmaxub",
            "vpmovmskb",
            "vzeroupper",
        ] {
            assert!(
                dis.contains(mnem),
                "expected AVX2 disassembly to contain `{mnem}`"
            );
        }
    }

    // 4. Verify live native execution parity against `wtime-runtime` on BOTH x64-v2 & x64-v3!
    let cfg = wtime_runtime::Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = wtime_runtime::Engine::new(cfg).unwrap();
    let rt_mod = engine.compile(&wasm).unwrap();
    let mut store = wtime_runtime::Store::new(&engine);
    let linker = wtime_runtime::Linker::new(&engine);
    let inst = linker.instantiate(&mut store, &rt_mod).unwrap();
    let wtime_runtime::External::Func(run_fn) = inst.export(&store, "run").unwrap() else {
        panic!("export `run` is not a func");
    };
    let mut expected: Vec<Result<u32, u8>> = Vec::with_capacity(cases.len());
    for ci in 0..cases.len() {
        match store.invoke(run_fn, &[wtime_runtime::Value::I32(ci as i32)]) {
            Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                wtime_runtime::Value::I32(x) => expected.push(Ok(x as u32)),
                other => panic!("unexpected return: {other:?}"),
            },
            Err(e) if e.trap_code == Some(wtime_types::TrapCode::MemoryOutOfBounds) => {
                expected.push(Err(2));
            }
            other => panic!("unexpected oracle outcome on case {ci}: {other:?}"),
        }
    }
    assert_eq!(expected[9], Err(2), "case 9 must trap OOB");
    assert!(
        expected[0].unwrap() != 0 && expected[3].unwrap() != 0,
        "cases 0 and 3 must produce non-zero 32-bit match masks"
    );

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let mut script = String::new();
        for ci in 0..cases.len() {
            script.push_str(&format!("call run {ci:x}\n"));
        }
        for (name, bytes, req_avx2) in [("v2.so", &so_v2, false), ("v3.so", &so_v3, true)] {
            if req_avx2 && !std::arch::is_x86_feature_detected!("avx2") {
                continue;
            }
            let so_path = root.0.join(name);
            std::fs::write(&so_path, bytes).unwrap();
            let mut child = Command::new(driver)
                .arg(&so_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{name} oracle driver failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"), "{name}: {stdout}");
            for (ci, &exp) in expected.iter().enumerate() {
                let line = lines.next().expect("missing CALL line");
                let parts: Vec<&str> = line.split_whitespace().collect();
                assert_eq!(parts[0], "CALL", "{name} case {ci}: {line}");
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{name} case {ci} mismatch"
                    ),
                    Err(tr) => {
                        assert_ne!(rc, 0, "{name} case {ci} should trap");
                        assert_eq!(trap, tr, "{name} case {ci} trap mismatch");
                    }
                }
            }
        }
    }
}

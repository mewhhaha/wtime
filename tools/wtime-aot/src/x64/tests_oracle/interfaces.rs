use super::helpers::{ArgSpec, assert_oracle_matrix, assert_oracle_matrix_with_options, c};
use super::simd_opcodes::push_simd_op;
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i64, leb_u32, section, type_sec, wasm_module,
};
use crate::x64::{X64CompileOptions, compile_wasm_to_x64_so};

// ---- Suite 3: Multi-value ABI (10 GP args, 10 V128 args, 24 i64 overflow returns, recursive),
//               V128 subset, br_table, implicit-else + loop-carried locals, live Xmm0 across helpers ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_multivalue_v128_cfg_and_live_xmm_across_helpers() {
    // Type 0: (i32) -> (i32)
    // Type 1: 10 i64 args -> 24 i64 overflow results!
    // Type 2: 10 v128 args -> (i64) (9th & 10th v128 stack args non-overlapping!)
    // Type 3: (i32, i32) -> (i32, i32) (recursive multi-value fib-pair!)
    // Type 4: (f64) -> (f64)
    let ten_i64 = [0x7eu8; 10];
    let twentyfour_i64 = [0x7eu8; 24];
    let ten_v128 = [0x7bu8; 10];

    // f0 (type 1): returns 24 distinct i64 values derived from all 10 i64 params (4 on stack!).
    let mut b0 = Vec::new();
    for r in 0..24i64 {
        b0.push(0x20);
        leb_u32(&mut b0, (r % 10) as u32);
        b0.push(0x42);
        leb_i64(&mut b0, r * 101 + 7);
        b0.push(0x7c); // i64.add
    }

    // f1 (type 0): calls f0 with 10 i64 args, folds all 24 returned i64 values into an i32 checksum!
    let mut b1 = Vec::new();
    for p in 0..10i64 {
        b1.push(0x20);
        b1.push(0);
        b1.push(0xac); // extend_i32_s
        b1.push(0x42);
        leb_i64(&mut b1, p * 13 + 3);
        b1.push(0x7c);
    }
    b1.extend_from_slice(&[0x10, 0]); // call f0 -> 24 i64s on stack
    // Fold all 24 i64s: mix = mix * 31 + top
    for _ in 0..23 {
        b1.push(0x42);
        leb_i64(&mut b1, 31);
        b1.push(0x7e); // mul
        b1.push(0x7c); // add
    }
    b1.push(0xa7); // i32.wrap_i64

    // f2 (type 2): 10 v128 args -> mixes extract_lane(0) and extract_lane(1) of all 10 v128 args (including 9th & 10th on stack!)
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[0x42, 0]); // acc
    for p in 0..10u32 {
        b2.push(0x20);
        leb_u32(&mut b2, p);
        b2.extend_from_slice(&[0xfd, 0x1d, 0, 0x7c]); // i64x2.extract_lane 0; add
        b2.push(0x20);
        leb_u32(&mut b2, p);
        b2.extend_from_slice(&[0xfd, 0x1d, 1, 0x85]); // i64x2.extract_lane 1; xor
    }

    // f3 (type 0): constructs 10 distinct v128 values using const, splat (1/2/4/8), replace_lane, load/store -> calls f2
    let mut b3 = Vec::new();
    for p in 0..10u32 {
        // v128.const + replace_lane 0 and 1
        b3.extend_from_slice(&[0xfd, 0x0c]);
        b3.extend_from_slice(&[p as u8; 16]);
        b3.push(0x20);
        b3.push(0);
        b3.push(0xac);
        b3.push(0x42);
        leb_i64(&mut b3, (p as i64) * 1000 + 1);
        b3.push(0x7c);
        b3.extend_from_slice(&[0xfd, 0x1e, 0]); // replace_lane 0
        b3.push(0x20);
        b3.push(0);
        b3.push(0xac);
        b3.push(0x42);
        leb_i64(&mut b3, (p as i64) * 1000 + 2);
        b3.push(0x7c);
        b3.extend_from_slice(&[0xfd, 0x1e, 1]); // replace_lane 1
    }
    // Also exercise i8x16/i16x8/i32x4/i64x2 splat + v128.store + v128.load at offset 0:
    b3.extend_from_slice(&[0x10, 2]); // call f2 -> i64
    b3.extend_from_slice(&[0x41, 0, 0x20, 0, 0xfd, 0x0f, 0xfd, 0x0b, 0, 0]); // store i8x16.splat(arg)
    b3.extend_from_slice(&[0x41, 16, 0x20, 0, 0xfd, 0x10, 0xfd, 0x0b, 0, 0]); // store i16x8.splat(arg)
    b3.extend_from_slice(&[0x41, 32, 0x20, 0, 0xfd, 0x11, 0xfd, 0x0b, 0, 0]); // store i32x4.splat(arg)
    b3.extend_from_slice(&[0x41, 48, 0x20, 0, 0xac, 0xfd, 0x12, 0xfd, 0x0b, 0, 0]); // store i64x2.splat(arg)
    b3.extend_from_slice(&[0x41, 0, 0xfd, 0x00, 0, 0, 0xfd, 0x1d, 0, 0x85]); // load 0 -> lane 0 xor
    b3.extend_from_slice(&[0x41, 16, 0xfd, 0x00, 0, 0, 0xfd, 0x1d, 1, 0x85]); // load 16 -> lane 1 xor
    b3.extend_from_slice(&[0x41, 32, 0xfd, 0x00, 0, 0, 0xfd, 0x1d, 0, 0x85]); // load 32 -> lane 0 xor
    b3.extend_from_slice(&[0x41, 48, 0xfd, 0x00, 0, 0, 0xfd, 0x1d, 1, 0x85]); // load 48 -> lane 1 xor
    b3.push(0xa7); // wrap_i64

    // f4 (type 3): recursive multi-value (n, acc) -> (fib(n), sum)
    let mut b4 = Vec::new();
    b4.extend_from_slice(&[
        0x20, 0, 0x41, 1, 0x4c, // n <= 1
        0x04, 0x40, 0x20, 0, 0x20, 1, 0x0f, // return (n, acc)
        0x0b, 0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x20, 0, 0x6a, 0x10,
        4, // (a, b) = f4(n-1, acc+n)
        0x21, 3, 0x21, 2, // l3=b, l2=a
        0x20, 2, 0x20, 0, 0x6a, 0x20, 3,
    ]);
    // f5 (type 0): wrapper calling f4(n, 0) + implicit-else + loop-carried local + br_table
    let mut b5 = Vec::new();
    b5.extend_from_slice(&[0x20, 0, 0x41, 0, 0x10, 4, 0x6a, 0x21, 1]); // l1 = sum of recursive mv
    // loop carrying l1 with implicit-else `if (l2 & 1) { l1 += 3 }` and unreachable block + br_table
    b5.extend_from_slice(&[
        0x41, 5, 0x21, 2, // l2 = 5
        0x03, 0x40, // loop
        0x20, 2, 0x41, 1, 0x71, 0x04, 0x40, // if (l2 & 1) (implicit else!)
        0x20, 1, 0x41, 3, 0x6a, 0x21, 1, 0x0b,
        // br_table inside block(result i32): 0->10, 1->20, default->30
        0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x20, 2, 0x0e, 2, 0, 1,
        0, // br_table [0, 1] default 0
        0x0b, 0x41, 10, 0x0c, 1, 0x0b, 0x41, 20, 0x0b, 0x20, 1, 0x6a, 0x21, 1, 0x20, 2, 0x41, 1,
        0x6b, 0x22, 2, 0x0d, 0, // l2--; br_if loop
        0x0b, 0x20, 1,
    ]);

    // f6 (type 4): live Xmm0 (f64) surviving across ALL HelperKinds: Trunc, MemGrow, MemCopy, MemFill!
    let mut b6 = Vec::new();
    // Keep x (f64) live across trunc, memory.fill, memory.copy, memory.grow, then add them all!
    b6.extend_from_slice(&[
        0x20, 0, 0xaa, // i32.trunc_f64_s(x) (HelperKind::Trunc)
        0x21, 1, 0x41, 128, 1, 0x41, 0x5a, 0x41, 16, 0xfc, 0x0b,
        0x00, // memory.fill(128, 0x5a, 16)
        0x41, 144, 1, 0x41, 128, 1, 0x41, 16, 0xfc, 0x0a, 0x00,
        0x00, // memory.copy(144, 128, 16)
        0x41, 1, 0x40, 0x00, // memory.grow(1) -> old_pages
        0x20, 1, 0x6a, // old_pages + trunc(x)
        0xb7, // f64.convert_i32_s
        0x20, 0,
        0xa0, // + x (x MUST have survived in Xmm0 / spill across all 4 helper kinds!)
    ]);

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f], &[0x7f]),
            (&ten_i64, &twentyfour_i64),
            (&ten_v128, &[0x7e]),
            (&[0x7f, 0x7f], &[0x7f, 0x7f]),
            (&[0x7c], &[0x7c]),
        ]),
        func_sec(&[1, 0, 2, 0, 3, 0, 4]),
        section(5, &[1, 0x01, 1, 4]), // memory min=1 max=4
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("mv24", 0, 1),
            ("v128_10", 0, 3),
            ("cfg_mv", 0, 5),
            ("live_xmm_helpers", 0, 6),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[(2, 0x7f)], &b4),
            enc_body(&[(2, 0x7f)], &b5),
            enc_body(&[(1, 0x7f)], &b6),
        ]),
    ]);

    let calls = vec![
        c("mv24", ArgSpec::I32(17)),
        c("mv24", ArgSpec::I32(-42)),
        c("v128_10", ArgSpec::I32(0x1234_5678)),
        c("cfg_mv", ArgSpec::I32(8)),
        c("live_xmm_helpers", ArgSpec::F64(123.75f64.to_bits())),
    ];
    assert_oracle_matrix("mv_v128_cfg", &wasm, &calls, &[], &[(0, 64), (128, 32)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_standalone_x64_cli_parse_u64_rejects_invalid_and_overflow() {
    use std::os::unix::fs::PermissionsExt as _;
    let wasm = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]),
        export_sec(&[("_start", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let opts = X64CompileOptions {
        target: super::module::X64Target::StandaloneExec,
        ..Default::default()
    };
    let elf = compile_wasm_to_x64_so(&wasm, &opts).expect("compile standalone x64");
    let bin_path = std::env::temp_dir().join(format!(
        "wtime-x64-cli-hardening-{}.bin",
        std::process::id()
    ));
    std::fs::write(&bin_path, &elf).unwrap();
    std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o700)).unwrap();

    let run_bin = |args: &[&str]| -> std::process::Output {
        for _ in 0..20 {
            match std::process::Command::new(&bin_path).args(args).output() {
                Ok(out) => return out,
                Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) => panic!("spawning {} failed: {err}", bin_path.display()),
            }
        }
        std::process::Command::new(&bin_path)
            .args(args)
            .output()
            .unwrap()
    };

    // Valid flags must exit 0.
    let ok_st = run_bin(&[
        "--memory-limit-pages",
        "64",
        "--output-limit",
        "18446744073709551615",
    ])
    .status;
    assert!(
        ok_st.success(),
        "valid numeric flags should succeed: {ok_st}"
    );

    // Empty, non-numeric, trailing-garbage, and u64-overflowing values must fail closed.
    for args in [
        &["--memory-limit-pages", ""][..],
        &["--memory-limit-pages", "abc"][..],
        &["--memory-limit-pages", "12abc"][..],
        &["--memory-limit-pages", "-1"][..],
        &["--memory-limit-pages", "18446744073709551616"][..],
        &["--memory-limit-pages", "99999999999999999999"][..],
        &["--output-limit", ""][..],
        &["--output-limit", "xyz"][..],
        &["--output-limit", "100x"][..],
        &["--output-limit", "18446744073709551616"][..],
    ] {
        let out = run_bin(args);
        assert!(
            !out.status.success(),
            "malformed standalone flag {args:?} must fail closed"
        );
    }
    let _ = std::fs::remove_file(&bin_path);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_bound_host_views() {
    // The interpreter has no cdylib binding ABI. Give its two corresponding Wasm
    // memories one page each, with the same initial bytes and bounds as the views.
    let build = |view_min| {
        let mut simd = vec![0x20, 0];
        push_simd_op(&mut simd, 0xfd00); // v128.load (RO)
        simd.extend([0x40, 1, 0]);
        push_simd_op(&mut simd, 0xfd16); // i8x16.extract_lane_u
        simd.push(15);
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0; 10]),
            section(5, &[3, 1, 1, 1, 1, view_min, 1, 1, view_min, 1]),
            export_sec(&[
                ("wtime:memory", 2, 0),
                ("squid:host_ro", 2, 1),
                ("squid:host_rw", 2, 2),
                ("match", 0, 0),
                ("simd", 0, 1),
                ("copy", 0, 2),
                ("fill", 0, 3),
                ("snapshot", 0, 4),
                ("scalar", 0, 5),
                ("overlap", 0, 6),
                ("scan", 0, 7),
                ("word", 0, 8),
                ("wide_offset", 0, 9),
            ]),
            code_sec(&[
                // A mismatch avoids a second load that would trap at the end of the view.
                enc_body(
                    &[],
                    &[
                        0x20, 0, 0x2d, 0x40, 1, 0, 0x41, 19, 0x46, 0x04, 0x7f, 0x20, 0, 0x2d, 0x40,
                        1, 1, 0x41, 32, 0x46, 0x05, 0x41, 0, 0x0b, 0x04, 0x7f, 0x41, 11, 0x05,
                        0x41, 22, 0x0b,
                    ],
                ),
                enc_body(&[], &simd),
                // RO[0..len] -> RW[4..4+len].
                enc_body(&[], &[0x41, 4, 0x41, 0, 0x20, 0, 0xfc, 10, 2, 1, 0x20, 0]),
                enc_body(&[], &[0x20, 0, 0x41, 35, 0x41, 8, 0xfc, 11, 2, 0x20, 0]),
                // RW[0..32] -> guest[arg..arg+32]. Check post-trap writes and bytes.
                enc_body(&[], &[0x20, 0, 0x41, 0, 0x41, 32, 0xfc, 10, 0, 2, 0x20, 0]),
                enc_body(
                    &[],
                    &[
                        0x20, 0, 0x41, 42, 0x36, 0x42, 2, 0, 0x20, 0, 0x28, 0x42, 2, 0,
                    ],
                ),
                enc_body(&[], &[0x41, 5, 0x41, 4, 0x20, 0, 0xfc, 10, 2, 2, 0x20, 0]),
                // Two RO loads per iteration. The second uses a nonzero offset.
                enc_body(
                    &[(2, 0x7f)],
                    &[
                        0x41, 4, 0x21, 1, 0x03, 0x40, 0x20, 2, 0x20, 0, 0x2d, 0x40, 1, 0, 0x6a,
                        0x20, 0, 0x2d, 0x40, 1, 1, 0x73, 0x21, 2, 0x20, 0, 0x41, 1, 0x6a, 0x21, 0,
                        0x20, 1, 0x41, 1, 0x6b, 0x22, 1, 0x0d, 0, 0x0b, 0x20, 2,
                    ],
                ),
                enc_body(&[], &[0x20, 0, 0x2f, 0x40, 1, 3]),
                enc_body(&[], &[0x20, 0, 0x2d, 0x40, 1, 0xff, 0xff, 0xff, 0xff, 0x0f]),
            ]),
        ])
    };
    let calls = [
        ("match", 0),
        ("match", 65535),
        ("match", 65536),
        ("scan", 0),
        ("scan", 65531),
        ("scan", 65532),
        ("word", 65531),
        ("word", 65532),
        ("wide_offset", 1),
        ("simd", 65520),
        ("simd", 65521),
        ("copy", 16),
        ("overlap", 15),
        ("snapshot", 0),
        ("copy", 65533),
        ("fill", 65533),
        ("scalar", 65533),
        ("snapshot", 32),
        ("fill", 9),
        ("scalar", 21),
        ("snapshot", 64),
    ]
    .map(|(name, arg)| c(name, ArgSpec::I32(arg)));
    assert_oracle_matrix_with_options(
        "host_views",
        &build(0),
        &calls,
        &[],
        &[(0, 96)],
        Default::default(),
        Some(&build(1)),
    );
}

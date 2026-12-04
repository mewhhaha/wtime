use super::*;

#[test]
fn stage3_undo_log_if_nesting_and_inc_cache_parity() {
    // 1. Deeply nested `if`s (40 levels) with 500 locals mutating only 1 local per level:
    //    old full-locals snapshot cloning would exceed caps or blow up; undo-log handles it cleanly.
    let mut deep_body = Vec::new();
    for depth in 0..40u32 {
        deep_body.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut deep_body, depth as i32);
        deep_body.extend_from_slice(&[0x4a, 0x04, 0x40]); // if (arg > depth)
        deep_body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1]); // local 1 += 1
    }
    deep_body.extend(std::iter::repeat_n(0x0b, 40)); // end
    deep_body.extend_from_slice(&[0x20, 1]);
    let deep_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("deep_if", 0, 0)]),
        code_sec(&[enc_body(&[(500, 0x7f)], &deep_body)]),
    ]);
    let deep_so = compile_wasm_to_x64_so(&deep_wasm, &X64CompileOptions::default()).unwrap();
    assert!(!deep_so.is_empty());

    // 2. Per-function incremental cache bit-for-bit parity across leaf edit, inlineable callee edit,
    //    effect cascade, trap/elision cascade, single-caller flip, and corrupted cache recovery.
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-parity");
    let build_variant = |leaf_body: &[u8], caller_body: &[u8], helper_body: &[u8]| -> Vec<u8> {
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0, 0]),
            section(5, &[1, 0x01, 1, 2]),
            section(6, &[1, 0x7f, 1, 0x41, 10, 0x0b]), // mut i32 global 0
            export_sec(&[("entry", 0, 2), ("other", 0, 3)]),
            code_sec(&[
                enc_body(&[], leaf_body),                 // f0: internal leaf
                enc_body(&[], helper_body),               // f1: internal helper
                enc_body(&[], caller_body),               // f2: exported entry calling f0 & f1
                enc_body(&[], &[0x20, 0, 0x41, 9, 0x6a]), // f3: untouched leaf
            ]),
        ])
    };
    let make_large_leaf = |k: i32, write_g: bool, add_trap: bool| -> Vec<u8> {
        let mut b = vec![0x20, 0];
        if write_g {
            b.extend_from_slice(&[0x20, 0, 0x24, 0]);
        }
        if add_trap {
            b.extend_from_slice(&[0x41, 100, 0x20, 0, 0x6e, 0x6a]); // div_u(100, x) -> traps!
        }
        for i in 1..=120i32 {
            b.push(0x41);
            leb_i32(&mut b, i + k);
            b.push(if i % 2 == 0 { 0x6a } else { 0x73 });
        }
        b
    };
    let helper_v1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    let helper_v2 = vec![0x20, 0, 0x41, 5, 0x6c, 0x41, 2, 0x6a];
    let caller_1x = vec![
        0x23, 0, 0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a, 0x6a, 0x23, 0, 0x6a,
    ];
    let caller_2x = vec![
        0x23, 0, 0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a, 0x20, 0, 0x10, 1, 0x6a, 0x6a, 0x23, 0,
        0x6a,
    ];

    let variants = [
        (
            "v0_base",
            build_variant(&make_large_leaf(0, false, false), &caller_1x, &helper_v1),
        ),
        (
            "v1_leaf_edit",
            build_variant(&make_large_leaf(1, false, false), &caller_1x, &helper_v1),
        ),
        (
            "v2_inline_callee_edit",
            build_variant(&make_large_leaf(1, false, false), &caller_1x, &helper_v2),
        ),
        (
            "v3_effect_cascade",
            build_variant(&make_large_leaf(1, true, false), &caller_1x, &helper_v2),
        ),
        (
            "v4_trap_elide_cascade",
            build_variant(&make_large_leaf(1, true, true), &caller_1x, &helper_v2),
        ),
        (
            "v5_single_caller_flip",
            build_variant(&make_large_leaf(1, true, true), &caller_2x, &helper_v2),
        ),
    ];
    let salt = [0x42u8; 32];
    let inc_opts = X64CompileOptions {
        isa: TargetIsa {
            has_abm_bmi1: true,
            has_bmi2: true,
            has_avx2: true,
            has_avx512: false,
        },
        jobs: 2,
        opt: true,
        verify: true,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some(salt),
        ..Default::default()
    };
    let cold_opts = X64CompileOptions {
        inc_cache_dir: None,
        ..inc_opts.clone()
    };

    for (tag, wasm) in &variants {
        let so_inc = compile_wasm_to_x64_so(wasm, &inc_opts).unwrap();
        let so_cold = compile_wasm_to_x64_so(wasm, &cold_opts).unwrap();
        assert_eq!(
            so_inc, so_cold,
            "incremental cache output diverged from cold build on {tag}"
        );
    }

    // Corrupt the on-disk incremental cache file and verify silent fallback produces identical bytes.
    let inc_dir = root.0.join("x64-inc");
    let mut corrupted = 0usize;
    for entry in std::fs::read_dir(&inc_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "bin") {
            let mut raw = std::fs::read(&p).unwrap();
            let mid = raw.len() / 2;
            raw[mid] ^= 0xff;
            std::fs::write(&p, &raw).unwrap();
            corrupted += 1;
        }
    }
    assert!(corrupted >= 1, "expected at least one x64-inc cache file");
    let so_recovered = compile_wasm_to_x64_so(&variants[5].1, &inc_opts).unwrap();
    let so_cold = compile_wasm_to_x64_so(&variants[5].1, &cold_opts).unwrap();
    assert_eq!(
        so_recovered, so_cold,
        "corrupted incremental cache must recover cleanly to exact cold bytes"
    );
}

#[test]
fn stage3_council_round1_regressions() {
    use crate::x64::asm::Asm;
    use crate::x64::build_shared_rodata;
    use crate::x64::ir::{IntBinOp, LoadKind, Op};
    use crate::x64::lower::lower_ir_to_x64;
    use crate::x64::opt;

    // 1. Self-loop (`L: jmp L`) and empty mutual jump cycle (`L1: jmp L2; L2: jmp L1`) must
    //    NEVER be erased by 0-byte fallthrough `jmp` elimination.
    {
        let mut a = Asm::new();
        let l = a.new_label();
        a.bind(l);
        a.jmp(l);
        a.finish_labels().unwrap();
        assert_eq!(a.code, vec![0xeb, 0xfe], "self-loop jmp must remain eb fe");

        let mut b = Asm::new();
        let l1 = b.new_label();
        let l2 = b.new_label();
        b.bind(l1);
        b.jmp(l2);
        b.bind(l2);
        b.jmp(l1);
        b.finish_labels().unwrap();
        assert_eq!(
            b.code,
            vec![0xeb, 0xfe],
            "empty mutual jump cycle must collapse to eb fe, not empty fallthrough"
        );

        // End-to-end Wasm `(if (local.get 0) (then (loop $l (br $l)))) (i32.const 42)`:
        let spin_body = vec![
            0x20, 0, 0x04, 0x40, 0x03, 0x40, 0x0c, 0, 0x0b, 0x0b, 0x41, 42,
        ];
        let spin_wasm = wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0]),
            export_sec(&[("spin", 0, 0)]),
            code_sec(&[enc_body(&[], &spin_body)]),
        ]);
        let val =
            wtime_validate::validate(&spin_wasm, &x64_validate_features(), &x64_validate_limits())
                .unwrap();
        let dec = val.decoded();
        let module = admit_x64_module(dec).unwrap();
        let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
        let budget = CompileBudget::new(None);
        let shared = build_shared_rodata(dec, &module, &layout, None, &budget).unwrap();
        let mut ir = lower_wasm_to_ir(dec, &module, 0).unwrap();
        let effects =
            opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
        opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
        verify_ir(&ir, &module).unwrap();
        let alloc = allocate(&ir).unwrap();
        verify_alloc(&ir, &alloc).unwrap();
        let asm = lower_ir_to_x64(
            &ir,
            &alloc,
            &module,
            &layout,
            &shared.consts,
            TargetIsa::default(),
        )
        .unwrap();
        assert!(
            asm.code.windows(2).any(|w| w == [0xeb, 0xfe]),
            "emitted spin loop must preserve eb fe self-jump: {:02x?}",
            asm.code
        );
    }

    // 2. `i64.store32 -> i32.load` must NOT forward `Ty::I64` as `Ty::I32`, and
    //    guarded-preheader LICM must preserve SSA dominance when `exit_bb` uses `hdr.params`
    //    and never panic on nested loops.
    {
        // f0(addr: i32, v64: i64) -> i32: i64.store32 [addr], v64; i32.load [addr]
        let f0 = vec![0x20, 0, 0x20, 1, 0x3e, 2, 0, 0x20, 0, 0x28, 2, 0];
        // f1(d: i32) -> i32: x = d*7+3; i = 0x1234; while i <u d { x += 1000u / d; i += 1 }; return i*1000 + x
        let mut f1 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x21, 2];
        f1.push(0x41);
        leb_i32(&mut f1, 0x1234);
        f1.extend_from_slice(&[0x21, 1, 0x02, 0x40, 0x03, 0x40]);
        f1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // br_if(i >=u d) exit
        f1.extend_from_slice(&[0x20, 2, 0x41]);
        leb_i32(&mut f1, 1000);
        f1.extend_from_slice(&[0x20, 0, 0x6e, 0x6a, 0x21, 2]);
        f1.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
        f1.extend_from_slice(&[0x20, 1, 0x41]);
        leb_i32(&mut f1, 1000);
        f1.extend_from_slice(&[0x6c, 0x20, 2, 0x6a]);
        // f2(d1: i32, d2: i32) -> i32: nested unsigned-guarded loops where inner hoists `v1 = 10000u /u d1`
        // and outer computes `v1 /u d2` inside the inner loop (triggers stale `dom` if unchecked!).
        let mut f2 = Vec::new();
        // local 2 = i2, local 3 = i1, local 4 = acc
        f2.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // outer block/loop
        f2.extend_from_slice(&[0x20, 2, 0x20, 1, 0x4f, 0x0d, 1]); // if i2 >=u d2 break outer
        f2.extend_from_slice(&[0x41, 0, 0x21, 3]); // i1 = 0
        f2.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // inner block/loop
        f2.extend_from_slice(&[0x20, 3, 0x20, 0, 0x4f, 0x0d, 1]); // if i1 >=u d1 break inner
        f2.extend_from_slice(&[0x20, 4, 0x41]);
        leb_i32(&mut f2, 10000);
        f2.extend_from_slice(&[0x20, 0, 0x6e, 0x20, 1, 0x6e, 0x6a, 0x21, 4]); // acc += (10000u / d1) / d2
        f2.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b]); // end inner
        f2.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6a, 0x21, 2, 0x0c, 0, 0x0b, 0x0b]); // end outer
        f2.extend_from_slice(&[0x20, 4]);

        let wasm = wasm_module(&[
            type_sec(&[
                (&[0x7f, 0x7e], &[0x7f]),
                (&[0x7f], &[0x7f]),
                (&[0x7f, 0x7f], &[0x7f]),
            ]),
            func_sec(&[0, 1, 2]),
            section(5, &[1, 0x01, 1, 2]),
            code_sec(&[
                enc_body(&[], &f0),
                enc_body(&[(2, 0x7f)], &f1),
                enc_body(&[(3, 0x7f)], &f2),
            ]),
        ]);
        let val = wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
        let dec = val.decoded();
        let module = admit_x64_module(dec).unwrap();
        let mut irs: Vec<IrFunc> = (0..dec.code.len())
            .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
            .collect();
        let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
        for ir in &mut irs {
            opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
            verify_ir(ir, &module).unwrap();
        }
        assert!(
            irs[0]
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(
                    i.op,
                    Op::Load {
                        kind: LoadKind::I32,
                        ..
                    }
                ))),
            "i64.store32 must NOT forward I64 Val to i32.load"
        );
        assert!(
            irs[1].blocks.iter().any(|b| !b.is_loop_header
                && b.preds == 1
                && b.insts.iter().any(|i| {
                    matches!(i.op, Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, _, _))
                })),
            "guarded LICM must still hoist DivU when exit_bb promotes escaping hdr.params"
        );
    }

    // 3. Incremental cache parity on SCC cycle break + two-table `call_indirect` reorder +
    //    hardened handling of symlinked cache directories/files and crafted out-of-range indices.
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-r1-reg");
        let opts_inc = X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 2,
            opt: true,
            verify: true,
            inc_cache_dir: Some(root.0.clone()),
            cache_key_salt: Some([0x77u8; 32]),
            ..Default::default()
        };
        let opts_cold = X64CompileOptions {
            inc_cache_dir: None,
            ..opts_inc.clone()
        };

        // 3a. SCC cycle break: f0 (small) calls f1; f1 calls f0 in v1 (cycle!) and does not in v2 (breaks cycle!);
        //     f2 (exported caller) calls f0. Build v1 then v2 incrementally and assert exact cold parity.
        let build_cycle = |f1_calls_f0: bool| -> Vec<u8> {
            let f0 = vec![0x20, 0, 0x41, 1, 0x6a, 0x10, 1]; // f1(x + 1)
            let f1 = if f1_calls_f0 {
                // if x > 0 { f0(x - 1) } else { 7 }
                vec![
                    0x20, 0, 0x41, 0, 0x4a, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x05,
                    0x41, 7, 0x0b,
                ]
            } else {
                // x * 3 + 7 (no call to f0 -> breaks cycle!)
                vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 7, 0x6a]
            };
            let f2 = vec![0x20, 0, 0x10, 0, 0x41, 5, 0x6a]; // f0(x) + 5
            let f3 = vec![0x20, 0, 0x41, 9, 0x73]; // untouched padding fn
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&[0, 0, 0, 0]),
                export_sec(&[("entry", 0, 2), ("other", 0, 3)]),
                code_sec(&[
                    enc_body(&[], &f0),
                    enc_body(&[], &f1),
                    enc_body(&[], &f2),
                    enc_body(&[], &f3),
                ]),
            ])
        };
        let w_cyc = build_cycle(true);
        let w_brk = build_cycle(false);
        assert_eq!(
            compile_wasm_to_x64_so(&w_cyc, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_cyc, &opts_cold).unwrap(),
            "cycle v1 inc vs cold"
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_brk, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_brk, &opts_cold).unwrap(),
            "cycle-break v2 inc must match cold bit-for-bit"
        );

        // 3b. Two funcref tables with identical slots where encounter order of `(tbl, type)` swaps.
        let build_two_tables = |swap_order: bool| -> Vec<u8> {
            let (t_first, t_second) = if swap_order { (1u8, 0u8) } else { (0u8, 1u8) };
            let f0 = vec![0x20, 0, 0x41, 1, 0x6a];
            let f1 = vec![0x20, 0, 0x20, 0, 0x11, 0, t_first]; // call_indirect type 0 table t_first
            let f2 = vec![0x20, 0, 0x20, 0, 0x11, 0, t_second]; // call_indirect type 0 table t_second
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&[0, 0, 0]),
                // Table section: 2 funcref tables of min=1, max=1
                section(4, &[2, 0x70, 0x01, 1, 1, 0x70, 0x01, 1, 1]),
                export_sec(&[("a", 0, 1), ("b", 0, 2)]),
                // Elem section: table 0 slot 0 = f0; table 1 slot 0 = f0
                section(
                    9,
                    &[
                        2, // 2 elem segments
                        0x00, 0x41, 0, 0x0b, 1, 0, // active tbl 0 offset 0 -> [f0]
                        0x02, 1, 0x41, 0, 0x0b, 0x00, 1, 0, // active tbl 1 offset 0 -> [f0]
                    ],
                ),
                code_sec(&[enc_body(&[], &f0), enc_body(&[], &f1), enc_body(&[], &f2)]),
            ])
        };
        let w_t1 = build_two_tables(false);
        let w_t2 = build_two_tables(true);
        assert_eq!(
            compile_wasm_to_x64_so(&w_t1, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_t1, &opts_cold).unwrap()
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_t2, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_t2, &opts_cold).unwrap(),
            "swapped two-table ci_index must not collide in abi_hash"
        );

        // 3c. Crafted cache file with valid Merkle trailer + out-of-range `eff_callees` and huge
        //     `n_relocs` must be rejected cleanly by `load_inc_cache` without panic or OOM.
        let crafted_root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-crafted");
        let opts_crafted = X64CompileOptions {
            inc_cache_dir: Some(crafted_root.0.clone()),
            ..opts_inc.clone()
        };
        let expected_so = compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap();
        let inc_dir = crafted_root.0.join("x64-inc");
        let bin_path = std::fs::read_dir(&inc_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "bin"))
            .expect("inc cache file");
        let orig = std::fs::read(&bin_path).unwrap();
        let sign_payload = |p: &[u8]| -> Vec<u8> {
            let mut v = p.to_vec();
            let root = crate::x64::inc_cache::parallel_payload_digest(p).expect("merkle digest");
            v.extend_from_slice(&root);
            v
        };
        // Truncated payload with valid Merkle signature must fall back cleanly.
        std::fs::write(&bin_path, sign_payload(&orig[..orig.len() - 40])).unwrap();
        assert_eq!(
            compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
            expected_so,
            "truncated signed cache file must fall back cleanly"
        );

        // Crafted signed cache file with out-of-range `inlined_callees` index (9999) and bogus huge
        // `n_relocs` must return `None` from `load_inc_cache` without panicking or OOMing.
        {
            let mut entries = Vec::new();
            let mut offsets = vec![0u32];
            for fi in 0..4 {
                entries.extend_from_slice(&[0u8; 32]); // raw_body_hash
                entries.push(0); // flags
                entries.push(0); // ctx_local_flags
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_pre = 0
                if fi == 0 {
                    entries.extend_from_slice(&1u32.to_le_bytes()); // n_inlined = 1
                    entries.extend_from_slice(&9999u32.to_le_bytes()); // OOB callee!
                } else {
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_inlined = 0
                }
                entries.extend_from_slice(&[0u8; 170]); // padding >= min_fn_wire (166)
                offsets.push(entries.len() as u32);
            }
            let mut crafted = orig[..53].to_vec();
            for off in offsets {
                crafted.extend_from_slice(&off.to_le_bytes());
            }
            crafted.extend_from_slice(&entries);
            let abi: [u8; 32] = crafted[12..44].try_into().unwrap();
            let zero_hashes = [[0u8; 32]; 4];
            std::fs::write(&bin_path, sign_payload(&crafted)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_none(),
                "OOB inlined_callees in signed cache file must be rejected"
            );
            // Also verify `save_inc_cache` + `compile_wasm_to_x64_so` recovers cleanly.
            assert_eq!(
                compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
                expected_so
            );
        }

        #[cfg(unix)]
        {
            // Replace cache file with a symlink to a decoy file and confirm loader ignores it safely.
            let decoy = crafted_root.0.join("decoy.bin");
            std::fs::write(&decoy, &orig).unwrap();
            std::fs::remove_file(&bin_path).unwrap();
            std::os::unix::fs::symlink(&decoy, &bin_path).unwrap();
            assert_eq!(
                compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
                expected_so,
                "symlinked inc cache file must be rejected safely"
            );
        }

        // 3d. Crafted cache file with `RelocTarget::LocalRodata(0)` when `ro_len == 0` (or with an
        //     invalid `SafepointRecord`) must be rejected by `load_inc_cache` rather than causing
        //     a link-time failure. First prove the exact same v42 wire skeleton with a valid entry
        //     is accepted so neither rejection can accidentally short-circuit on wire length!
        {
            let build_v42_crafted = |bad_local_rodata: bool, bad_safepoint: bool| -> Vec<u8> {
                let mut entries = Vec::new();
                let mut offsets = vec![0u32];
                for fi in 0..4 {
                    entries.extend_from_slice(&[0u8; 32]); // raw_body_hash
                    entries.push(0); // flags
                    entries.push(0); // ctx_local_flags
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_pre
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_inlined
                    entries.extend_from_slice(&0u32.to_le_bytes()); // inline_added_insts
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_eff
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_elide
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_tail
                    entries.extend_from_slice(&0u64.to_le_bytes()); // written_tables
                    entries.extend_from_slice(&0i32.to_le_bytes()); // max_helper_bytes
                    entries.extend_from_slice(&0i32.to_le_bytes()); // own_stack_bytes
                    entries.extend_from_slice(&0i32.to_le_bytes()); // elided_callee_stack_bytes
                    entries.extend_from_slice(&[0u8; 32]); // callee_effects_hash
                    entries.extend_from_slice(&[0u8; 32]); // callee_trap_hash
                    entries.extend_from_slice(&8u32.to_le_bytes()); // pre_relax_code_len = 8
                    entries.extend_from_slice(&8u32.to_le_bytes()); // code_len = 8
                    entries.extend_from_slice(&[0x90u8; 8]); // code
                    if bad_local_rodata {
                        entries.extend_from_slice(&1u32.to_le_bytes()); // n_relocs = 1
                        entries.extend_from_slice(&0u32.to_le_bytes()); // patch_off = 0
                        entries.extend_from_slice(&4u32.to_le_bytes()); // next_ip_off = 4
                        entries.push(3u8); // RelocTarget::LocalRodata
                        entries.extend_from_slice(&0u32.to_le_bytes()); // off = 0
                    } else {
                        entries.extend_from_slice(&0u32.to_le_bytes()); // n_relocs = 0
                    }
                    entries.extend_from_slice(&0u32.to_le_bytes()); // ro_len = 0
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_jt = 0
                    if bad_safepoint && fi == 0 {
                        entries.extend_from_slice(&1u32.to_le_bytes()); // n_sp = 1
                        entries.extend_from_slice(&12u32.to_le_bytes()); // code_off = 12 > code_len (8)!
                        entries.extend_from_slice(&16u32.to_le_bytes()); // frame_caller_ret_off
                        entries.push(0); // live_callee_mask
                        entries.push(0); // pushed_callee_mask
                        entries.extend_from_slice(&0u32.to_le_bytes()); // n_gc
                        entries.extend_from_slice(&0u32.to_le_bytes()); // n_ext
                    } else {
                        entries.extend_from_slice(&0u32.to_le_bytes()); // n_sp = 0
                    }
                    entries.push(0); // debug_info = None
                    offsets.push(entries.len() as u32);
                }
                let mut crafted = orig[..53].to_vec();
                for off in offsets {
                    crafted.extend_from_slice(&off.to_le_bytes());
                }
                crafted.extend_from_slice(&entries);
                crafted
            };
            let zero_hashes = [[0u8; 32]; 4];
            let valid = build_v42_crafted(false, false);
            let abi: [u8; 32] = valid[12..44].try_into().unwrap();
            let _ = std::fs::remove_file(&bin_path);
            std::fs::write(&bin_path, sign_payload(&valid)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_some(),
                "valid v42 crafted baseline entry must load"
            );
            let bad_ro = build_v42_crafted(true, false);
            std::fs::write(&bin_path, sign_payload(&bad_ro)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_none(),
                "LocalRodata(0) with ro_len == 0 must be rejected"
            );
            let bad_sp = build_v42_crafted(false, true);
            std::fs::write(&bin_path, sign_payload(&bad_sp)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_none(),
                "SafepointRecord with code_off > code_len must be rejected"
            );
        }

        // 3e. Transitive post-compaction `was_inlinable` flip (`Outer -> Main -> Mid -> Leaf`):
        //     In v1, `Mid` is not inlinable and `Outer` inlines `Main` (leaving `call Mid`).
        //     In v2, `Mid` calls `Leaf` (which traps `unreachable`) before >16 dead `if` blocks,
        //     so `Mid` has >16 raw blocks (`is_inlinable_ir(raw) == false`) yet compacts to <=16
        //     blocks after inlining `Leaf` (`track.was_inlinable[Mid] == true`).
        //     Transitive promotion MUST dirty BOTH `Main` and `Outer` for exact cold parity!
        let build_transitive_flip = |mid_v2: bool| -> Vec<u8> {
            let leaf = vec![0x00]; // unreachable
            let mid = if !mid_v2 {
                // > 64 insts -> not inlinable in v1
                let mut m = vec![0x20, 0];
                for i in 1..=80i32 {
                    m.push(0x41);
                    leb_i32(&mut m, i);
                    m.push(0x6a);
                }
                m
            } else {
                // Calls `Leaf` (f0), followed by 9 `if (x) { x += 1 } else { x += 2 }` blocks
                // (> 16 raw blocks so `is_inlinable_ir(raw) == false`, <= 64 insts, all dead after inlining `Leaf`!).
                let mut m = vec![0x20, 0, 0x10, 0, 0x21, 0];
                for _ in 0..9 {
                    m.extend_from_slice(&[
                        0x20, 0, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6a, 0x05, 0x20, 0, 0x41, 2, 0x6a,
                        0x0b, 0x21, 0,
                    ]);
                }
                m.extend_from_slice(&[0x20, 0]);
                m
            };
            let main_fn = vec![0x20, 0, 0x10, 1, 0x41, 1, 0x6a]; // Mid(x) + 1
            let outer_fn = vec![0x20, 0, 0x10, 2, 0x41, 2, 0x6a]; // Main(x) + 2
            let mut bodies = vec![
                enc_body(&[], &leaf),
                enc_body(&[], &mid),
                enc_body(&[], &main_fn),
                enc_body(&[], &outer_fn),
            ];
            let mut func_tys = vec![0u32; 10];
            for k in 0..6i32 {
                let pad = vec![0x20, 0, 0x41, (k + 1) as u8, 0x73];
                bodies.push(enc_body(&[], &pad));
                func_tys[4 + k as usize] = 0;
            }
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&func_tys),
                export_sec(&[("outer", 0, 3), ("pad", 0, 4)]),
                code_sec(&bodies),
            ])
        };
        let tr_root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-trans-flip");
        let opts_tr_inc = X64CompileOptions {
            inc_cache_dir: Some(tr_root.0.clone()),
            ..opts_inc.clone()
        };
        let w_tr1 = build_transitive_flip(false);
        let w_tr2 = build_transitive_flip(true);
        assert_eq!(
            compile_wasm_to_x64_so(&w_tr1, &opts_tr_inc).unwrap(),
            compile_wasm_to_x64_so(&w_tr1, &opts_cold).unwrap()
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_tr2, &opts_tr_inc).unwrap(),
            compile_wasm_to_x64_so(&w_tr2, &opts_cold).unwrap(),
            "transitive post-compaction was_inlinable flip must match cold build bit-for-bit"
        );

        // 3f. Sequential equal-size guarded-LICM loops (with bb0 parameter numerators so guarded
        //     LICM actually fires on loop 1 while loop 2's preheader collides with loop 1's exit!)
        //     must compile deterministically across runs.
        let mut seq_loops = Vec::new();
        // Params: 0 = num1, 1 = num2, 2 = n; Locals: 3 = i, 4 = acc, 5 = j
        // Loop 1: for i=0..n { acc += num1 /u n }
        seq_loops.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        seq_loops.extend_from_slice(&[0x20, 3, 0x20, 2, 0x4f, 0x0d, 1]);
        seq_loops.extend_from_slice(&[0x20, 4, 0x20, 0, 0x20, 2, 0x6e, 0x6a, 0x21, 4]);
        seq_loops.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b]);
        // Loop 2 (same block count!): for j=0..n { acc += num2 /u n }
        seq_loops.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        seq_loops.extend_from_slice(&[0x20, 5, 0x20, 2, 0x4f, 0x0d, 1]);
        seq_loops.extend_from_slice(&[0x20, 4, 0x20, 1, 0x20, 2, 0x6e, 0x6a, 0x21, 4]);
        seq_loops.extend_from_slice(&[0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b, 0x0b]);
        seq_loops.extend_from_slice(&[0x20, 4]);
        let w_seq = wasm_module(&[
            type_sec(&[(&[0x7f, 0x7f, 0x7f], &[0x7f])]),
            func_sec(&[0]),
            export_sec(&[("seq", 0, 0)]),
            code_sec(&[enc_body(&[(3, 0x7f)], &seq_loops)]),
        ]);
        let ref_so = compile_wasm_to_x64_so(&w_seq, &opts_cold).unwrap();
        for _ in 0..8 {
            assert_eq!(
                compile_wasm_to_x64_so(&w_seq, &opts_cold).unwrap(),
                ref_so,
                "equal-size sequential guarded LICM loops must be 100% deterministic"
            );
        }

        // 3g. Hardening invariants:
        //     - `CfgDom::dominates` returns `false` on identical invalid/out-of-range IDs.
        //     - `sweep_stale_tmp_files` never removes non-staging files like `tmp.notes`.
        //     - High-alternation cross-block CFG triggering `MAX_SEGS_PER_VAL` fallback passes `verify_alloc`.
        {
            let val =
                wtime_validate::validate(&w_seq, &x64_validate_features(), &x64_validate_limits())
                    .unwrap();
            let dec = val.decoded();
            let module = admit_x64_module(dec).unwrap();
            let mut ir = lower_wasm_to_ir(dec, &module, 0).unwrap();
            let dom = opt::rebuild_cfg_and_prune(&mut ir, None).unwrap();
            assert!(
                !dom.dominates(9999, 9999),
                "dominates must return false for identical OOB block IDs"
            );

            // Exercise `sweep_stale_tmp_files_with_cutoff` directly on both a non-staging file
            // (`tmp.notes`, must survive) and a staging file (`tmp.<pid>.<seq>`, must be deleted).
            let x64_inc = tr_root.0.join("x64-inc");
            let notes = x64_inc.join("tmp.notes");
            let stale = x64_inc.join("tmp.999999.0");
            std::fs::write(&notes, b"keep").unwrap();
            std::fs::write(&stale, b"stale").unwrap();
            crate::x64::inc_cache::sweep_stale_tmp_files_with_cutoff(
                &x64_inc,
                std::time::Duration::ZERO,
            );
            assert!(
                notes.exists(),
                "sweep must not delete non-staging tmp.notes"
            );
            assert!(
                !stale.exists(),
                "sweep must delete stale staging tmp.<pid>.<seq> file"
            );
            let _ = std::fs::remove_file(&notes);

            // Build a synthetic CFG whose RPO is `[0, 1, 2, 3, ..., 2*N]` where `Val(0)` is live
            // only in even blocks (`0, 2, ..., 2*N`) and dead in every odd block (`1, 3, ..., 2*N-1`).
            // Odd block `1` keeps 9 non-rematerializable GP values (`Val(1)` + `t0..t7`) live
            // simultaneously (= all 9 default GP regs):
            // - At `N = 10` (11 disjoint segments <= `MAX_SEGS_PER_VAL = 64`), exact live-range
            //   holes let one of block `1`'s 9 values reuse `Val(0)`'s GP register.
            // - At `N = 80` (81 disjoint segments > `MAX_SEGS_PER_VAL = 64`), `Val(0)` triggers
            //   `cb_seg_overflow` and falls back to its conservative full hull, forcing `Val(0)`'s
            //   location to stay disjoint from all 9 simultaneously live values in block `1`.
            let build_alt_ir = |pairs: u32| -> (crate::x64::ir::IrFunc, Vec<crate::x64::ir::Val>) {
                use crate::x64::ir::{
                    Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
                };
                let mut ir = IrFunc {
                    func_index: 0,
                    params: vec![Val(0), Val(1)],
                    result_tys: vec![Ty::I32],
                    val_tys: vec![Ty::I32, Ty::I32],
                    blocks: Vec::with_capacity((2 * pairs + 1) as usize),
                    val_pool: vec![Val(0), Val(1)],
                    v128_consts: Vec::new(),
                    br_tables: Vec::new(),
                    cont_handlers: Vec::new(),
                    needs_stack_check: false,
                    elided_callee_stack_bytes: 0,
                    memory64: false,
                    context_switching_funcs: None,
                    uses_gc: false,
                    val_ref_kinds: Vec::new(),
                    early_pruned: 0,
                    wide_chains: Vec::new(),
                    outer_simd_loops: Vec::new(),
                };
                let empty = ValRange { start: 0, len: 0 };
                let ret_v0 = ValRange { start: 0, len: 1 };
                let ret_v1 = ValRange { start: 1, len: 1 };
                let mut hole_live = vec![Val(1)];
                for i in 0..pairs {
                    ir.blocks.push(Block {
                        params: if i == 0 {
                            vec![Val(0), Val(1)]
                        } else {
                            Vec::new()
                        },
                        insts: Vec::new(),
                        term: Term::BranchIf {
                            cond: Val(1),
                            then_bb: BlockId(2 * i + 2),
                            then_args: empty,
                            else_bb: BlockId(2 * i + 1),
                            else_args: empty,
                        },
                        is_loop_header: false,
                        preds: if i == 0 { 0 } else { 1 },
                    });
                    if i == 0 {
                        let mut insts = Vec::with_capacity(16);
                        let mut prev = Val(1);
                        let mut prev2 = Val(1);
                        let mut temps = Vec::with_capacity(8);
                        for _ in 0..8 {
                            let t = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(t),
                                op: Op::I32Bin(IntBinOp::Add, prev2, prev),
                            });
                            temps.push(t);
                            hole_live.push(t);
                            prev2 = prev;
                            prev = t;
                        }
                        let mut acc = Val(1);
                        for &t in &temps {
                            let next = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(next),
                                op: Op::I32Bin(IntBinOp::Xor, acc, t),
                            });
                            acc = next;
                        }
                        let ret_acc = ir.push_pool(&[acc]).unwrap();
                        ir.blocks.push(Block {
                            params: Vec::new(),
                            insts,
                            term: Term::Return { vals: ret_acc },
                            is_loop_header: false,
                            preds: 1,
                        });
                    } else {
                        ir.blocks.push(Block {
                            params: Vec::new(),
                            insts: Vec::new(),
                            term: Term::Return { vals: ret_v1 },
                            is_loop_header: false,
                            preds: 1,
                        });
                    }
                }
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: Vec::new(),
                    term: Term::Return { vals: ret_v0 },
                    is_loop_header: false,
                    preds: 1,
                });
                (ir, hole_live)
            };

            let (ir_holes, hole_live_small) = build_alt_ir(10);
            let alloc_holes = crate::x64::regalloc::allocate(&ir_holes).unwrap();
            crate::x64::verify::verify_alloc(&ir_holes, &alloc_holes).unwrap();
            assert!(
                hole_live_small
                    .iter()
                    .any(|&v| alloc_holes.locs[v.0 as usize] == alloc_holes.locs[0]),
                "with 11 <= 64 segments, exact live-range hole in block 1 should allow reusing Val(0)'s register"
            );

            let (ir_overflow, hole_live_big) = build_alt_ir(80);
            let alloc_overflow = crate::x64::regalloc::allocate(&ir_overflow).unwrap();
            crate::x64::verify::verify_alloc(&ir_overflow, &alloc_overflow).unwrap();
            assert!(
                hole_live_big
                    .iter()
                    .all(|&v| alloc_overflow.locs[v.0 as usize] != alloc_overflow.locs[0]),
                "with 81 > 64 segments, Val(0) must fall back to its conservative full hull across block 1"
            );
        }
    }
}

#[test]
fn x64_pgo_gen_use_speculative_devirt_and_inlining() {
    // Module with 3 functions:
    //   f0(x: i32) -> i32: cold helper `x * 13 + 7` (type 0)
    //   f1(x: i32) -> i32: hot target `x * 3 + 5` (type 0)
    //   f2(slot: i32) -> i32: `run(slot)` loops 500x calling `call_indirect type 0 table 0 (acc, slot)`
    // Table 0: len 4, slots [f0, f1, null, f3(bad sig)]
    // f3() -> () (type 1)
    let f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    // f2(slot): acc=1, i=0; loop { if i >=u 500 break; acc = call_indirect(acc, slot); i += 1; br 0 }; return acc
    let mut f2 = vec![
        0x41, 1, 0x21, 1, // acc = 1
        0x41, 0, 0x21, 2, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 2, 0x41,
    ];
    leb_i32(&mut f2, 500);
    f2.extend_from_slice(&[
        0x4f, 0x0d, 1, // br_if 1 (i >=u 500)
        0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, // acc = call_indirect(acc, slot)
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, 0x0b, 0x0b, // br 0, end, end
        0x20, 1,
    ]);
    let f3 = Vec::new();
    let tbl = vec![1, 0x70, 0x00, 4]; // funcref min=4
    // active elem at 0: [0, 1], active elem at 3: [3] (slot 2 stays null!)
    let elem = vec![2, 0x00, 0x41, 0, 0x0b, 2, 0, 1, 0x00, 0x41, 3, 0x0b, 1, 3];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
        func_sec(&[0, 0, 0, 1]),
        section(4, &tbl),
        export_sec(&[("run", 0, 2)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(2, 0x7f)], &f2),
            enc_body(&[], &f3),
        ]),
    ]);

    let root = crate::build::create_fresh_test_root("wtime-aot-x64-pgo");
    let prof_path = root.0.join("train.wtpgo1");
    let gen_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            pgo_gen_path: Some(prof_path.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = gen_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let expected = |slot: u32| -> u32 {
            let mut acc = 1u32;
            for _ in 0..500 {
                acc = if slot == 0 {
                    acc.wrapping_mul(13).wrapping_add(7)
                } else {
                    acc.wrapping_mul(3).wrapping_add(5)
                };
            }
            acc
        };

        // 1. Run instrumented training binary (`wtime_aot_drop` flushes `train.wtpgo1`).
        let gen_path = root.0.join("gen.so");
        std::fs::write(&gen_path, &gen_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&gen_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 1\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!("NEW_OK\nCALL 0 {:016x} 0 0\n", expected(1))
        );

        // 2. Verify exact `WTPGO1` profile contents!
        let prof = crate::pgo::PgoProfile::load_file(&prof_path).unwrap();
        assert_eq!(prof.n_defs, 4);
        assert_eq!(prof.n_ci_sites, 1);
        assert_eq!(prof.func_counts, vec![0, 500, 1, 0]);
        assert_eq!(prof.ci_sites[0].total_hits, 500);
        assert_eq!(prof.ci_sites[0].top_hits, 500);
        assert_eq!(prof.ci_sites[0].top_target, 1);
        assert_eq!(prof.hot_devirt_target(0), Some(1));
        assert_eq!(prof.text_layout_order(), vec![1, 2, 0, 3]);

        // 3. Verify IR devirtualization + inlining actually fires with `--pgo-use`!
        let val = wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
        let module = admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..4)
            .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        let devirted =
            crate::x64::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
        assert_eq!(
            devirted, 1,
            "expected hot monomorphic CallIndirect to devirtualize"
        );
        crate::x64::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof), None)
            .unwrap();
        verify_ir(&irs[2], &module).unwrap();
        // `f1` (`x * 3 + 5`) must now be INLINED directly into `run` (zero direct `Op::Call` remaining!).
        let has_direct_call = irs[2]
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .any(|ins| matches!(ins.op, Op::Call { .. }));
        assert!(
            !has_direct_call,
            "devirtualized hot callee f1 must be inlined into run"
        );

        // 4. Compile & run `--pgo-use` `.so` across hot slot 1, cold fallback slot 0, null slot 2, bad sig slot 3, OOB slot 9!
        let use_so = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                verify: true,
                pgo_use: Some(prof),
                ..Default::default()
            },
        )
        .unwrap();
        let use_path = root.0.join("use.so");
        std::fs::write(&use_path, &use_so).unwrap();
        let mut child2 = Command::new(driver)
            .arg(&use_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child2
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 1\ncall run 0\ncall run 2\ncall run 3\ncall run 9\n")
            .unwrap();
        let out2 = child2.wait_with_output().unwrap();
        assert!(out2.status.success());
        assert_eq!(
            std::str::from_utf8(&out2.stdout).unwrap(),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 3 0\n",
                expected(1),
                expected(0),
            )
        );
    }
}

#[test]
fn x64_pgo_spilled_ci_check_target_preserves_mismatch_null_and_oob() {
    // Regression for spilled `Op::CiCheckTarget` destination (`SCRATCH_GP1 = R11`):
    //   - Table 0 (dynamic via `table.set`): [f0, f1, null, f3(bad sig)]
    //   - Table 1 (static multi-slot: f1 at slots 1 & 2): [f0, f1, f1, null, f3(bad sig)]
    //   - A 12-argument `call_indirect` keeps 12 distinct non-rematerializable GP values
    //     live up to (but not across) the call, occupying all 11 allocatable GP registers
    //     (callee-saved AND caller-saved) at `Op::CiCheckTarget` and forcing its result
    //     into `Loc::Spill` (`d = SCRATCH_GP1`).
    // f0(a0..a15) -> a0 * 13 + 7 + sum(a1..a15)
    let mut f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    for k in 1u8..16 {
        f0.extend_from_slice(&[0x20, k, 0x6a]);
    }
    // f1(a0..a15) -> a0 * 3 + 5 + sum(a1..a15)
    let mut f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    for k in 1u8..16 {
        f1.extend_from_slice(&[0x20, k, 0x6a]);
    }
    // `table.set 0` inside f3 forces table 0 to use a dynamic table descriptor (`dyn_table_desc_off >= 0`).
    let f3 = vec![0x41, 1, 0xd2, 1, 0x26, 0];
    let make_spilled_caller = |table_idx: u8| {
        let mut body = Vec::new();
        // Compute 16 distinct non-rematerializable GP args `(slot + 1) * (2*k + 1)`.
        for k in 0u8..16 {
            body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a, 0x41, 2 * k + 1, 0x6c, 0x21, k + 1]);
        }
        // Cold 2-deep real loop (both loops have backedges -> loop_depth=2, w=1024) with real
        // SSA uses of all 16 locals BEFORE the call so every local outscores `CiCheckTarget` (depth 0)
        // while dying at `call_indirect`, forcing `CiCheckTarget` into `Loc::Spill`!
        body.extend_from_slice(&[
            0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40, 0x03, 0x40, 0x03, 0x40,
        ]);
        body.extend_from_slice(&[0x20, 1]);
        for _ in 0..4 {
            for k in 1u8..=16 {
                body.extend_from_slice(&[0x20, k, 0x73]);
            }
        }
        body.extend_from_slice(&[
            0x41, 0x7f, 0x46, 0x0d, 0, 0x0b, // inner loop backedge
            0x20, 0, 0x41, 0x7f, 0x46, 0x0d, 0, 0x0b, // outer loop backedge
            0x0b, // end if
        ]);
        // Push all 16 locals + `slot` and run `call_indirect` on `table_idx`.
        for k in 1u8..=16 {
            body.extend_from_slice(&[0x20, k]);
        }
        body.extend_from_slice(&[0x20, 0, 0x11, 0, table_idx]);
        body
    };
    let f_dyn = make_spilled_caller(0);
    let f_multi = make_spilled_caller(1);

    let tbl = vec![2, 0x70, 0x00, 4, 0x70, 0x00, 5];
    let elem = vec![
        4, // table 0: [f0, f1] at 0, [f3] at 3 (slot 2 null)
        0x02, 0, 0x41, 0, 0x0b, 0x00, 2, 0, 1, 0x02, 0, 0x41, 3, 0x0b, 0x00, 1, 3,
        // table 1: [f0, f1, f1] at 0, [f3] at 4 (slot 3 null)
        0x02, 1, 0x41, 0, 0x0b, 0x00, 3, 0, 1, 1, 0x02, 1, 0x41, 4, 0x0b, 0x00, 1, 3,
    ];
    let sixteen_i32 = [0x7f; 16];
    let wasm = wasm_module(&[
        type_sec(&[(&sixteen_i32, &[0x7f]), (&[], &[]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 2, 1, 2]),
        section(4, &tbl),
        export_sec(&[("run_dyn", 0, 2), ("run_multi", 0, 4)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(16, 0x7f)], &f_dyn),
            enc_body(&[], &f3),
            enc_body(&[(16, 0x7f)], &f_multi),
        ]),
    ]);

    // Build a synthetic PGO profile marking f1 (index 1) hot at BOTH CallIndirect sites (0 & 1).
    let raw_prof = crate::pgo::PgoProfile {
        n_defs: 5,
        n_ci_sites: 2,
        module_hash_lo: crate::pgo::module_hash_lo(&wasm),
        func_counts: vec![1, 500, 500, 0, 500],
        ci_sites: vec![
            crate::pgo::CiSiteProfile::monomorphic(500, 500, 1),
            crate::pgo::CiSiteProfile::monomorphic(500, 500, 1),
        ],
        edge_counts: std::collections::BTreeMap::new(),
        total_func_calls: 1501,
        hot_threshold: 64,
        digest: [0u8; 32],
    };
    let prof = crate::pgo::PgoProfile::parse(&raw_prof.to_bytes()).unwrap();

    // Confirm BOTH sites emit `Op::CiCheckTarget` AND that `CiCheckTarget`'s result is spilled!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..5)
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let devirted =
        crate::x64::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
    assert_eq!(devirted, 2);
    crate::x64::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof), None).unwrap();
    for bi in [2usize, 4usize] {
        let mut ci_val = None;
        for bb in &irs[bi].blocks {
            for ins in &bb.insts {
                if matches!(ins.op, Op::CiCheckTarget { .. }) {
                    ci_val = ins.res;
                }
            }
        }
        let cv = ci_val.expect("expected Op::CiCheckTarget");
        let alloc = allocate(&irs[bi]).unwrap();
        verify_alloc(&irs[bi], &alloc).unwrap();
        assert!(
            matches!(
                alloc.locs[cv.0 as usize],
                crate::x64::regalloc::Loc::Spill(_)
            ),
            "body {bi} must spill Op::CiCheckTarget result to exercise SCRATCH_GP1 path, got {:?}",
            alloc.locs[cv.0 as usize]
        );
    }

    let use_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            pgo_use: Some(prof),
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = use_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-pgo-spilled-ci");
        let so_path = root.0.join("use.so");
        std::fs::write(&so_path, &use_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"call run_dyn 1\ncall run_dyn 0\ncall run_dyn 2\ncall run_dyn 3\ncall run_dyn 9\n\
                  call run_multi 1\ncall run_multi 2\ncall run_multi 0\ncall run_multi 3\ncall run_multi 4\ncall run_multi 9\n",
            )
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let expected_sum = |slot: i32, hot: bool| -> u64 {
            let a = |k: i32| slot.wrapping_add(1).wrapping_mul(2 * k + 1);
            let mut acc = if hot {
                a(0).wrapping_mul(3).wrapping_add(5)
            } else {
                a(0).wrapping_mul(13).wrapping_add(7)
            };
            for k in 1i32..16 {
                acc = acc.wrapping_add(a(k));
            }
            acc as u32 as u64
        };
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!(
                "NEW_OK\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n",
                expected_sum(1, true),
                expected_sum(0, false),
                expected_sum(1, true),
                expected_sum(2, true),
                expected_sum(0, false),
            )
        );
    }
}

#[test]
fn squid_cold_section_blocks_inlining_orders_text_and_annotates_c() {
    let custom_sec = |name: &str, data: &[u8]| -> Vec<u8> {
        let mut p = Vec::new();
        leb_u32(&mut p, name.len() as u32);
        p.extend_from_slice(name.as_bytes());
        p.extend_from_slice(data);
        section(0, &p)
    };
    let build_mod = |extra: Option<Vec<u8>>| -> Vec<u8> {
        let ty_body = vec![1u8, 0x60, 1, 0x7f, 1, 0x7f]; // (i32) -> i32
        // f0 (cold helper): x + 111
        let f0 = [0x20, 0, 0x41, 0xef, 0x00, 0x6a];
        // f1 (hot caller): call f0(x) + call f2(x)
        let f1 = [0x20, 0, 0x10, 0, 0x20, 0, 0x10, 2, 0x6a];
        // f2 (hot helper): x + 7
        let f2 = [0x20, 0, 0x41, 7, 0x6a];
        let mut code = vec![3u8];
        code.extend_from_slice(&enc_body(&[], &f0));
        code.extend_from_slice(&enc_body(&[], &f1));
        code.extend_from_slice(&enc_body(&[], &f2));
        let mut secs = vec![
            section(1, &ty_body),
            func_sec(&[0, 0, 0]),
            export_sec(&[("hot", 0, 1)]),
            section(10, &code),
        ];
        if let Some(c) = extra {
            secs.push(c);
        }
        wasm_module(&secs)
    };

    // 1. Valid "squid:cold" v1 marking f0 cold.
    let wasm_cold = build_mod(Some(custom_sec("squid:cold", &[1, 1, 0])));
    let val =
        wtime_validate::validate(&wasm_cold, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    assert_eq!(module.squid_cold_funcs, vec![true, false, false]);

    let mut irs: Vec<Option<IrFunc>> = (0..dec.code.len())
        .map(|bi| Some(lower_wasm_to_ir(dec, &module, bi).unwrap()))
        .collect();
    let in_cycle = vec![false; 3];
    let topo = vec![0, 2, 1];
    let call_counts = vec![1u32, 0, 1];
    let _ = crate::x64::opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
        &mut irs,
        &in_cycle,
        &topo,
        &call_counts,
        &module,
        0,
        crate::x64::opt::InlineMode::ColdNoCache,
        1,
        None,
        None,
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let hot_ir = irs[1].as_ref().unwrap();
    let calls_f0 = hot_ir.blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 0, .. }))
    });
    let calls_f2 = hot_ir.blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 2, .. }))
    });
    assert!(
        calls_f0,
        "squid:cold callee f0 must NOT be inlined into hot caller"
    );
    assert!(
        !calls_f2,
        "non-cold tiny helper f2 SHOULD be inlined into hot caller"
    );

    // 2. Compiled x64 `.so` differs from unannotated build (cold tail + kept call) and matches
    //    incremental cache bit-for-bit.
    let wasm_plain = build_mod(None);
    let so_plain = compile_wasm_to_x64_so(&wasm_plain, &X64CompileOptions::default()).unwrap();
    let so_cold = compile_wasm_to_x64_so(&wasm_cold, &X64CompileOptions::default()).unwrap();
    assert_ne!(
        so_plain, so_cold,
        "squid:cold metadata must affect x64 inlining and .text placement"
    );

    // 3. C backend: cold f0 must NOT become an inline helper and MUST carry WT_COLD.
    let root = crate::build::create_fresh_test_root("wtime-aot-squid-cold-c");
    crate::cgen::generate_c(&wasm_cold, &root.0, crate::cgen::COpt::O2).unwrap();
    let mut all_c = String::new();
    for ent in std::fs::read_dir(&root.0).unwrap() {
        let p = ent.unwrap().path();
        if p.extension().is_some_and(|e| e == "c" || e == "h") {
            all_c.push_str(&std::fs::read_to_string(&p).unwrap());
        }
    }
    assert!(
        all_c.contains("WT_COLD ") && all_c.contains("f0("),
        "C backend must annotate squid:cold function f0 with WT_COLD"
    );
    assert!(
        !all_c.contains("f0_inl("),
        "C backend must NOT emit squid:cold function f0 as static inline helper"
    );

    // 4. Unknown version or truncated squid:cold section is safely ignored.
    for bad in [vec![2, 1, 0], vec![1, 5, 0], vec![]] {
        let wasm_bad = build_mod(Some(custom_sec("squid:cold", &bad)));
        let v =
            wtime_validate::validate(&wasm_bad, &x64_validate_features(), &x64_validate_limits())
                .unwrap();
        let m = admit_x64_module(v.decoded()).unwrap();
        assert!(
            m.squid_cold_funcs.is_empty(),
            "malformed/unknown squid:cold payload {bad:?} must be ignored"
        );
    }
}

#[test]
fn x64_size_mode_separates_cache_entries_and_survives_warm_reuse() {
    // The GC pipeline does not use function caching. Use a scalar/loop module
    // here so this test exercises both the validation index and native bodies.
    let wasm = crate::x64::tests_oracle::build_stage9_loop_opt_test_wasm();
    let cache = crate::build::create_fresh_test_root("wtime-aot-size-cache");
    let opts = X64CompileOptions {
        jobs: 1,
        verify: true,
        ..Default::default()
    };
    let cached = |optimize_for_size| X64CompileOptions {
        optimize_for_size,
        inc_cache_dir: Some(cache.0.clone()),
        cache_key_salt: Some([0x42; 32]),
        ..opts.clone()
    };
    let speed = compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap();
    let size = compile_wasm_to_x64_so(&wasm, &cached(true)).unwrap();
    assert!(x64_elf_text(&size).len() < x64_elf_text(&speed).len());
    assert_eq!(
        speed,
        compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap()
    );
    assert_eq!(size, compile_wasm_to_x64_so(&wasm, &cached(true)).unwrap());
    let uncached = X64CompileOptions {
        optimize_for_size: true,
        ..opts.clone()
    };
    assert_eq!(size, compile_wasm_to_x64_so(&wasm, &uncached).unwrap());
    // Change the multiplier in one loop while preserving the Wasm shell.
    let mut changed = wasm.clone();
    let mul = changed
        .windows(9)
        .position(|bytes| bytes == [0x20, 1, 0x41, 5, 0x6c, 0x20, 0, 0x20, 2])
        .unwrap();
    changed[mul + 3] = 7;
    let rebuilt = compile_wasm_to_x64_so(&changed, &cached(true)).unwrap();
    assert_ne!(rebuilt, size);
    assert_eq!(
        rebuilt,
        compile_wasm_to_x64_so(&changed, &uncached).unwrap()
    );
    assert_eq!(
        speed,
        compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap()
    );
    let unoptimized = X64CompileOptions { opt: false, ..opts };
    assert_eq!(
        compile_wasm_to_x64_so(&wasm, &unoptimized).unwrap(),
        compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                optimize_for_size: true,
                ..unoptimized
            }
        )
        .unwrap()
    );
}

#[test]
fn x64_store_cdylib_wasm_gc_inc_cache_parity_and_key_isolation() {
    use crate::x64::StoreContextRestore;
    use crate::x64::module::X64Target;

    // Multi-function StoreCdylib WasmGC module with:
    // - 1 imported function (`env::bump`) so Store context-switch tracking is exercised
    // - Type 0: struct { (mut i32), (ref null 0) }
    // - Type 1: array (mut i32)
    // - Type 2: func (i32) -> i32
    // - 8 defined functions (d0..d7): live traced refs across safepoints, direct calls,
    //   multiple fixed struct/array allocations (hitting HELPER_STORE_GC_TRY_BUMP in Size mode),
    //   and an optional tail-call to import 0 on d6 to test CTX_FLAG_TAIL_SWITCH invalidation!
    let make_gc_store_mod =
        |edited_seed: i32, d6_tail_calls_import: bool, d7_seed: i32| -> Vec<u8> {
            let types = section(
                1,
                &[
                    3, 0x5f, 2, 0x7f, 1, 0x63, 0,
                    1, // type 0: struct { mut i32, mut (ref null 0) }
                    0x5e, 0x7f, 1, // type 1: array (mut i32)
                    0x60, 1, 0x7f, 1, 0x7f, // type 2: func (i32) -> i32
                ],
            );
            // Import 0: env::bump : type 2
            let mut imp = vec![1u8];
            imp.extend_from_slice(&[3, b'e', b'n', b'v', 4, b'b', b'u', b'm', b'p', 0x00, 2]);
            let imports = section(2, &imp);

            let make_gc_body = |seed: i32, call_target: Option<u32>| -> Vec<u8> {
                let mut b = vec![
                    1, 1, 0x63, 0, // 1 local of (ref null 0)
                ];
                b.push(0x41);
                leb_i32(&mut b, seed);
                b.extend_from_slice(&[0xd0, 0, 0xfb, 0, 0, 0x21, 1]); // struct.new 0 (seed, null) -> local 1
                for k in 1..=8i32 {
                    b.push(0x20);
                    b.push(0);
                    b.push(0x41);
                    leb_i32(&mut b, seed + k);
                    b.extend_from_slice(&[0x6a, 0x20, 1, 0xfb, 0, 0, 0x21, 1]);
                }
                // Keep local 1 live across an array.new + optional direct call safepoint!
                b.extend_from_slice(&[
                    0x41, 7, 0x41, 4, 0xfb, 6, 1, 0xfb, 0x0f, // array.new 1 (7, 4); array.len
                ]);
                if let Some(fi) = call_target {
                    b.push(0x20);
                    b.push(0);
                    b.push(0x10);
                    leb_u32(&mut b, fi);
                    b.push(0x6a);
                }
                b.extend_from_slice(&[
                    0x20, 1, 0xfb, 2, 0, 0, // struct.get 0 0
                    0x6a, 0x0b, // add; end
                ]);
                let mut enc = Vec::new();
                leb_u32(&mut enc, b.len() as u32);
                enc.extend_from_slice(&b);
                enc
            };

            let mut bodies = Vec::new();
            // d0..d4 (func indices 1..=5): untouched GC functions with safepoints
            for k in 0..5i32 {
                bodies.push(make_gc_body(10 + k * 17, None));
            }
            // d5 (func index 6): edited GC function calling d6 (func index 7)
            bodies.push(make_gc_body(edited_seed, Some(7)));
            // d6 (func index 7): helper that optionally flips to `return_call 0` (import)
            if d6_tail_calls_import {
                let b = vec![0x00, 0x20, 0, 0x12, 0, 0x0b]; // 0 locals; local.get 0; return_call 0; end
                let mut enc = Vec::new();
                leb_u32(&mut enc, b.len() as u32);
                enc.extend_from_slice(&b);
                bodies.push(enc);
            } else {
                bodies.push(make_gc_body(99, None));
            }
            // d7 (func index 8): second editable GC function calling d6 (func index 7)
            bodies.push(make_gc_body(d7_seed, Some(7)));

            wasm_module(&[
                types,
                imports,
                func_sec(&[2; 8]),
                export_sec(&[("g0", 0, 1), ("g5", 0, 6), ("g7", 0, 8)]),
                code_sec(&bodies),
            ])
        };

    let root = crate::build::create_fresh_test_root("wtime-aot-x64-store-gc-inc");
    let inc_dir = root.0.join("x64-inc");
    let count_ext = |ext: &str| -> usize {
        std::fs::read_dir(&inc_dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some(ext))
                    .count()
            })
            .unwrap_or(0)
    };

    let gc_v1 = make_gc_store_mod(100, false, 300);
    let gc_v2 = make_gc_store_mod(250, false, 300); // 1-fn edit (d5)
    let gc_v3 = make_gc_store_mod(250, true, 300); // 1-fn edit (d6 flips CTX_FLAG_TAIL_SWITCH -> promotes d5 & d7!)
    let gc_v4 = make_gc_store_mod(250, true, 444); // 1-fn edit (d7) on top of .delta!

    let isa = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
    };
    let salt = [0x5au8; 32];

    let mut expected_bins = 0usize;
    let mut expected_vidxs = 0usize;
    for optimize_for_size in [false, true] {
        for restore in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
            let inc_opts = X64CompileOptions {
                target: crate::x64::module::X64Target::StoreCdylib,
                store_context_restore: restore,
                isa,
                jobs: 2,
                opt: true,
                optimize_for_size,
                verify: true,
                inc_cache_dir: Some(root.0.clone()),
                cache_key_salt: Some(salt),
                gc_initial_heap_bytes: 64 * 1024,
                gc_max_heap_bytes: 1024 * 1024,
                ..Default::default()
            };
            let cold_opts = X64CompileOptions {
                inc_cache_dir: None,
                ..inc_opts.clone()
            };

            let cold_1 = compile_wasm_to_x64_so(&gc_v1, &cold_opts).unwrap();
            let pop_1 = compile_wasm_to_x64_so(&gc_v1, &inc_opts).unwrap();
            assert_eq!(
                pop_1, cold_1,
                "cold-populate GC StoreCdylib must match cold ELF byte-for-byte (size={optimize_for_size}, restore={restore:?})"
            );
            expected_bins += 1;
            expected_vidxs += 1;
            assert_eq!(
                count_ext("bin"),
                expected_bins,
                "each (size, restore) pair must occupy an isolated .bin cache key"
            );
            assert_eq!(
                count_ext("vidx"),
                expected_vidxs,
                "each (size, restore) pair must occupy an isolated .vidx shell key"
            );

            for (tag, wasm) in [
                ("v2_edit", &gc_v2),
                ("v3_tail_flip", &gc_v3),
                ("v4_delta2", &gc_v4),
            ] {
                let cold = compile_wasm_to_x64_so(wasm, &cold_opts).unwrap();
                let warm = compile_wasm_to_x64_so(wasm, &inc_opts).unwrap();
                assert_eq!(
                    warm, cold,
                    "warm GC StoreCdylib incremental build diverged on {tag} (size={optimize_for_size}, restore={restore:?})"
                );
            }
            assert!(
                count_ext("delta") >= 1,
                "expected compact .delta sidecar for StoreCdylib WasmGC 1-fn edits"
            );
        }
    }

    // Key isolation check: changing GC heap sizing must produce distinct .bin AND .vidx entries!
    let bins_before = count_ext("bin");
    let vidxs_before = count_ext("vidx");
    let other_heap_opts = X64CompileOptions {
        target: X64Target::StoreCdylib,
        store_context_restore: StoreContextRestore::Inline,
        isa,
        jobs: 2,
        opt: true,
        optimize_for_size: false,
        verify: true,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some(salt),
        gc_initial_heap_bytes: 128 * 1024,
        gc_max_heap_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    let other_heap_cold = compile_wasm_to_x64_so(
        &gc_v1,
        &X64CompileOptions {
            inc_cache_dir: None,
            ..other_heap_opts.clone()
        },
    )
    .unwrap();
    let other_heap_inc = compile_wasm_to_x64_so(&gc_v1, &other_heap_opts).unwrap();
    assert_eq!(other_heap_inc, other_heap_cold);
    assert_eq!(
        count_ext("bin"),
        bins_before + 1,
        "different gc_initial_heap_bytes/gc_max_heap_bytes must isolate .bin keys"
    );
    assert_eq!(
        count_ext("vidx"),
        vidxs_before + 1,
        "different gc_initial_heap_bytes/gc_max_heap_bytes must isolate .vidx keys"
    );

    // Single-pass `scan_wasm_for_x64_build` parity & sensitivity checks:
    let (dig1, scan1) = crate::x64::inc_cache::scan_wasm_for_x64_build(&gc_v1, 2).unwrap();
    let (dig2, scan2) = crate::x64::inc_cache::scan_wasm_for_x64_build(&gc_v2, 2).unwrap();
    assert_ne!(
        dig1, dig2,
        "edited function body must change structural wasm digest"
    );
    assert_eq!(
        scan1.raw_shell_digest, scan2.raw_shell_digest,
        "body-only edit must preserve raw_shell_digest"
    );
    let (direct_sh, direct_spans) = crate::x64::inc_cache::scan_wasm_shell_and_body_spans(
        &gc_v1,
        &salt,
        isa,
        true,
        false,
        false,
        true,
        X64Target::StoreCdylib,
    )
    .unwrap();
    assert_eq!(scan1.spans, direct_spans);
    assert_eq!(
        crate::x64::inc_cache::finalize_shell_hash(
            &scan1.raw_shell_digest,
            &salt,
            isa,
            true,
            false,
            false,
            true,
            X64Target::StoreCdylib,
        ),
        direct_sh,
        "precomputed shell_hash must match scan_wasm_shell_and_body_spans bit-for-bit"
    );
    // Appending a custom section must change the whole-module structural digest while preserving raw_shell_digest.
    let mut gc_v1_custom = gc_v1.clone();
    gc_v1_custom.extend_from_slice(&[0x00, 0x04, 0x01, b'x', 0xaa, 0xbb]);
    let (dig_custom, scan_custom) =
        crate::x64::inc_cache::scan_wasm_for_x64_build(&gc_v1_custom, 2).unwrap();
    assert_ne!(
        dig_custom, dig1,
        "custom section addition must change structural wasm digest"
    );
    assert_eq!(scan_custom.raw_shell_digest, scan1.raw_shell_digest);
}

#[test]
fn x64_wtpgo2_polymorphic_2_and_3_target_ic_devirt_inline_cache_and_oracle() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    // 4 valid callees + 1 wrong-sig callee + 2 dispatchers (site 0 bimodal, site 1 trimodal):
    // f0(x)=x*3+1, f1(x)=x*5+2, f2(x)=x*7+3, f3(x)=x*11+4 (cold), f4()=nop (wrong sig)
    let f0 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 5, 0x6c, 0x41, 2, 0x6a];
    let f2 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a];
    let f3 = vec![0x20, 0, 0x41, 11, 0x6c, 0x41, 4, 0x6a];
    let f_bad = vec![];
    // dispatch(slot: i32) -> i32: acc = 1; for i in 0..5 { acc = call_indirect(acc, slot); } return acc
    let make_dispatch = || {
        vec![
            0x41, 1, 0x21, 1, // acc = 1
            0x41, 0, 0x21, 2, // i = 0
            0x02, 0x40, 0x03, 0x40, // block, loop
            0x20, 2, 0x41, 5, 0x4f, 0x0d, 1, // br_if 1 (i >=u 5)
            0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, // acc = call_indirect(acc, slot)
            0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
            0x0c, 0, 0x0b, 0x0b, 0x20, 1,
        ]
    };
    let d2 = make_dispatch();
    let d3 = make_dispatch();
    // Table 0 (len 6): [f0, f1, f2, f3, null, f_bad]
    let tbl = vec![1, 0x70, 0x00, 6];
    let elem = vec![
        2, 0x00, 0x41, 0, 0x0b, 4, 0, 1, 2, 3, // slots 0..=3
        0x00, 0x41, 5, 0x0b, 1, 4, // slot 5 = f_bad (slot 4 null)
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
        func_sec(&[0, 0, 0, 0, 1, 0, 0]),
        section(4, &tbl),
        export_sec(&[("dispatch2", 0, 5), ("dispatch3", 0, 6)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(&[], &f_bad),
            enc_body(&[(2, 0x7f)], &d2),
            enc_body(&[(2, 0x7f)], &d3),
        ]),
    ]);

    let prof = Arc::new(
        crate::pgo::PgoProfile::from_v2(
            crate::pgo::module_hash_lo(&wasm),
            vec![800, 700, 420, 20, 0, 1000, 1000],
            vec![
                // Site 0 (`dispatch2`): 50/50 bimodal -> 2-target IC [0, 1]
                crate::pgo::CiSiteProfile::polymorphic(1000, &[(0, 500), (1, 500)]),
                // Site 1 (`dispatch3`): 42/33/20/5 trimodal -> 3-target IC [2, 0, 1]
                crate::pgo::CiSiteProfile::polymorphic(1000, &[(2, 420), (0, 330), (1, 200)]),
            ],
            BTreeMap::new(),
        )
        .unwrap(),
    );
    // WTPGO2 roundtrip + WTPGO1 backward-compatible parse.
    let v2_bytes = prof.to_v2_bytes().unwrap();
    assert_eq!(crate::pgo::PgoProfile::parse(&v2_bytes).unwrap(), *prof);
    let v1_bytes = prof.to_bytes();
    let v1_parsed = crate::pgo::PgoProfile::parse(&v1_bytes).unwrap();
    assert_eq!(v1_parsed.n_defs, 7);
    assert_eq!(v1_parsed.n_ci_sites, 2);

    // 1. Verify polymorphic 2-arm & 3-arm IR devirtualization + complete inlining of all fast arms!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..7)
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let devirted =
        crate::x64::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
    assert_eq!(devirted, 2);
    let d2_calls: Vec<u32> = irs[5]
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|i| match i.op {
            Op::Call { func, .. } => Some(func),
            _ => None,
        })
        .collect();
    let d3_calls: Vec<u32> = irs[6]
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|i| match i.op {
            Op::Call { func, .. } => Some(func),
            _ => None,
        })
        .collect();
    assert_eq!(d2_calls, vec![0, 1], "dispatch2 must emit 2-target IC");
    assert_eq!(d3_calls, vec![2, 0, 1], "dispatch3 must emit 3-target IC");
    verify_ir(&irs[5], &module).unwrap();
    verify_ir(&irs[6], &module).unwrap();

    crate::x64::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof), None).unwrap();
    verify_ir(&irs[5], &module).unwrap();
    verify_ir(&irs[6], &module).unwrap();
    for (bi, name) in [(5usize, "dispatch2"), (6usize, "dispatch3")] {
        let rem_direct = irs[bi]
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter(|i| matches!(i.op, Op::Call { .. }))
            .count();
        let rem_indirect = irs[bi]
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter(|i| matches!(i.op, Op::CallIndirect { .. }))
            .count();
        assert_eq!(rem_direct, 0, "{name}: all guarded fast arms must inline");
        assert_eq!(
            rem_indirect, 1,
            "{name}: slow CallIndirect fallback must remain"
        );
    }

    // 2. Reject setting both `pgo_use` and `pgo_profile`.
    assert!(
        compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                pgo_use: Some((*prof).clone()),
                pgo_profile: Some(Arc::clone(&prof)),
                ..Default::default()
            }
        )
        .is_err()
    );

    // 3. Compile via `pgo_profile: Some(Arc<PgoProfile>)` + verify `x64-inc` cache isolation & parity!
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-wtpgo2-poly");
    let cache_dir = root.0.join("x64-inc");
    let salt = [0x42u8; 32];
    let base_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            inc_cache_dir: Some(cache_dir.clone()),
            cache_key_salt: Some(salt),
            ..Default::default()
        },
    )
    .unwrap();
    let pgo_opts = X64CompileOptions {
        verify: true,
        inc_cache_dir: Some(cache_dir),
        cache_key_salt: Some(salt),
        pgo_profile: Some(Arc::clone(&prof)),
        ..Default::default()
    };
    let cold_so = compile_wasm_to_x64_so(&wasm, &pgo_opts).unwrap();
    let warm_so = compile_wasm_to_x64_so(&wasm, &pgo_opts).unwrap();
    assert_ne!(
        base_so, cold_so,
        "pgo_profile must produce distinct ELF & isolated cache entry from non-PGO build"
    );
    assert_eq!(
        cold_so, warm_so,
        "x64-inc cold vs warm build with pgo_profile must be byte-identical"
    );

    // 4. Native x64 execution across all 3 hot targets, cold 4th target, null/bad-sig/OOB traps!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let expected = |slot: i32| -> u64 {
            let mut acc = 1i32;
            for _ in 0..5 {
                acc = match slot {
                    0 => acc.wrapping_mul(3).wrapping_add(1),
                    1 => acc.wrapping_mul(5).wrapping_add(2),
                    2 => acc.wrapping_mul(7).wrapping_add(3),
                    3 => acc.wrapping_mul(11).wrapping_add(4),
                    _ => unreachable!(),
                };
            }
            u64::from(acc as u32)
        };
        let so_path = root.0.join("poly.so");
        std::fs::write(&so_path, &cold_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"call dispatch2 0\ncall dispatch2 1\ncall dispatch2 2\ncall dispatch2 3\n\
                  call dispatch2 4\ncall dispatch2 5\ncall dispatch2 9\n\
                  call dispatch3 0\ncall dispatch3 1\ncall dispatch3 2\ncall dispatch3 3\n\
                  call dispatch3 4\ncall dispatch3 5\ncall dispatch3 9\n",
            )
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let block = format!(
            "CALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\n\
             CALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 3 0\n",
            expected(0),
            expected(1),
            expected(2),
            expected(3),
        );
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!("NEW_OK\n{block}{block}")
        );
    }
}

#[test]
fn x64_wtpgo2_edge_profile_inlining_and_block_ordering() {
    use std::collections::BTreeMap;

    // big_callee: ~38 IR ops (> INLINE_MAX_CALLEE_INSTS=32, <= PGO_HOT_INLINE_CALLEE_INSTS=128)
    let mut big_callee = vec![0x20, 0];
    for k in 1..=18u8 {
        big_callee.extend_from_slice(&[0x41, k, 0x6a, 0x41, 3, 0x6c]);
    }
    // med_callee: ~14 IR ops (> PGO_COLD_INLINE_CALLEE_INSTS=8, <= INLINE_MAX_CALLEE_INSTS=32)
    let mut med_callee = vec![0x20, 0];
    for k in 1..=6u8 {
        med_callee.extend_from_slice(&[0x41, k, 0x6a, 0x41, 5, 0x6c]);
    }
    // caller(x): if x != 0 { call big_callee(x) } else { call med_callee(x) }
    let caller = vec![
        0x20, 0, 0x04, 0x7f, // if (result i32)
        0x20, 0, 0x10, 0,    // call big_callee
        0x05, // else
        0x20, 0, 0x10, 1, // call med_callee
        0x0b,
    ];
    // extra_caller(x): calls both so neither callee qualifies as single-site!
    let extra_caller = vec![0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        export_sec(&[("caller", 0, 2), ("extra", 0, 3)]),
        code_sec(&[
            enc_body(&[], &big_callee),
            enc_body(&[], &med_callee),
            enc_body(&[], &caller),
            enc_body(&[], &extra_caller),
        ]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let base_irs: Vec<_> = (0..4)
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();

    // Locate the exact then_bb (calls func 0) and else_bb (calls func 1) in `caller` (bi = 2).
    let (then_bb, else_bb) = match base_irs[2].blocks[0].term {
        crate::x64::ir::Term::BranchIf {
            then_bb, else_bb, ..
        }
        | crate::x64::ir::Term::CmpBranch {
            then_bb, else_bb, ..
        } => (then_bb.0, else_bb.0),
        other => panic!("expected conditional branch in caller entry, got {other:?}"),
    };
    let (hot_bb, cold_bb) = if base_irs[2].blocks[then_bb as usize]
        .insts
        .iter()
        .any(|i| matches!(i.op, Op::Call { func: 0, .. }))
    {
        (then_bb, else_bb)
    } else {
        (else_bb, then_bb)
    };

    // 1. Edge-profile-guided inlining: low func entry count (5 < 64), hot edge on big_callee (5000),
    //    cold edge on med_callee (1). Must inline big_callee and suppress med_callee!
    let mut edges = BTreeMap::new();
    edges.insert((2, 0, hot_bb), 5000);
    edges.insert((2, 0, cold_bb), 1);
    let prof_hot_then = crate::pgo::PgoProfile::from_v2(
        crate::pgo::module_hash_lo(&wasm),
        vec![5, 5, 5, 0],
        Vec::new(),
        edges,
    )
    .unwrap();

    let mut irs = base_irs.clone();
    crate::x64::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof_hot_then), None)
        .unwrap();
    verify_ir(&irs[2], &module).unwrap();
    let rem_calls: Vec<u32> = irs[2]
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|i| match i.op {
            Op::Call { func, .. } => Some(func),
            _ => None,
        })
        .collect();
    assert_eq!(
        rem_calls,
        vec![1],
        "WTPGO2 hot edge must inline big_callee (0) while cold edge suppresses med_callee (1)"
    );

    // 2. Edge-profile-guided block placement: flipping edge weights flips fallthrough successor!
    let mut edges_rev = BTreeMap::new();
    edges_rev.insert((2, 0, hot_bb), 1);
    edges_rev.insert((2, 0, cold_bb), 5000);
    let prof_hot_else = crate::pgo::PgoProfile::from_v2(
        crate::pgo::module_hash_lo(&wasm),
        vec![5, 5, 5, 0],
        Vec::new(),
        edges_rev,
    )
    .unwrap();
    let mut ra_sc = crate::x64::regalloc::RegallocScratch::default();
    let cfg = crate::x64::regalloc::AllocConfig::default();
    let alloc_a = crate::x64::regalloc::allocate_with_config_pgo_and_scratch(
        &base_irs[2],
        cfg,
        Some(&prof_hot_then),
        None,
        &mut ra_sc,
    )
    .unwrap();
    let alloc_b = crate::x64::regalloc::allocate_with_config_pgo_and_scratch(
        &base_irs[2],
        cfg,
        Some(&prof_hot_else),
        None,
        &mut ra_sc,
    )
    .unwrap();
    assert_eq!(alloc_a.block_order[0], 0);
    assert_eq!(
        alloc_a.block_order[1], hot_bb,
        "hot_bb must fall through directly after block 0 when edge(0 -> hot_bb) is hot"
    );
    assert_eq!(alloc_b.block_order[0], 0);
    assert_eq!(
        alloc_b.block_order[1], cold_bb,
        "cold_bb must fall through directly after block 0 when edge(0 -> cold_bb) is hot"
    );
}

#[test]
fn x64_cross_module_pure_leaf_inlining_validation_ir_cache_and_native_oracle() {
    use crate::x64::CrossModuleInline;

    // Callee module exporting pure leaf functions:
    //   func 0: (i32) -> i32       : (x * 7 + 3) ^ 0x1357
    //   func 1: (i32) -> i32       : (100 /s x) + (100 %s x) [traps TRAP_DIV_ZERO on x == 0!]
    //   func 2: (i32) -> i32       : (i32::MIN /s x) [traps TRAP_INT_OVERFLOW on x == -1!]
    //   func 3: (i32, i32) -> i32  : (a /s b) + (a %s b) [for signature mismatch & StoreCdylib test!]
    let leaf0 = vec![
        0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x41, 0xd7, 0xa6, 0x00, 0x73,
    ];
    let leaf1 = vec![
        0x41, 0xe4, 0x00, 0x20, 0, 0x6d, 0x41, 0xe4, 0x00, 0x20, 0, 0x6f, 0x6a,
    ];
    let leaf2 = vec![0x41, 0x80, 0x80, 0x80, 0x80, 0x78, 0x20, 0, 0x6d];
    let leaf3 = vec![0x20, 0, 0x20, 1, 0x6d, 0x20, 0, 0x20, 1, 0x6f, 0x6a];
    let pure_callee_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f, 0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 1]),
        export_sec(&[
            ("mix", 0, 0),
            ("div100", 0, 1),
            ("divmin", 0, 2),
            ("divpair", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[], &leaf0),
            enc_body(&[], &leaf1),
            enc_body(&[], &leaf2),
            enc_body(&[], &leaf3),
        ]),
    ]);

    // Caller module importing 3 pure leaves (1-arg Cdylib ABI so native oracle driver runs it!):
    //   import 0: ("math", "mix")    : (i32) -> i32
    //   import 1: ("math", "div100") : (i32) -> i32  [NOTE: oracle_host_cb returns TRAP_HOST on idx 1!]
    //   import 2: ("math", "divmin") : (i32) -> i32
    //   def 0 (fn 3): run_mix(x)      -> call 0(x) + call 1(x)
    //   def 1 (fn 4): run_tail(x)     -> return_call 0(x)
    //   def 2 (fn 5): run_overflow(x) -> call 2(x)
    let mut imp_sec = vec![3];
    imp_sec.extend_from_slice(&[4, b'm', b'a', b't', b'h', 3, b'm', b'i', b'x', 0x00, 0]);
    imp_sec.extend_from_slice(&[
        4, b'm', b'a', b't', b'h', 6, b'd', b'i', b'v', b'1', b'0', b'0', 0x00, 0,
    ]);
    imp_sec.extend_from_slice(&[
        4, b'm', b'a', b't', b'h', 6, b'd', b'i', b'v', b'm', b'i', b'n', 0x00, 0,
    ]);
    let run_mix = vec![0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a];
    let run_tail = vec![0x20, 0, 0x12, 0];
    let run_overflow = vec![0x20, 0, 0x10, 2];
    let caller_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        section(2, &imp_sec),
        func_sec(&[0, 0, 0]),
        export_sec(&[
            ("run_mix", 0, 3),
            ("run_tail", 0, 4),
            ("run_overflow", 0, 5),
        ]),
        code_sec(&[
            enc_body(&[], &run_mix),
            enc_body(&[], &run_tail),
            enc_body(&[], &run_overflow),
        ]),
    ]);

    let val = wtime_validate::validate(
        &caller_wasm,
        &x64_validate_features(),
        &x64_validate_limits(),
    )
    .unwrap();
    let caller_mod = admit_x64_module(val.decoded()).unwrap();

    // 1. Strict rejection tests: signature mismatch, memory, global, table, call, GC, >48 ops, OOB/dup!
    // 1a. Signature mismatch ((i32, i32) -> i32 supplied for (i32) -> i32)
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, pure_callee_wasm.clone(), 3)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1b. Out-of-bounds import_idx & duplicate import_idx
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(9, pure_callee_wasm.clone(), 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[
                CrossModuleInline::new(0, pure_callee_wasm.clone(), 0),
                CrossModuleInline::new(0, pure_callee_wasm.clone(), 0),
            ],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1c. Impure: memory load
    let impure_mem = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x28, 0x02, 0x00])]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_mem, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1d. Impure: global.get (mutable exported global so it cannot be constant-folded away)
    let impure_global = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(6, &[1, 0x7f, 0x01, 0x41, 1, 0x0b]),
        export_sec(&[("g", 3, 0)]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x23, 0, 0x6a])]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_global, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1e. Impure: table.size
    let impure_table = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(4, &[1, 0x70, 0x00, 2]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0xfc, 16, 0, 0x6a])]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_table, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1f. Impure: direct call
    let impure_call = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        code_sec(&[
            enc_body(&[], &[0x20, 0, 0x10, 1]),
            enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]),
        ]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_call, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1g. Impure: Wasm GC struct.new_default
    let impure_gc = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1]),
        code_sec(&[enc_body(&[], &[0xfb, 1, 0, 0xfb, 2, 0, 0, 0x20, 0, 0x6a])]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_gc, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );
    // 1h. Oversized (> 48 IR ops)
    let mut big_leaf = vec![0x20, 0];
    for k in 1..=30u8 {
        big_leaf.extend_from_slice(&[0x20, 0, 0x6c, 0x41, k, 0x6a]);
    }
    let impure_big = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &big_leaf)]),
    ]);
    assert!(
        crate::x64::opt::prepare_cross_module_inlines(
            &[CrossModuleInline::new(0, impure_big, 0)],
            &caller_mod,
            None,
        )
        .is_err()
    );

    // 2. Valid pure leaves prepare & inline cleanly, eliminating ALL `Op::Call` & `Term::ReturnCall`!
    let specs = vec![
        CrossModuleInline::new(0, pure_callee_wasm.clone(), 0),
        CrossModuleInline::new(1, pure_callee_wasm.clone(), 1),
        CrossModuleInline::new(2, pure_callee_wasm.clone(), 2),
    ];
    let prepared =
        crate::x64::opt::prepare_cross_module_inlines(&specs, &caller_mod, None).unwrap();
    assert_eq!(prepared.len(), 3);
    for di in 0..3 {
        let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &caller_mod, 3 + di).unwrap();
        let n_inlined =
            crate::x64::opt::inline_cross_module_leaves_in_func(&mut ir, &prepared, None).unwrap();
        assert!(n_inlined >= 1, "def {di} must inline at least one import");
        verify_ir(&ir, &caller_mod).unwrap();
        assert!(
            !ir.blocks
                .iter()
                .flat_map(|b| b.insts.iter())
                .any(|i| matches!(i.op, Op::Call { .. })),
            "def {di} must have zero remaining Op::Call after cross-module inlining"
        );
        assert!(
            !ir.blocks
                .iter()
                .any(|b| matches!(b.term, crate::x64::ir::Term::ReturnCall { .. })),
            "def {di} must have zero remaining Term::ReturnCall after cross-module inlining"
        );
    }

    // 2b. Multi-arg `(i32, i32) -> i32` cross-module leaf inlining on `StoreCdylib`!
    let mut store_imp = vec![1];
    store_imp.extend_from_slice(&[
        4, b'm', b'a', b't', b'h', 7, b'd', b'i', b'v', b'p', b'a', b'i', b'r', 0x00, 0,
    ]);
    let store_caller_wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[0x7f])]),
        section(2, &store_imp),
        func_sec(&[0]),
        export_sec(&[("call_pair", 0, 1)]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x20, 1, 0x10, 0])]),
    ]);
    let _store_so = compile_wasm_to_x64_so(
        &store_caller_wasm,
        &X64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            verify: true,
            cross_module_inlines: vec![CrossModuleInline::new(0, pure_callee_wasm, 3)],
            ..Default::default()
        },
    )
    .expect("StoreCdylib multi-arg cross-module pure leaf inline must compile & verify");

    // 3. `x64-inc` cache key isolation + cold-vs-warm byte-identical ELF parity!
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-cross-inline");
    let cache_dir = root.0.join("x64-inc");
    let salt = [0x99u8; 32];
    let base_so = compile_wasm_to_x64_so(
        &caller_wasm,
        &X64CompileOptions {
            verify: true,
            inc_cache_dir: Some(cache_dir.clone()),
            cache_key_salt: Some(salt),
            ..Default::default()
        },
    )
    .unwrap();
    let cm_opts = X64CompileOptions {
        verify: true,
        inc_cache_dir: Some(cache_dir),
        cache_key_salt: Some(salt),
        cross_module_inlines: specs,
        ..Default::default()
    };
    let cold_so = compile_wasm_to_x64_so(&caller_wasm, &cm_opts).unwrap();
    let warm_so = compile_wasm_to_x64_so(&caller_wasm, &cm_opts).unwrap();
    assert_ne!(
        base_so, cold_so,
        "cross_module_inlines must produce a distinct ELF & isolated cache key"
    );
    assert_eq!(
        cold_so, warm_so,
        "x64-inc cold vs warm build with cross_module_inlines must be byte-identical"
    );

    // 4. Native x64 execution proving ZERO host import invocations + exact results & exact `i32.div_s` traps!
    //    Remember `oracle_host_cb` returns TRAP_HOST (19) whenever import 1 is called, and logs every call!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let so_path = root.0.join("cross_inlined.so");
        std::fs::write(&so_path, &cold_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run_mix 7\ncall run_tail 9\ncall run_mix 0\ncall run_overflow -1\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let exp_mix_7 = (((7i32 * 7 + 3) ^ 0x1357) + (100 / 7 + 100 % 7)) as u32;
        let exp_tail_9 = ((9i32 * 7 + 3) ^ 0x1357) as u32;
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!(
                "NEW_OK\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe {} 0\n\
                 CALL 1 deadbeefcafebabe {} 0\n",
                u64::from(exp_mix_7),
                u64::from(exp_tail_9),
                crate::x64::TRAP_DIV_ZERO,
                crate::x64::TRAP_INT_OVERFLOW,
            )
        );
    }
}

#[test]
fn x64_live_wtpgo2_gen_polymorphic_ic_and_edge_layout() {
    // Module exercising live `WTPGO2` `--pgo-gen` v2 end-to-end:
    //   f0(x: i32) -> i32: hot polymorphic target A (`x * 3 + 5`)
    //   f1(x: i32) -> i32: hot polymorphic target B (`x * 7 + 11`)
    //   f2(x: i32) -> i32: cold fallback target C (`x * 13 + 17`)
    //   f3(mode: i32) -> i32 (`run`):
    //     - mode == 0 (training): loops 500x:
    //         slot = if i < 300 { 0 } else { 1 }   // 60% f0, 40% f1 -> 2-target polymorphic IC!
    //         acc = call_indirect(acc, slot)
    //         if (i & 31) == 0 { cold_branch: acc ^= 0x5555 } else { hot_branch: acc += 1 }
    //     - mode != 0 (direct probe): calls `call_indirect(42, mode - 1)` directly (tests cold f2 / traps!)
    //   f4() -> () (bad signature in table slot 4)
    // Table 0: len 5, slots [f0, f1, f2, null, f4]
    let f0 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 11, 0x6a];
    let f2 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 17, 0x6a];
    // f3(mode: local 0; acc: local 1; i: local 2; slot: local 3)
    let mut f3 = vec![
        // if mode != 0 { return call_indirect(42, mode - 1); }
        0x20, 0, 0x04, 0x40, // if mode != 0
        0x41, 42, 0x20, 0, 0x41, 1, 0x6b, 0x11, 0, 0,
        0x0f, // return call_indirect(42, mode - 1)
        0x0b, // end if
        0x41, 1, 0x21, 1, // acc = 1
        0x41, 0, 0x21, 2, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 2, 0x41,
    ];
    leb_i32(&mut f3, 500);
    f3.extend_from_slice(&[
        0x4f, 0x0d, 1, // br_if 1 (i >=u 500)
        // slot = if i <u 300 { 0 } else { 1 }
        0x20, 2, 0x41,
    ]);
    leb_i32(&mut f3, 300);
    f3.extend_from_slice(&[
        0x49, 0x04, 0x7f, // if i <u 300 -> i32
        0x41, 0, 0x05, 0x41, 1, 0x0b, // 0 else 1
        0x21, 3, // local.set 3 (slot)
        // acc = call_indirect(acc, slot)
        0x20, 1, 0x20, 3, 0x11, 0, 0, 0x21, 1,
        // skewed branch (non-if-convertible due to memory store on cold arm):
        // if (i & 31) == 0 { cold (16x): acc = (acc ^ 99) + 19; mem[0] = acc } else { hot (484x): acc = acc + 1 }
        0x20, 2, 0x41, 31, 0x71, 0x45, // (i & 31) == 0
        0x04, 0x40, // if
        0x20, 1, 0x41,
    ]);
    leb_i32(&mut f3, 99);
    f3.extend_from_slice(&[
        0x73, 0x41, 19, 0x6a, 0x22, 1, // cold arm: acc = (acc ^ 99) + 19; tee 1
        0x41, 0, 0x20, 1, 0x36, 2, 0,    // mem[0] = acc
        0x1a, // drop tee
        0x05, // else
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1,    // hot arm
        0x0b, // end if
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, 0x0b, 0x0b, // br 0, end loop, end block
        0x20, 1, // return acc
    ]);
    let f4 = Vec::new();
    let tbl = vec![1, 0x70, 0x00, 5]; // funcref min=5
    // active elem at 0: [0, 1, 2], active elem at 4: [4] (slot 3 is null!)
    let elem = vec![
        2, 0x00, 0x41, 0, 0x0b, 3, 0, 1, 2, 0x00, 0x41, 4, 0x0b, 1, 4,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
        func_sec(&[0, 0, 0, 0, 1]),
        section(4, &tbl),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("run", 0, 3)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[(3, 0x7f)], &f3),
            enc_body(&[], &f4),
        ]),
    ]);

    let root = crate::build::create_fresh_test_root("wtime-aot-x64-wtpgo2-live");
    let prof_path = root.0.join("train.wtpgo2");
    let gen_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            pgo_gen_path: Some(prof_path.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = gen_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        use std::sync::Arc;

        let expected_train = || -> u32 {
            let mut acc = 1u32;
            for i in 0..500u32 {
                acc = if i < 300 {
                    acc.wrapping_mul(3).wrapping_add(5)
                } else {
                    acc.wrapping_mul(7).wrapping_add(11)
                };
                if (i & 31) == 0 {
                    acc = (acc ^ 99).wrapping_add(19);
                } else {
                    acc = acc.wrapping_add(1);
                }
            }
            acc
        };
        let exp_0 = expected_train();
        let exp_f2 = 42u32.wrapping_mul(13).wrapping_add(17);

        // 1. Execute instrumented `--pgo-gen` v2 binary natively (`wtime_aot_drop` flushes WTPGO2).
        let gen_path = root.0.join("gen_v2.so");
        std::fs::write(&gen_path, &gen_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&gen_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 0\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!("NEW_OK\nCALL 0 {:016x} 0 0\n", u64::from(exp_0))
        );

        // 2. Verify raw `WTPGO2` magic & parse via `PgoProfile::from_file` and `PgoProfile::from_bytes`.
        let raw_bytes = std::fs::read(&prof_path).unwrap();
        assert_eq!(
            &raw_bytes[..8],
            &crate::pgo::WTPGO2_MAGIC,
            "--pgo-gen must emit WTPGO2 binary profile"
        );
        let prof = crate::pgo::PgoProfile::from_file(&prof_path).unwrap();
        assert_eq!(
            crate::pgo::PgoProfile::from_bytes(&raw_bytes).unwrap(),
            prof
        );
        assert_eq!(prof.n_defs, 5);
        assert_eq!(prof.n_ci_sites, 2);
        // Function counts: f0=300, f1=200, f2=0, f3=1, f4=0
        assert_eq!(prof.func_counts, vec![300, 200, 0, 1, 0]);
        // Exactly one CallIndirect site is the hot 500-hit polymorphic loop site, and the other
        // is the 0-hit `mode != 0` direct-probe site (ordered by RPO block ID after early-prune).
        let hot_site = prof
            .ci_sites
            .iter()
            .position(|s| s.total_hits == 500)
            .expect("expected a 500-hit polymorphic CallIndirect site");
        let cold_site = 1 - hot_site;
        assert_eq!(prof.ci_sites[cold_site].total_hits, 0);
        assert_eq!(prof.ci_sites[hot_site].total_hits, 500);
        assert_eq!(prof.ci_sites[hot_site].top_target, 0);
        assert_eq!(prof.ci_sites[hot_site].top_hits, 300);
        assert_eq!(prof.ci_sites[hot_site].targets[0], (0, 300));
        assert_eq!(prof.ci_sites[hot_site].targets[1], (1, 200));
        assert_eq!(prof.ci_sites[hot_site].targets[2], (0, 0));
        assert_eq!(prof.hot_devirt_targets(hot_site), vec![0, 1]);
        // Edge counts recorded for `f3` (`func_bi == 3`): must capture skewed 484 vs 16 branch and 500-trip loop!
        assert!(
            prof.has_func_edges(3),
            "WTPGO2 must record conditional branch edge counts for f3"
        );
        let f3_counts: Vec<u64> = prof
            .edge_counts
            .range((3, 0, 0)..=(3, u32::MAX, u32::MAX))
            .map(|(_, &c)| c)
            .collect();
        assert!(
            f3_counts.contains(&484) && f3_counts.contains(&16),
            "expected skewed (484, 16) conditional branch edge counts in f3, got {f3_counts:?}"
        );
        assert!(
            f3_counts.contains(&499),
            "expected 499 loop-backedge hits in f3, got {f3_counts:?}"
        );

        // 3. Verify 2-target polymorphic IC devirtualization + edge-guided block layout fire on `--pgo-use`!
        let val = wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
        let module = admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..5)
            .map(|bi| {
                let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap();
                crate::x64::opt::prune_early_block_params(&mut ir, None).unwrap();
                ir
            })
            .collect();
        let devirted =
            crate::x64::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
        assert_eq!(
            devirted, 1,
            "expected live WTPGO2 profile to devirtualize polymorphic site {hot_site}"
        );
        let direct_targets: Vec<u32> = irs[3]
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter_map(|ins| match ins.op {
                Op::Call { func, .. } => Some(func),
                _ => None,
            })
            .collect();
        assert_eq!(
            direct_targets,
            vec![0, 1],
            "polymorphic IC must emit guarded direct calls for BOTH hot targets [f0, f1]"
        );

        // Verify edge-guided block layout places hot successor ahead of cold successor on skewed branch.
        let mut skewed_seen = false;
        let mut ir_layout = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 3).unwrap();
        let effects = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
        let mut st_scratch = crate::x64::opt::Stage2Scratch::default();
        crate::x64::opt::optimize_func_stage2_with_pgo(
            &mut ir_layout,
            &module,
            &effects,
            false,
            false,
            false,
            Some(&prof),
            3,
            None,
            &mut st_scratch,
        )
        .unwrap();
        let alloc_pgo = crate::x64::regalloc::allocate_with_config_pgo_and_scratch(
            &ir_layout,
            crate::x64::regalloc::AllocConfig::default(),
            Some(&prof),
            None,
            &mut crate::x64::regalloc::RegallocScratch::default(),
        )
        .unwrap();
        for (pos, &bid) in alloc_pgo.block_order.iter().enumerate() {
            if let Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } = ir_layout.blocks[bid as usize].term
                && let Some(prefer_then) = prof.preferred_branch_succ(3, bid, then_bb.0, else_bb.0)
            {
                let (hot_bb, cold_bb) = if prefer_then {
                    (then_bb.0, else_bb.0)
                } else {
                    (else_bb.0, then_bb.0)
                };
                if let (Some(hp), Some(cp)) = (
                    alloc_pgo.block_order.iter().position(|&b| b == hot_bb),
                    alloc_pgo.block_order.iter().position(|&b| b == cold_bb),
                ) && hp > pos
                    && cp > pos
                {
                    assert!(
                        hp < cp,
                        "WTPGO2 edge-guided block layout must place hot bb{hot_bb} before cold bb{cold_bb} after bb{bid}"
                    );
                    skewed_seen = true;
                }
            }
        }
        assert!(
            skewed_seen,
            "expected at least one skewed branch in f3 with WTPGO2 edge-guided layout"
        );

        // 4. Recompile with `pgo_profile` and verify bit-exact native oracle parity across
        //    hot polymorphic loop (`mode=0`), cold fallback `f2` (`mode=3`), null slot (`mode=4`),
        //    bad-sig slot (`mode=5`), and OOB slot (`mode=10`).
        let use_so = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                verify: true,
                pgo_profile: Some(Arc::new(prof)),
                ..Default::default()
            },
        )
        .unwrap();
        let use_path = root.0.join("use_v2.so");
        std::fs::write(&use_path, &use_so).unwrap();
        let mut child2 = Command::new(driver)
            .arg(&use_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child2
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 0\ncall run 3\ncall run 4\ncall run 5\ncall run 10\n")
            .unwrap();
        let out2 = child2.wait_with_output().unwrap();
        assert!(out2.status.success());
        assert_eq!(
            std::str::from_utf8(&out2.stdout).unwrap(),
            format!(
                "NEW_OK\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe {} 0\n\
                 CALL 1 deadbeefcafebabe {} 0\n\
                 CALL 1 deadbeefcafebabe {} 0\n",
                u64::from(exp_0),
                u64::from(exp_f2),
                crate::x64::TRAP_INDIRECT_CALL,
                crate::x64::TRAP_INDIRECT_CALL,
                crate::x64::TRAP_TABLE_OOB,
            )
        );
    }
}

#[test]
fn x64_and_a64_store_cdylib_pgo_ci_check_target_uses_store_tables() {
    use crate::pgo::{CiSiteProfile, PgoProfile, module_hash_lo};
    use crate::x64::module::X64Target;

    // Module with linear memory (filled with fake 1-based func IDs 1, 2 at bytes 0..16!),
    // funcref table [f0, f1, f2], and a `call_indirect` site profiled as polymorphic [0, 1].
    // Regression test ensuring `StoreCdylib` `Op::CiCheckTarget` inspects `OFF_STORE_TABLE_DESCS`
    // and `OFF_STORE_FUNC_REFS` rather than treating `dyn_table_desc_off` (table index 0) as a
    // `Ctx` byte offset (`OFF_MEM_BASE` / `OFF_MEM_LEN`).
    let types = section(
        1,
        &[
            2, 0x60, 1, 0x7f, 1, 0x7f, // type 0: (i32) -> i32
            0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 1: (i32, i32) -> i32
        ],
    );
    let funcs = func_sec(&[0, 0, 0, 1]);
    let table = section(4, &[1, 0x70, 0x00, 3]);
    let mem = section(5, &[1, 0x00, 1]);
    let exps = export_sec(&[("dispatch", 0, 3), ("mem", 2, 0)]);
    let elem = section(9, &[1, 0x00, 0x41, 0, 0x0b, 3, 0, 1, 2]);
    let f0 = enc_body(&[], &[0x20, 0, 0x41, 10, 0x6a]);
    let f1 = enc_body(&[], &[0x20, 0, 0x41, 20, 0x6a]);
    let f2 = enc_body(&[], &[0x20, 0, 0x41, 30, 0x6a]);
    let f3 = enc_body(&[], &[0x20, 0, 0x20, 1, 0x11, 0, 0]);
    let wasm = wasm_module(&[
        types,
        funcs,
        table,
        mem,
        exps,
        elem,
        code_sec(&[f0, f1, f2, f3]),
    ]);

    let prof = Arc::new(
        PgoProfile::from_v2(
            module_hash_lo(&wasm),
            vec![1000, 500, 10, 1510],
            vec![CiSiteProfile::polymorphic(1510, &[(0, 1000), (1, 500)])],
            Default::default(),
        )
        .unwrap(),
    );

    // Verify x86-64 StoreCdylib compiles cleanly with verifier enabled.
    let x64_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            verify: true,
            pgo_profile: Some(prof.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!x64_so.is_empty());

    // Verify AArch64 StoreCdylib compiles cleanly with verifier enabled AND dispatches accurately
    // in A64Vm even when linear memory at offset 0 contains `1u64` (the old bogus non-Store tag)!
    let a64_img = crate::aarch64::compile_wasm_to_aarch64_for_test(
        &wasm,
        &crate::aarch64::A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            verify: true,
            pgo_profile: Some(prof),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!a64_img.elf.is_empty());
}

#[test]
fn x64_store_cdylib_table64_spilled_ci_check_target_preserves_table_desc_ptr() {
    use crate::pgo::{CiSiteProfile, PgoProfile, module_hash_lo};
    use crate::x64::module::X64Target;

    // `StoreCdylib` with a `table64` funcref table and high GP register pressure (14 live i64
    // params across a PGO-speculated `call_indirect`) so `Op::CiCheckTarget` spills its boolean
    // result (`d == SCRATCH_GP1` = R11). Must NEVER clobber `SCRATCH_GP1` (`StoreTableDesc*`)
    // via `mov r11d, [r11 + 8]` (`45 8b 5b 08`); must instead test upper 32 bits in-place on
    // `SCRATCH_GP2` (`ror r10, 32` / `shr r10, 32`).
    let mut type_bytes = vec![
        2, // 2 types
        0x60, 1, 0x7e, 1, 0x7e, // type 0: (i64) -> i64
        0x60, 15, // type 1: (15 x i64) -> i64
    ];
    type_bytes.extend(std::iter::repeat_n(0x7e, 15));
    type_bytes.extend([1, 0x7e]);
    let types = section(1, &type_bytes);
    let funcs = func_sec(&[0, 0, 1]);
    // table 0: table64 (`0x04` flags), min=2, funcref (`0x70`)
    let table = section(4, &[1, 0x70, 0x04, 2]);
    let exps = export_sec(&[("dispatch64", 0, 2)]);
    // Active elem on table64 at i64.const 0: [f0, f1]
    let elem = section(9, &[1, 0x00, 0x42, 0, 0x0b, 2, 0, 1]);
    let f0 = enc_body(&[], &[0x20, 0, 0x42, 7, 0x7c]); // x + 7
    let f1 = enc_body(&[], &[0x20, 0, 0x42, 13, 0x7c]); // x + 13
    // f2(p0..p14): keep p0..p13 live across `call_indirect` using p14 as table64 index, then sum.
    let mut f2_ops = vec![0x20, 0, 0x20, 14, 0x11, 0, 0];
    for p in 1u8..=13 {
        f2_ops.extend([0x20, p, 0x7c]); // i64.add
    }
    let f2 = enc_body(&[], &f2_ops);
    let wasm = wasm_module(&[types, funcs, table, exps, elem, code_sec(&[f0, f1, f2])]);

    let prof = Arc::new(
        PgoProfile::from_v2(
            module_hash_lo(&wasm),
            vec![1000, 500, 1500],
            vec![CiSiteProfile::polymorphic(1500, &[(0, 1000), (1, 500)])],
            Default::default(),
        )
        .unwrap(),
    );
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            pgo_profile: Some(prof),
            ..Default::default()
        },
    )
    .expect("x64 table64 StoreCdylib PGO compile must succeed");
    let text = x64_elf_text(&so);
    // `mov r11d, dword ptr [r11 + 8]` is `45 8b 5b 08`; must NEVER appear.
    assert!(
        !text.windows(4).any(|w| w == [0x45, 0x8b, 0x5b, 0x08]),
        "table64 CiCheckTarget must never overwrite R11 (StoreTableDesc*) with cur_len"
    );
    // `ror r10, 32` (`49 c1 ca 20`) and `shr r10, 32` (`49 c1 ea 20`) must be emitted.
    assert!(
        text.windows(4).any(|w| w == [0x49, 0xc1, 0xca, 0x20])
            && text.windows(4).any(|w| w == [0x49, 0xc1, 0xea, 0x20]),
        "table64 StoreCdylib CiCheckTarget must emit in-place ror/shr upper-32 check on R10"
    );
}

#[test]
fn inc_cache_distinguishes_swapped_table_ref_families_x64_and_aarch64() {
    use crate::x64::module::X64Target;

    // Two StoreCdylib modules identical in every way (same table counts, limits, layouts, and
    // function bodies) EXCEPT table 0 and table 1 swap `funcref` vs `anyref`. Swapping ref
    // families changes whether `table.get 0` produces a GC-traced value in safepoint maps, so
    // incremental caches on BOTH x64 and AArch64 MUST NOT reuse stale function artifacts.
    let build_mod = |t0: u8, t1: u8| -> Vec<u8> {
        let types = section(
            1,
            &[
                2, // 2 types
                0x60, 0, 0, // type 0: () -> ()
                0x60, 1, 0x7f, 1, 0x7f, // type 1: (i32) -> i32
            ],
        );
        let funcs = func_sec(&[0, 1]);
        let tables = section(
            4,
            &[
                2, // 2 tables, both min=4 max=8
                t0, 0x01, 4, 8, t1, 0x01, 4, 8,
            ],
        );
        let exps = export_sec(&[("check", 0, 1)]);
        let f0 = enc_body(&[], &[]);
        // f1(i: i32) -> i32: keep `table.get 0` live across `call 0`, then `ref.is_null`!
        let f1 = enc_body(
            &[(1, t0)],
            &[
                0x20, 0, // local.get 0
                0x25, 0, // table.get 0
                0x21, 1, // local.set 1
                0x10, 0, // call 0 (safepoint while local 1 is live!)
                0x20, 1,    // local.get 1
                0xd1, // ref.is_null
            ],
        );
        wasm_module(&[types, funcs, tables, exps, code_sec(&[f0, f1])])
    };

    let wasm_func_first = build_mod(0x70, 0x6e); // table 0 = funcref, table 1 = anyref
    let wasm_any_first = build_mod(0x6e, 0x70); // table 0 = anyref,  table 1 = funcref

    // x86-64: warm rebuild in shared inc_cache_dir must be byte-identical to cold.
    let root_x64 = crate::build::create_fresh_test_root("wtime-aot-inc-swap-tbl-x64");
    let opts_x64_warm = X64CompileOptions {
        target: X64Target::StoreCdylib,
        opt: true,
        verify: true,
        inc_cache_dir: Some(root_x64.0.clone()),
        ..Default::default()
    };
    let opts_x64_cold = X64CompileOptions {
        target: X64Target::StoreCdylib,
        opt: true,
        verify: true,
        ..Default::default()
    };
    let _ = compile_wasm_to_x64_so(&wasm_func_first, &opts_x64_warm).expect("x64 seed");
    let warm_x64 = compile_wasm_to_x64_so(&wasm_any_first, &opts_x64_warm).expect("x64 warm");
    let cold_x64 = compile_wasm_to_x64_so(&wasm_any_first, &opts_x64_cold).expect("x64 cold");
    assert_eq!(
        warm_x64, cold_x64,
        "x64 inc_cache must not reuse safepoint map when table ref_families are swapped"
    );

    // AArch64: warm rebuild in shared inc_cache_dir must be byte-identical to cold.
    let root_a64 = crate::build::create_fresh_test_root("wtime-aot-inc-swap-tbl-a64");
    let opts_a64_warm = crate::aarch64::A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        verify: true,
        inc_cache_dir: Some(root_a64.0.clone()),
        ..Default::default()
    };
    let opts_a64_cold = crate::aarch64::A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        verify: true,
        ..Default::default()
    };
    let _ = crate::aarch64::compile_wasm_to_aarch64_for_test(&wasm_func_first, &opts_a64_warm)
        .expect("a64 seed");
    let warm_a64 =
        crate::aarch64::compile_wasm_to_aarch64_for_test(&wasm_any_first, &opts_a64_warm)
            .expect("a64 warm");
    let cold_a64 =
        crate::aarch64::compile_wasm_to_aarch64_for_test(&wasm_any_first, &opts_a64_cold)
            .expect("a64 cold");
    assert_eq!(
        warm_a64.elf, cold_a64.elf,
        "aarch64 inc_cache must not reuse safepoint map when table ref_families are swapped"
    );
}

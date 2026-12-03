use wtime_runtime::Value;

use super::emulator::A64Vm;
use super::helpers::{assert_aarch64_image_matches_oracle, verify_disasm_aarch64};
use crate::aarch64::{A64CompileOptions, A64CompiledImage, compile_wasm_to_aarch64_for_test};
use crate::x64::module::{X64Target, x64_validate_features, x64_validate_limits};

#[test]
fn aarch64_incremental_cache_1fn_edit_byte_exact() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    // Build an 8-function module with a small inlinable helper, a br_table jump table,
    // a global effect, and independent sibling functions so a 1-function edit exercises
    // partial reuse, inliner dirty propagation, jump-table caching, and byte-exact linking!
    let make_mod = |edited_const: i32, helper_const: i32| -> Vec<u8> {
        let mut bodies: Vec<Vec<u8>> = Vec::new();
        // f0(x): small helper x + helper_const (inlined into f1)
        let mut b0 = vec![0x20, 0, 0x41];
        leb_i32(&mut b0, helper_const);
        b0.push(0x6a);
        bodies.push(enc_body(&[], &b0));
        // f1(x): calls f0(x) * 3
        bodies.push(enc_body(&[], &[0x20, 0, 0x10, 0, 0x41, 3, 0x6c]));
        // f2(x): br_table switch over 0..3 -> exercises cached jump tables!
        bodies.push(enc_body(
            &[],
            &[
                0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 3, 0, 1, 2, 2, 0x0b,
                0x41, 11, 0x0c, 2, 0x0b, 0x41, 22, 0x0c, 1, 0x0b, 0x41, 33, 0x0b,
            ],
        ));
        // f3..f6: untouched functions
        for k in 0..4i32 {
            let mut bk = vec![0x20, 0, 0x41];
            leb_i32(&mut bk, 100 + k * 7);
            bk.extend_from_slice(&[0x6a, 0x41, 5, 0x6c]);
            bodies.push(enc_body(&[], &bk));
        }
        // f7(x): edited target leaf function
        let mut b7 = vec![0x20, 0, 0x41];
        leb_i32(&mut b7, edited_const);
        b7.push(0x73); // xor
        bodies.push(enc_body(&[], &b7));

        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0; 8]),
            section(5, &[1, 0x01, 1, 2]),
            export_sec(&[
                ("wtime:memory", 2, 0),
                ("f1", 0, 1),
                ("f2", 0, 2),
                ("f7", 0, 7),
            ]),
            code_sec(&bodies),
        ])
    };

    let root = crate::build::create_fresh_test_root("wtime-aot-a64-inc");
    let inc_dir = root.0.join("a64-inc");
    let gen_fp = [0x42u8; 32];

    let w1 = make_mod(17, 5);
    let w2 = make_mod(99, 5); // 1-fn leaf edit (f7)
    let w3 = make_mod(99, 13); // 1-fn inlined-callee edit (f0 -> must recompile f0 + caller f1!)

    // 1. Cold build populates `a64-inc` + `.vidx`.
    let cold_w1_nocache = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let cold_w1_cache = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(cold_w1_nocache.elf, cold_w1_cache.elf);
    assert_eq!(cold_w1_cache.inc_reused_funcs, 0);

    // 2. Warm 1-fn leaf edit (f7): MUST reuse 7/8 functions AND be 100% byte-identical to cold w2!
    let cold_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        warm_w2.inc_reused_funcs, 7,
        "1-fn leaf edit must reuse 7/8 functions"
    );
    assert_eq!(
        warm_w2.elf, cold_w2.elf,
        "a64-inc 1-fn leaf edit must emit 100% byte-identical ELF to cold compile"
    );

    // 3. Warm 1-fn inlined-callee edit (f0 -> invalidates f0 & caller f1, reuses 6/8)!
    let cold_w3 = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w3 = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 4,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        warm_w3.inc_reused_funcs, 6,
        "inlined helper edit must invalidate f0 + caller f1 and reuse 6/8"
    );
    assert_eq!(
        warm_w3.elf, cold_w3.elf,
        "a64-inc inlined-callee edit must emit 100% byte-identical ELF to cold compile"
    );

    // Each policy has its own function cache. A size-mode warm edit must
    // reproduce the cold compiler, including its stricter inlining limits.
    for store_context_restore in [
        crate::x64::StoreContextRestore::Inline,
        crate::x64::StoreContextRestore::Shared,
    ] {
        let options = A64CompileOptions {
            optimize_for_size: true,
            store_context_restore,
            gen_fingerprint: gen_fp,
            inc_cache_dir: Some(inc_dir.clone()),
            ..Default::default()
        };
        let first = compile_wasm_to_aarch64_for_test(&w1, &options).unwrap();
        assert_eq!(first.inc_reused_funcs, 0);
        let warm = compile_wasm_to_aarch64_for_test(&w2, &options).unwrap();
        assert!(warm.inc_reused_funcs > 0);
        let cold = compile_wasm_to_aarch64_for_test(
            &w2,
            &A64CompileOptions {
                inc_cache_dir: None,
                ..options
            },
        )
        .unwrap();
        assert_eq!(cold.elf, warm.elf);
    }

    // 4. Corruption fallback: flip a byte in `a64-inc/*.bin`, verify clean cold fallback & exact ELF!
    for entry in std::fs::read_dir(&inc_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) == Some("bin") {
            let mut bytes = std::fs::read(entry.path()).unwrap();
            bytes[20] ^= 0xff;
            std::fs::write(entry.path(), bytes).unwrap();
        }
    }
    let after_corrupt = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 2,
            inc_cache_dir: Some(inc_dir),
            gen_fingerprint: gen_fp,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(after_corrupt.inc_reused_funcs, 0);
    assert_eq!(after_corrupt.elf, cold_w3.elf);
    let _ = std::fs::remove_dir_all(&root.0);
}

#[test]
fn aarch64_regalloc_enforces_liveness_memory_cap_and_filters_cross_block() {
    use crate::x64::ir::{Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange};
    use crate::x64::module::CompileBudget;

    // Build an IrFunc with 1,025 reachable blocks and 32,768 cross-block SSA values:
    // 1025 * (32768 / 64) * 32 B = 16,793,600 B > MAX_LIVENESS_BYTES (16 MiB).
    // `aarch64::regalloc::allocate` must reject this up front before allocating the bitsets.
    const N_VALS: u32 = 32_768;
    const N_BLOCKS: u32 = 1_025;
    let mut val_tys = Vec::with_capacity(N_VALS as usize * 2);
    let mut blocks = Vec::with_capacity(N_BLOCKS as usize);

    // Block 0 defines N_VALS constants and jumps to block 1.
    let mut b0_insts = Vec::with_capacity(N_VALS as usize);
    for i in 0..N_VALS {
        val_tys.push(Ty::I32);
        b0_insts.push(Inst {
            res: Some(Val(i)),
            op: Op::ConstI32(i as i32),
        });
    }
    blocks.push(Block {
        params: Vec::new(),
        insts: b0_insts,
        term: Term::Jump {
            target: BlockId(1),
            args: ValRange::EMPTY,
        },
        is_loop_header: false,
        preds: 0,
    });

    // Empty forwarding chain 1 -> 2 -> ... -> N_BLOCKS - 1.
    for b in 1..(N_BLOCKS - 1) {
        blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::Jump {
                target: BlockId(b + 1),
                args: ValRange::EMPTY,
            },
            is_loop_header: false,
            preds: 1,
        });
    }

    // Final block folds all N_VALS values so every value is cross-block live.
    let mut last_insts = Vec::with_capacity(N_VALS as usize);
    let mut acc = Val(0);
    for i in 1..N_VALS {
        let next = Val(val_tys.len() as u32);
        val_tys.push(Ty::I32);
        last_insts.push(Inst {
            res: Some(next),
            op: Op::I32Bin(IntBinOp::Add, acc, Val(i)),
        });
        acc = next;
    }
    let val_pool = vec![acc];
    blocks.push(Block {
        params: Vec::new(),
        insts: last_insts,
        term: Term::Return {
            vals: ValRange { start: 0, len: 1 },
        },
        is_loop_header: false,
        preds: 1,
    });

    let ir = IrFunc {
        func_index: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        params: Vec::new(),
        result_tys: vec![Ty::I32],
        val_tys,
        blocks,
        val_pool,
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: false,
        elided_callee_stack_bytes: 0,
        early_pruned: 0,
    };
    let budget = CompileBudget::new(None);
    let err = match super::regalloc::allocate(&ir, Some(&budget)) {
        Ok(_) => panic!("oversized liveness matrix must be rejected"),
        Err(e) => e,
    };
    assert!(
        err.contains("liveness matrix") && err.contains("exceeds cap"),
        "unexpected error: {err}"
    );
}

#[test]
fn aarch64_pgo_gen_and_use_speculative_devirt_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    let f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    let mut f2 = vec![
        0x41, 1, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x41,
    ];
    leb_i32(&mut f2, 100);
    f2.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, 0x20, 2, 0x41, 1, 0x6a, 0x21, 2,
        0x0c, 0, 0x0b, 0x0b, 0x20, 1,
    ]);
    let tbl = vec![1, 0x70, 0x00, 3];
    let elem = vec![1, 0x00, 0x41, 0, 0x0b, 2, 0, 1];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0]),
        section(4, &tbl),
        export_sec(&[("run", 0, 2)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(2, 0x7f)], &f2),
        ]),
    ]);

    // 1. `--pgo-gen` compiles cleanly & disassembles cleanly on AArch64.
    let gen_img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            pgo_gen_path: Some(std::path::PathBuf::from("/tmp/a64-test.wtpgo1")),
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_pgo_gen", &gen_img.elf);

    // 2. `--pgo-use` devirtualizes slot 1 (`f1`), reorders `.text`, disassembles cleanly,
    //    and matches the `wtime-runtime` oracle across hot slot 1, cold slot 0, null slot 2, and OOB slot 7!
    let raw_prof = crate::pgo::PgoProfile {
        n_defs: 3,
        n_ci_sites: 1,
        module_hash_lo: crate::pgo::module_hash_lo(&wasm),
        func_counts: vec![0, 500, 5],
        ci_sites: vec![crate::pgo::CiSiteProfile::monomorphic(500, 500, 1)],
        edge_counts: std::collections::BTreeMap::new(),
        total_func_calls: 0,
        hot_threshold: 0,
        digest: [0; 32],
    }
    .to_bytes();
    let prof = crate::pgo::PgoProfile::parse(&raw_prof).unwrap();
    let use_img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            pgo_use: Some(prof),
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_pgo_use", &use_img.elf);
    let calls = [1, 0, 2, 7].map(|s| ("run", Value::I32(s)));
    assert_aarch64_image_matches_oracle("aarch64 pgo_use", &wasm, &calls, 0, &use_img);
}

#[test]
fn aarch64_wtpgo2_pgo_profile_polymorphic_ic_and_inc_cache_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let f0 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 5, 0x6c, 0x41, 2, 0x6a];
    let f2 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a];
    let f3 = vec![0x20, 0, 0x41, 11, 0x6c, 0x41, 4, 0x6a];
    let f_bad = vec![];
    let dispatch = vec![
        0x41, 1, 0x21, 1, // acc = 1
        0x41, 0, 0x21, 2, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 2, 0x41, 5, 0x4f, 0x0d, 1, // br_if 1 (i >=u 5)
        0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, // acc = call_indirect(acc, slot)
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, 0x0b, 0x0b, 0x20, 1,
    ];
    let tbl = vec![1, 0x70, 0x00, 6];
    let elem = vec![
        2, 0x00, 0x41, 0, 0x0b, 4, 0, 1, 2, 3, 0x00, 0x41, 5, 0x0b, 1, 4,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
        func_sec(&[0, 0, 0, 0, 1, 0]),
        section(4, &tbl),
        export_sec(&[("dispatch", 0, 5)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(&[], &f_bad),
            enc_body(&[(2, 0x7f)], &dispatch),
        ]),
    ]);

    let prof = Arc::new(
        crate::pgo::PgoProfile::from_v2(
            crate::pgo::module_hash_lo(&wasm),
            vec![400, 350, 200, 10, 0, 1000],
            vec![crate::pgo::CiSiteProfile::polymorphic(
                1000,
                &[(2, 420), (0, 330), (1, 200)],
            )],
            BTreeMap::new(),
        )
        .unwrap(),
    );

    let root = crate::build::create_fresh_test_root("wtime-aot-a64-wtpgo2-poly");
    let cache_dir = root.0.join("a64-inc");
    let base_img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            inc_cache_dir: Some(cache_dir.clone()),
            gen_fingerprint: [0x71u8; 32],
            ..Default::default()
        },
    )
    .unwrap();
    let pgo_opts = A64CompileOptions {
        inc_cache_dir: Some(cache_dir),
        gen_fingerprint: [0x71u8; 32],
        pgo_profile: Some(Arc::clone(&prof)),
        ..Default::default()
    };
    let cold_img = compile_wasm_to_aarch64_for_test(&wasm, &pgo_opts).unwrap();
    let warm_img = compile_wasm_to_aarch64_for_test(&wasm, &pgo_opts).unwrap();
    assert_ne!(
        base_img.elf, cold_img.elf,
        "AArch64 pgo_profile must produce distinct ELF & isolated a64-inc cache entry"
    );
    assert_eq!(
        cold_img.elf, warm_img.elf,
        "a64-inc cold vs warm build with pgo_profile must be byte-identical"
    );
    verify_disasm_aarch64("aarch64_wtpgo2_poly", &cold_img.elf);
    let calls = [0, 1, 2, 3, 4, 5, 9].map(|s| ("dispatch", Value::I32(s)));
    assert_aarch64_image_matches_oracle("aarch64 wtpgo2 poly", &wasm, &calls, 0, &cold_img);
}

#[test]
fn aarch64_trap_blocks_share_direct_branch_targets() {
    use crate::x64::ir::{
        Block, BlockId, BrTableData, CmpBranchKind, CmpOp, Inst, Op, Term, Val, ValRange,
        lower_wasm_to_ir_unopt,
    };
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, type_sec, wasm_module};
    use crate::x64::{
        CtxLayout, TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_OOB, TRAP_UNSUPPORTED_ISA,
    };

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = crate::x64::module::admit_x64_module(validated.decoded()).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let mut ir = lower_wasm_to_ir_unopt(validated.decoded(), &module, 0).unwrap();
    let empty = ValRange::EMPTY;
    let edge = |target| (BlockId(target), empty);
    let block = |insts, term, preds| Block {
        params: Vec::new(),
        insts,
        term,
        is_loop_header: false,
        preds,
    };
    let traps = [
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_UNSUPPORTED_ISA,
    ];
    ir.blocks = vec![
        block(
            vec![],
            Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::Eq, 7),
                a: Val(0),
                b: Val(0),
                then_bb: BlockId(4),
                then_args: empty,
                else_bb: BlockId(1),
                else_args: empty,
            },
            0,
        ),
        block(
            vec![],
            Term::BranchIf {
                cond: Val(1),
                then_bb: BlockId(3),
                then_args: empty,
                else_bb: BlockId(2),
                else_args: empty,
            },
            1,
        ),
        block(
            vec![],
            Term::Jump {
                target: BlockId(5),
                args: empty,
            },
            1,
        ),
        block(
            vec![],
            Term::BrTable {
                idx: Val(0),
                table_idx: 0,
            },
            1,
        ),
    ];
    ir.blocks[0].params.clone_from(&ir.params);
    ir.blocks.extend(traps.iter().enumerate().map(|(i, &code)| {
        block(
            vec![Inst {
                res: None,
                op: Op::Trap(code),
            }],
            Term::Unreachable,
            if i < 2 { 2 } else { 1 },
        )
    }));
    ir.br_tables = vec![BrTableData {
        targets: (4..10).map(edge).collect(),
        default: edge(10),
        unique_edges: (4..=10).map(edge).collect(),
    }];
    crate::x64::verify::verify_ir(&ir, &module).unwrap();
    let alloc = super::regalloc::allocate(&ir, None).unwrap();
    let mut asm = super::lower::lower_ir_to_aarch64(&ir, &alloc, &layout, &module).unwrap();

    let mov_trap = |code| 0x5280_0010 | (u32::from(code) << 5); // mov w16, #code
    eprintln!("trap fixture function .text: {} bytes", asm.code.len());
    for code in [
        TRAP_INDIRECT_CALL,
        TRAP_DIV_ZERO,
        TRAP_OOB,
        TRAP_UNSUPPORTED_ISA,
    ] {
        assert_eq!(
            asm.code
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&w| u32::from_le_bytes(w) == mov_trap(code))
                .count(),
            1,
            "expected one stub for trap {code}",
        );
    }

    assert!(asm.code.len() <= 84, "trap dispatch grew beyond 84 bytes");

    let text_vaddr = 0x10000;
    let rodata_vaddr = 0x20000;
    asm.patch_jump_tables(text_vaddr, rodata_vaddr).unwrap();
    let jt_off = asm.jump_tables[0].rodata_off;
    let jt_vaddr = rodata_vaddr + u64::from(jt_off);
    for (i, &code) in traps[..6].iter().enumerate() {
        let off = jt_off as usize + i * 4;
        let rel = i32::from_le_bytes(asm.local_rodata[off..off + 4].try_into().unwrap());
        let target = (jt_vaddr.wrapping_add_signed(i64::from(rel)) - text_vaddr) as usize;
        assert_eq!(
            u32::from_le_bytes(asm.code[target..target + 4].try_into().unwrap()),
            mov_trap(code)
        );
    }
    super::asm::patch_a64_relocs(
        &mut asm.code,
        text_vaddr,
        0,
        &asm.relocs,
        |target| match target {
            super::asm::A64RelocTarget::LocalRodata(off) => Ok(rodata_vaddr + u64::from(off)),
            _ => panic!("unexpected relocation {target:?}"),
        },
    )
    .unwrap();
    let mut vm = A64Vm::new(&A64CompiledImage {
        elf: Vec::new(),
        text_vaddr,
        text: asm.code,
        rodata_vaddr,
        rodata: asm.local_rodata,
        export_vaddrs: Vec::new(),
        entry_vaddr: None,
        inc_reused_funcs: 0,
    });
    let cases = traps
        .iter()
        .enumerate()
        .map(|(i, &code)| (i as u64, 1, code));
    for (index, use_table, code) in cases.chain([(7, 1, TRAP_INDIRECT_CALL), (0, 0, TRAP_DIV_ZERO)])
    {
        vm.x[0] = index;
        vm.x[1] = use_table;
        vm.run_until_ret(text_vaddr, 100).unwrap();
        assert_eq!(vm.x[16], u64::from(code), "inputs ({index}, {use_table})");
    }

    // A pure trap at entry still needs executable code at the function start.
    ir.blocks.truncate(1);
    ir.blocks[0].insts = vec![Inst {
        res: None,
        op: Op::Trap(TRAP_DIV_ZERO),
    }];
    ir.blocks[0].term = Term::Unreachable;
    ir.br_tables.clear();
    let alloc = super::regalloc::allocate(&ir, None).unwrap();
    let entry = super::lower::lower_ir_to_aarch64(&ir, &alloc, &layout, &module).unwrap();
    vm.write_bytes(text_vaddr, &entry.code).unwrap();
    vm.run_until_ret(text_vaddr, 100).unwrap();
    assert_eq!(vm.x[16], u64::from(TRAP_DIV_ZERO));
}

#[test]
fn aarch64_fp_linear_density_avoids_spilling_short_fp_chains() {
    use super::regalloc::{A64Loc, allocate};
    use crate::x64::{
        ir::lower_wasm_to_ir,
        module::admit_x64_module,
        tests_unit::{enc_body, export_sec, func_sec, section, wasm_module},
        verify::verify_ir,
    };
    // Keep 32 FP inputs live across three independent multiply/add chains.
    let mut body: Vec<u8> = Vec::new();
    // Params: l0..l31 = 32 f32 values. Compute 3 dot-product sums using l0..l11 against l12..l15,
    // then add all 16 original params at the end so every param stays live across the chain.
    // sum0 = l0*l12 + l1*l13 + l2*l14 + l3*l15
    // sum1 = l4*l12 + l5*l13 + l6*l14 + l7*l15
    // sum2 = l8*l12 + l9*l13 + l10*l14 + l11*l15
    for base in [0u8, 4, 8] {
        body.extend_from_slice(&[
            0x20,
            base,
            0x20,
            12,
            0x94, // f32.mul
            0x20,
            base + 1,
            0x20,
            13,
            0x94,
            0x92, // f32.add
            0x20,
            base + 2,
            0x20,
            14,
            0x94,
            0x92,
            0x20,
            base + 3,
            0x20,
            15,
            0x94,
            0x92,
            0x21,
            32 + (base / 4), // local.set sum_k
        ]);
    }
    // Keep all 32 params live past the chains by folding them into the return value.
    body.extend_from_slice(&[0x20, 32, 0x20, 33, 0x92, 0x20, 34, 0x92]);
    for p in 0..32u8 {
        body.extend_from_slice(&[0x20, p, 0x92]);
    }

    let mut ty_body = vec![1u8, 0x60, 32];
    ty_body.extend(std::iter::repeat_n(0x7du8, 32));
    ty_body.extend_from_slice(&[1, 0x7d]);
    let mut code = vec![1u8];
    code.extend_from_slice(&enc_body(&[(3, 0x7d)], &body));
    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0]),
        export_sec(&[("compose", 0, 0)]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let alloc = allocate(&ir, None).unwrap();
    assert!(
        ir.params
            .iter()
            .any(|v| matches!(alloc.locs[v.0 as usize], A64Loc::Spill(_)))
    );
    for v in ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| i.res)
    {
        if ir.val_tys[v.0 as usize].is_fp() {
            assert!(matches!(alloc.locs[v.0 as usize], A64Loc::Fp(_)));
        }
    }
}

#[test]
fn aarch64_optimize_for_size_suppresses_stage2_expansion_and_matches_oracle() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };

    // 1. Counted-trip loop unrolling fixture (`stage9_loop_opt`):
    //    `optimize_for_size: true` must suppress Stage 2 loop unrolling, shrink `.text`,
    //    disassemble cleanly, and match the `wtime-runtime` oracle bit-for-bit.
    let loop_wasm = crate::x64::tests_oracle::build_stage9_loop_opt_test_wasm();
    let speed_loop = compile_wasm_to_aarch64_for_test(
        &loop_wasm,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            optimize_for_size: false,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let size_loop = compile_wasm_to_aarch64_for_test(
        &loop_wasm,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            optimize_for_size: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!(
        "aarch64 loop fixture .text: speed={} B, size={} B (delta={} B)",
        speed_loop.text.len(),
        size_loop.text.len(),
        speed_loop.text.len() as isize - size_loop.text.len() as isize
    );
    assert!(
        size_loop.text.len() < speed_loop.text.len(),
        "optimize_for_size must shrink AArch64 loop .text (speed={} B, size={} B)",
        speed_loop.text.len(),
        size_loop.text.len()
    );
    verify_disasm_aarch64("a64_opt_size_loop_speed", &speed_loop.elf);
    verify_disasm_aarch64("a64_opt_size_loop_size", &size_loop.elf);
    let loop_calls = [
        ("euclid32", Value::I32(-13)),
        ("euclid32", Value::I32(7)),
        ("euclid64", Value::I64(-100)),
        ("stencil3x3", Value::I32(19)),
        ("unroll_edge", Value::I32(2)),
        ("unroll_edge", Value::I32(9)),
    ];
    assert_aarch64_image_matches_oracle(
        "a64_size_loop_speed",
        &loop_wasm,
        &loop_calls,
        0,
        &speed_loop,
    );
    assert_aarch64_image_matches_oracle(
        "a64_size_loop_size",
        &loop_wasm,
        &loop_calls,
        0,
        &size_loop,
    );

    // 2. SLP 4-lane f64 load/add/mul/store fixture: verify Stage 2 SLP packing (`pack_slp_loads` /
    //    `slp_fuse_f64x4`) is active in Speed mode and suppressed in Size mode while preserving
    //    exact oracle output.
    let mut slp_body = Vec::new();
    // Seed 8 f64s at [0..64] and [64..128], then do 4 contiguous f64 lanes: dst[i] = a[i] * b[i] + a[i].
    for i in 0..8u32 {
        // mem[i*8] = f64(seed + i + 1)
        slp_body.extend_from_slice(&[0x41]);
        crate::x64::tests_unit::leb_i32(&mut slp_body, (i * 8) as i32);
        slp_body.extend_from_slice(&[0x20, 0, 0x41]);
        crate::x64::tests_unit::leb_i32(&mut slp_body, (i + 1) as i32);
        slp_body.extend_from_slice(&[0x6a, 0xb7, 0x39, 3, 0]);
        // mem[64 + i*8] = f64(seed * 3 + i + 2)
        slp_body.extend_from_slice(&[0x41]);
        crate::x64::tests_unit::leb_i32(&mut slp_body, (64 + i * 8) as i32);
        slp_body.extend_from_slice(&[0x20, 0, 0x41, 3, 0x6c, 0x41]);
        crate::x64::tests_unit::leb_i32(&mut slp_body, (i + 2) as i32);
        slp_body.extend_from_slice(&[0x6a, 0xb7, 0x39, 3, 0]);
    }
    // Loop 0..2 over 4-lane f64 blocks:
    //   for k in 0..2: base = k * 32; for lane in 0..4: mem[128+base+lane*8] = mem[base+lane*8]*mem[64+base+lane*8] + mem[base+lane*8]
    slp_body.extend_from_slice(&[0x41, 0, 0x21, 1, 0x03, 0x40]); // k=0; loop
    slp_body.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x21, 2]); // base = k << 5
    for lane in 0..4u32 {
        let off = lane * 8;
        slp_body.extend_from_slice(&[0x20, 2, 0x20, 2, 0x2b, 3]);
        crate::x64::tests_unit::leb_u32(&mut slp_body, off);
        slp_body.extend_from_slice(&[0x20, 2, 0x2b, 3]);
        crate::x64::tests_unit::leb_u32(&mut slp_body, 64 + off);
        slp_body.extend_from_slice(&[0xa2, 0x20, 2, 0x2b, 3]);
        crate::x64::tests_unit::leb_u32(&mut slp_body, off);
        slp_body.extend_from_slice(&[0xa0, 0x39, 3]);
        crate::x64::tests_unit::leb_u32(&mut slp_body, 128 + off);
    }
    slp_body.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 2, 0x48, 0x0d, 0, 0x0b,
    ]);
    // Return trunc_s(mem[128] + mem[152] + mem[184])
    for (idx, off) in [128u32, 152, 184].into_iter().enumerate() {
        slp_body.extend_from_slice(&[0x41, 0, 0x2b, 3]);
        crate::x64::tests_unit::leb_u32(&mut slp_body, off);
        if idx > 0 {
            slp_body.push(0xa0); // f64.add
        }
    }
    slp_body.push(0xaa); // i32.trunc_f64_s
    let slp_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("run_slp", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(2, 0x7f)], &slp_body)]),
    ]);

    // Check IR directly to prove Stage 2 suppresses SLP packing and loop unrolling in Size mode.
    let val = wtime_validate::validate(&slp_wasm, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut ir_speed = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let mut ir_size = ir_speed.try_clone().unwrap();
    let eff =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir_speed), &module, None)
            .unwrap();
    let mut sc = crate::x64::opt::Stage2Scratch::default();
    crate::x64::opt::optimize_func_stage2_with_size(
        &mut ir_speed,
        &module,
        &eff,
        false,
        false,
        None,
        &mut sc,
    )
    .unwrap();
    crate::x64::opt::optimize_func_stage2_with_size(
        &mut ir_size,
        &module,
        &eff,
        false,
        true,
        None,
        &mut sc,
    )
    .unwrap();
    let has_slp = |ir: &crate::x64::ir::IrFunc| {
        ir.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i.op,
                crate::x64::ir::Op::F64x4BinMem { .. }
                    | crate::x64::ir::Op::SlpWideChain { .. }
                    | crate::x64::ir::Op::Load {
                        kind: crate::x64::ir::LoadKind::V128,
                        ..
                    }
                    | crate::x64::ir::Op::Store {
                        kind: crate::x64::ir::StoreKind::V128,
                        ..
                    }
            )
        })
    };
    assert!(
        has_slp(&ir_speed) || ir_speed.blocks.len() != ir_size.blocks.len(),
        "expected Speed mode to apply SLP/unroll expansion on slp_wasm"
    );
    assert!(
        !has_slp(&ir_size),
        "Size mode must suppress Stage 2 SLP vector packing on slp_wasm"
    );

    let speed_slp = compile_wasm_to_aarch64_for_test(
        &slp_wasm,
        &A64CompileOptions {
            optimize_for_size: false,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let size_slp = compile_wasm_to_aarch64_for_test(
        &slp_wasm,
        &A64CompileOptions {
            optimize_for_size: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!(
        "aarch64 slp/loop fixture .text: speed={} B, size={} B",
        speed_slp.text.len(),
        size_slp.text.len()
    );
    verify_disasm_aarch64("a64_opt_size_slp_speed", &speed_slp.elf);
    verify_disasm_aarch64("a64_opt_size_slp_size", &size_slp.elf);
    let slp_calls = [("run_slp", Value::I32(3)), ("run_slp", Value::I32(11))];
    assert_aarch64_image_matches_oracle(
        "a64_size_slp_speed",
        &slp_wasm,
        &slp_calls,
        256,
        &speed_slp,
    );
    assert_aarch64_image_matches_oracle("a64_size_slp_size", &slp_wasm, &slp_calls, 256, &size_slp);
}

#[test]
fn aarch64_store_cdylib_incremental_cache_parity_delta_vidx_gc_and_isolation() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, leb_i32, leb_u32, section, type_sec,
        wasm_module,
    };
    use crate::x64::{
        NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite, NativeStartupFunction,
        NativeStartupPlan, StoreContextRestore,
    };

    let count_ext = |dir: &std::path::Path, ext: &str| -> usize {
        std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some(ext))
            .count()
    };

    // --- Part A: Non-GC StoreCdylib with import, call_indirect, local calls, br_table,
    //     and a context-switch tail-call transition across Speed/Size x Inline/Shared ---
    let make_store_mod = |leaf_k: i32, helper_k: i32, tail_switch_indirect: bool| -> Vec<u8> {
        // Import 0: env.bump (i32) -> i32
        let mut imp = vec![1u8];
        enc_str(&mut imp, "env");
        enc_str(&mut imp, "bump");
        imp.extend_from_slice(&[0x00, 0]);

        // Defined functions (indices 1..=8, def ordinals 0..=7):
        let mut bodies: Vec<Vec<u8>> = Vec::new();
        // d0 (f1): local callee; switches to return_call_indirect when `tail_switch_indirect`!
        if tail_switch_indirect {
            bodies.push(enc_body(&[], &[0x20, 0, 0x41, 0, 0x13, 0, 0]));
        } else {
            let mut b = vec![0x20, 0, 0x41];
            leb_i32(&mut b, helper_k);
            b.push(0x6a);
            bodies.push(enc_body(&[], &b));
        }
        // d1 (f2): calls local f1 directly + calls import f0 + reads global 0
        bodies.push(enc_body(
            &[],
            &[0x20, 0, 0x10, 1, 0x20, 0, 0x10, 0, 0x6a, 0x23, 0, 0x6a],
        ));
        // d2 (f3): br_table switch (tests cached jump tables in StoreCdylib)
        bodies.push(enc_body(
            &[],
            &[
                0x02, 0x7f, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 3, 0, 1, 2, 2, 0x0b,
                0x41, 13, 0x0c, 2, 0x0b, 0x41, 27, 0x0c, 1, 0x0b, 0x41, 41, 0x0b,
            ],
        ));
        // d3 (f4): calls f1 directly (no import/indirect of its own -> sensitive to f1's ctx-switch!)
        bodies.push(enc_body(&[], &[0x20, 0, 0x10, 1, 0x41, 7, 0x6a]));
        // d4..d6 (f5..f7): untouched sibling functions
        for k in 0..3i32 {
            let mut bk = vec![0x20, 0, 0x41];
            leb_i32(&mut bk, 50 + k * 11);
            bk.extend_from_slice(&[0x6a, 0x41, 3, 0x6c]);
            bodies.push(enc_body(&[], &bk));
        }
        // d7 (f8): edited leaf function + call_indirect
        let mut b7 = vec![0x20, 0, 0x41, 0, 0x11, 0, 0, 0x41];
        leb_i32(&mut b7, leaf_k);
        b7.push(0x73);
        bodies.push(enc_body(&[], &b7));

        let tbl = vec![1, 0x70, 0x00, 2]; // table 0 funcref min=2
        let elem = vec![1, 0x00, 0x41, 0, 0x0b, 2, 5, 6]; // slots 0=f5, 1=f6
        let glob = vec![1, 0x7f, 1, 0x41, 10, 0x0b]; // mut i32 global 0
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            section(2, &imp),
            func_sec(&[0; 8]),
            section(4, &tbl),
            section(5, &[1, 0x01, 1, 2]),
            section(6, &glob),
            export_sec(&[
                ("memory", 2, 0),
                ("run", 0, 2),
                ("sw", 0, 3),
                ("local_call", 0, 4),
                ("leaf", 0, 8),
            ]),
            section(9, &elem),
            code_sec(&bodies),
        ])
    };

    let root = crate::build::create_fresh_test_root("wtime-aot-a64-store-inc");
    let inc_dir = root.0.join("a64-inc");
    let gen_fp = [0x99u8; 32];

    let s_v1 = make_store_mod(17, 5, false);
    let s_v2 = make_store_mod(42, 5, false); // 1-fn leaf edit (d7)
    let s_v3 = make_store_mod(99, 5, false); // 2nd 1-fn edit on top of .delta!
    let s_v4 = make_store_mod(99, 5, true); // d0 flips to return_call_indirect -> invalidates d1 & d3!

    for optimize_for_size in [false, true] {
        for restore in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
            let base_opts = A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: true,
                optimize_for_size,
                store_context_restore: restore,
                verify: true,
                jobs: 4,
                inc_cache_dir: Some(inc_dir.clone()),
                gen_fingerprint: gen_fp,
                ..Default::default()
            };
            let cold_opts = A64CompileOptions {
                inc_cache_dir: None,
                ..base_opts.clone()
            };

            // 1. Cold build populates .bin + .vidx and matches uncached cold build byte-for-byte.
            let cold_v1 = compile_wasm_to_aarch64_for_test(&s_v1, &cold_opts).unwrap();
            let pop_v1 = compile_wasm_to_aarch64_for_test(&s_v1, &base_opts).unwrap();
            assert_eq!(pop_v1.inc_reused_funcs, 0);
            assert_eq!(
                pop_v1.elf, cold_v1.elf,
                "StoreCdylib cold cached vs uncached mismatch (size={optimize_for_size}, restore={restore:?})"
            );
            verify_disasm_aarch64("a64_store_inc_v1", &pop_v1.elf);

            // 2. Identical rebuild hits 100% cache reuse fast path (8/8).
            let hit_v1 = compile_wasm_to_aarch64_for_test(&s_v1, &base_opts).unwrap();
            assert_eq!(hit_v1.inc_reused_funcs, 8);
            assert_eq!(hit_v1.elf, cold_v1.elf);

            // 3. 1-fn leaf edit -> reuses 7/8, writes compact .delta, 100% byte-identical ELF!
            let cold_v2 = compile_wasm_to_aarch64_for_test(&s_v2, &cold_opts).unwrap();
            let warm_v2 = compile_wasm_to_aarch64_for_test(&s_v2, &base_opts).unwrap();
            assert_eq!(
                warm_v2.inc_reused_funcs, 7,
                "StoreCdylib 1-fn leaf edit must reuse 7/8 (size={optimize_for_size}, restore={restore:?})"
            );
            assert_eq!(
                warm_v2.elf, cold_v2.elf,
                "StoreCdylib 1-fn leaf edit must match cold ELF byte-for-byte (size={optimize_for_size}, restore={restore:?})"
            );
            assert!(
                count_ext(&inc_dir, "delta") >= 1,
                "expected compact .delta sidecar in a64-inc"
            );
            assert!(
                count_ext(&inc_dir, "vidx") >= 1,
                "expected .vidx index in a64-inc"
            );

            // 4. Second 1-fn edit on top of .delta -> overlays .delta, reuses 7/8, 100% byte-identical ELF!
            let cold_v3 = compile_wasm_to_aarch64_for_test(&s_v3, &cold_opts).unwrap();
            let warm_v3 = compile_wasm_to_aarch64_for_test(&s_v3, &base_opts).unwrap();
            assert_eq!(warm_v3.inc_reused_funcs, 7);
            assert_eq!(
                warm_v3.elf, cold_v3.elf,
                "StoreCdylib 2nd edit over .delta must match cold ELF byte-for-byte"
            );

            // 5. Context-switch transition: d0 becomes return_call_indirect -> callers MUST recompile!
            let cold_v4 = compile_wasm_to_aarch64_for_test(&s_v4, &cold_opts).unwrap();
            let warm_v4 = compile_wasm_to_aarch64_for_test(&s_v4, &base_opts).unwrap();
            assert!(
                warm_v4.inc_reused_funcs >= 4,
                "untouched sibling functions must still be reused on ctx-switch edit (got {})",
                warm_v4.inc_reused_funcs
            );
            assert_eq!(
                warm_v4.elf, cold_v4.elf,
                "StoreCdylib context-switch edit must match cold ELF byte-for-byte (size={optimize_for_size}, restore={restore:?})"
            );
            verify_disasm_aarch64("a64_store_inc_v4", &warm_v4.elf);
        }
    }

    // Corrupt all `.delta` files and confirm clean fallback to base `.bin` + exact cold ELF parity!
    let mut corrupted_deltas = 0usize;
    for entry in std::fs::read_dir(&inc_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("delta") {
            let mut bytes = std::fs::read(entry.path()).unwrap();
            bytes[10] ^= 0xff;
            std::fs::write(entry.path(), bytes).unwrap();
            corrupted_deltas += 1;
        }
    }
    assert!(
        corrupted_deltas >= 4,
        "expected 4 distinct mode .delta files"
    );
    let recover_opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        optimize_for_size: true,
        store_context_restore: StoreContextRestore::Shared,
        verify: true,
        jobs: 2,
        inc_cache_dir: Some(inc_dir.clone()),
        gen_fingerprint: gen_fp,
        ..Default::default()
    };
    let cold_recover = compile_wasm_to_aarch64_for_test(
        &s_v4,
        &A64CompileOptions {
            inc_cache_dir: None,
            ..recover_opts.clone()
        },
    )
    .unwrap();
    let warm_recover = compile_wasm_to_aarch64_for_test(&s_v4, &recover_opts).unwrap();
    assert_eq!(warm_recover.elf, cold_recover.elf);

    // --- Part B: Cache isolation for verify: true vs verify: false and GC heap sizing ---
    let bins_before_verify_false = count_ext(&inc_dir, "bin");
    let vidx_before_verify_false = count_ext(&inc_dir, "vidx");
    let verify_false_opts = A64CompileOptions {
        verify: false,
        ..recover_opts.clone()
    };
    let vf_first = compile_wasm_to_aarch64_for_test(&s_v4, &verify_false_opts).unwrap();
    assert_eq!(
        vf_first.inc_reused_funcs, 0,
        "verify:false must NOT reuse verify:true cache entry"
    );
    assert_eq!(vf_first.elf, cold_recover.elf);
    assert_eq!(
        count_ext(&inc_dir, "bin"),
        bins_before_verify_false + 1,
        "verify:false must create a separate .bin cache entry"
    );
    assert_eq!(
        count_ext(&inc_dir, "vidx"),
        vidx_before_verify_false + 1,
        "verify:false must create a separate .vidx cache entry"
    );
    let vf_second = compile_wasm_to_aarch64_for_test(&s_v4, &verify_false_opts).unwrap();
    assert_eq!(vf_second.inc_reused_funcs, 8);
    assert_eq!(vf_second.elf, cold_recover.elf);

    // --- Part C: WasmGC StoreCdylib with safepoints + HELPER_STORE_BUMP shared allocation ---
    let make_gc_store_mod = |edited_field: i32| -> Vec<u8> {
        // Type 0: struct { (mut i32), (ref null 0) }
        // Type 1: array (mut i32)
        // Type 2: func (i32) -> i32
        let types = section(
            1,
            &[
                3, 0x5f, 2, 0x7f, 1, 0x63, 0, 1, // struct 0
                0x5e, 0x7f, 1, // array 1
                0x60, 1, 0x7f, 1, 0x7f, // func (i32) -> i32
            ],
        );
        // Helper to build a GC-allocating function with live traced refs across multiple safepoints
        // (hits HELPER_STORE_BUMP in Size mode and with >= 8 fixed allocs in Speed mode!).
        let make_gc_body = |seed: i32| -> Vec<u8> {
            let mut b = vec![
                1, 1, 0x63, 0, // 1 local of (ref null 0)
            ];
            // Create initial struct -> local 1
            b.push(0x41);
            leb_i32(&mut b, seed);
            b.extend_from_slice(&[0xd0, 0, 0xfb, 0, 0, 0x21, 1]); // struct.new 0 (seed, null)
            // Chain 8 more struct.new allocations keeping local 1 live across each safepoint!
            for k in 1..=8i32 {
                b.push(0x20);
                b.push(0);
                b.push(0x41);
                leb_i32(&mut b, seed + k);
                b.extend_from_slice(&[0x6a, 0x20, 1, 0xfb, 0, 0, 0x21, 1]);
            }
            // Also allocate an array and read its len + struct field 0
            b.extend_from_slice(&[
                0x41, 7, 0x41, 4, 0xfb, 6, 1, 0xfb, 0x0f, // array.new 1 (7, 4); array.len
                0x20, 1, 0xfb, 2, 0, 0, // struct.get 0 0
                0x6a, 0x0b, // add; end
            ]);
            let mut enc = Vec::new();
            leb_u32(&mut enc, b.len() as u32);
            enc.extend_from_slice(&b);
            enc
        };
        let mut bodies = Vec::new();
        // d0..d4: 5 untouched GC functions with safepoints & HELPER_STORE_BUMP relocs
        for k in 0..5i32 {
            bodies.push(make_gc_body(10 + k * 13));
        }
        // d5: edited GC function
        bodies.push(make_gc_body(edited_field));
        wasm_module(&[
            types,
            func_sec(&[2; 6]),
            export_sec(&[("g0", 0, 0), ("g5", 0, 5)]),
            code_sec(&bodies),
        ])
    };

    let gc_v1 = make_gc_store_mod(100);
    let gc_v2 = make_gc_store_mod(250);
    let gc_inc_dir = root.0.join("a64-gc-inc");
    for optimize_for_size in [false, true] {
        for restore in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
            let gc_opts = A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: true,
                optimize_for_size,
                store_context_restore: restore,
                verify: false,
                jobs: 4,
                inc_cache_dir: Some(gc_inc_dir.clone()),
                gen_fingerprint: gen_fp,
                gc_initial_heap_bytes: 64 * 1024,
                gc_max_heap_bytes: 1024 * 1024,
                ..Default::default()
            };
            let gc_cold_opts = A64CompileOptions {
                inc_cache_dir: None,
                ..gc_opts.clone()
            };
            let cold_gc1 = compile_wasm_to_aarch64_for_test(&gc_v1, &gc_cold_opts).unwrap();
            let pop_gc1 = compile_wasm_to_aarch64_for_test(&gc_v1, &gc_opts).unwrap();
            assert_eq!(pop_gc1.inc_reused_funcs, 0);
            assert_eq!(pop_gc1.elf, cold_gc1.elf);

            let cold_gc2 = compile_wasm_to_aarch64_for_test(&gc_v2, &gc_cold_opts).unwrap();
            let warm_gc2 = compile_wasm_to_aarch64_for_test(&gc_v2, &gc_opts).unwrap();
            assert_eq!(
                warm_gc2.inc_reused_funcs, 5,
                "WasmGC 1-fn edit must reuse 5/6 functions (size={optimize_for_size}, restore={restore:?})"
            );
            assert_eq!(
                warm_gc2.elf, cold_gc2.elf,
                "WasmGC 1-fn edit must match cold ELF byte-for-byte including safepoint table! (size={optimize_for_size}, restore={restore:?})"
            );
            verify_disasm_aarch64("a64_store_gc_inc_v2", &warm_gc2.elf);
        }
    }
    // Verify changing GC heap sizing isolates cache entries!
    let gc_other_heap = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        optimize_for_size: false,
        store_context_restore: StoreContextRestore::Inline,
        verify: false,
        jobs: 2,
        inc_cache_dir: Some(gc_inc_dir.clone()),
        gen_fingerprint: gen_fp,
        gc_initial_heap_bytes: 128 * 1024,
        gc_max_heap_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    let heap_miss = compile_wasm_to_aarch64_for_test(&gc_v2, &gc_other_heap).unwrap();
    assert_eq!(
        heap_miss.inc_reused_funcs, 0,
        "different gc_initial_heap_bytes/gc_max_heap_bytes must not collide in cache"
    );

    // --- Part D: startup layout and outline plans bypass incremental cache safely ---
    // Build a StoreCdylib GC module where d0 & d1 have non-trivial calls + arithmetic chains
    // (`has_calls == true` even with `optimize: true`) so both startup splitting AND real outlining run!
    // Keep `leaf` un-inlinable via a small loop so d0 & d1 retain real `bl` calls and saved LR.
    let mut leaf_ops = vec![0x41, 0, 0x21, 1, 0x03, 0x40];
    leaf_ops.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a, 0x21, 0]);
    leaf_ops.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 4, 0x48, 0x0d, 0, 0x0b, 0x20, 0,
    ]);
    let leaf_b = enc_body(&[(1, 0x7f)], &leaf_ops);
    let mut gc_ops = vec![0x20, 0, 0x10, 2]; // call leaf -> saves LR!
    // Alternating add/xor with param 0 is non-foldable and emits whitelisted outlineable words.
    for k in 0..12 {
        gc_ops.extend_from_slice(&[0x20, 0, if k % 2 == 0 { 0x6a } else { 0x73 }]);
    }
    // Keep a struct allocation escaping via global 0 so GC safepoints are also present!
    gc_ops.extend_from_slice(&[0xfb, 0, 0, 0x24, 0, 0x23, 0, 0xfb, 2, 0, 0]);
    let gc_b = enc_body(&[], &gc_ops);
    let startup_wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        section(6, &[1, 0x63, 0, 1, 0xd0, 0, 0x0b]), // mut (ref null 0) global 0
        export_sec(&[("a", 0, 0), ("b", 0, 1), ("leaf", 0, 2)]),
        code_sec(&[gc_b.clone(), gc_b, leaf_b]),
    ]);
    let st_cache_dir = root.0.join("a64-startup-bypass");
    let st_opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        jobs: 2,
        inc_cache_dir: Some(st_cache_dir.clone()),
        gen_fingerprint: gen_fp,
        ..Default::default()
    };
    let st_uncached = A64CompileOptions {
        inc_cache_dir: None,
        ..st_opts.clone()
    };
    // Populate normal cache first.
    let normal_cold = compile_wasm_to_aarch64_for_test(&startup_wasm, &st_uncached).unwrap();
    let normal_pop = compile_wasm_to_aarch64_for_test(&startup_wasm, &st_opts).unwrap();
    assert_eq!(normal_pop.elf, normal_cold.elf);
    let snapshot_dir = |dir: &std::path::Path| -> Vec<(String, Vec<u8>)> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    };
    let before_bypass = snapshot_dir(&st_cache_dir);
    assert!(!before_bypass.is_empty());

    // 1. Startup capture (`startup: None`) with `inc_cache_dir: Some(...)` must bypass cache cleanly.
    let (st_cap_cached, layout_cached) =
        super::compile_wasm_to_aarch64_so_with_startup_layout(&startup_wasm, &st_opts, &[], None)
            .unwrap();
    let (st_cap_cold, _) = super::compile_wasm_to_aarch64_so_with_startup_layout(
        &startup_wasm,
        &st_uncached,
        &[],
        None,
    )
    .unwrap();
    assert_eq!(st_cap_cached, st_cap_cold);

    // 2. Active `NativeStartupPlan` with `inc_cache_dir: Some(...)` must bypass cache cleanly.
    let st_plan = NativeStartupPlan::new(
        crate::sha256::digest(&startup_wasm),
        vec![NativeStartupFunction {
            defined_ordinal: 0,
            block_count: layout_cached.functions[0].blocks.len() as u32,
            hot_blocks: vec![0],
        }],
        false,
    )
    .unwrap();
    let (st_split_cached, _) = super::compile_wasm_to_aarch64_so_with_startup_layout(
        &startup_wasm,
        &st_opts,
        &[],
        Some(&st_plan),
    )
    .unwrap();
    let (st_split_cold, _) = super::compile_wasm_to_aarch64_so_with_startup_layout(
        &startup_wasm,
        &st_uncached,
        &[],
        Some(&st_plan),
    )
    .unwrap();
    assert_eq!(st_split_cached, st_split_cold);

    // 3. Non-empty `NativeOutlinePlan` with `inc_cache_dir: Some(...)` must bypass cache cleanly
    //    (both a rejected digest and a real successful outline plan must match uncached compile
    //    without touching cached entries).
    let bad_outline = NativeOutlinePlan::new(vec![NativeOutlineFunction {
        defined_ordinal: 0,
        body_sha256: [0u8; 32],
        sites: vec![NativeOutlineSite {
            start: 0,
            end: 16,
            group: 0,
        }],
    }])
    .unwrap();
    assert!(
        super::compile_wasm_to_aarch64_so_with_layout_and_outline(
            &startup_wasm,
            &st_opts,
            &[],
            &bad_outline,
        )
        .is_err()
    );
    // Construct a real outline plan matching the exact pre-link arithmetic sequence of d0 & d1.
    let mut outline_funcs = Vec::new();
    for di in 0..2usize {
        let range = layout_cached.functions[di].entry.clone();
        let mut raw: Vec<u32> = st_cap_cold[range]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect();
        for w in &mut raw {
            if *w >> 26 == 0b100101 {
                *w = 0x9400_0000;
            }
        }
        let mut raw_bytes = Vec::with_capacity(raw.len() * 4);
        for w in &raw {
            raw_bytes.extend_from_slice(&w.to_le_bytes());
        }
        // Locate the first 6-word alternating add/eor chain emitted inside the body.
        if let Some(start) = raw.windows(6).position(|w| {
            w.iter()
                .all(|&x| (x & 0xff20_0000) == 0x0b00_0000 || (x & 0xff20_0000) == 0x4a00_0000)
        }) {
            outline_funcs.push(NativeOutlineFunction {
                defined_ordinal: di as u32,
                body_sha256: crate::sha256::digest(&raw_bytes),
                sites: vec![NativeOutlineSite {
                    start: (start * 4) as u32,
                    end: ((start + 6) * 4) as u32,
                    group: 0,
                }],
            });
        }
    }
    assert_eq!(
        outline_funcs.len(),
        2,
        "expected both d0 and d1 to yield a real NativeOutlinePlan"
    );
    let real_outline = NativeOutlinePlan::new(outline_funcs).unwrap();
    let outlined_cached = super::compile_wasm_to_aarch64_so_with_layout_and_outline(
        &startup_wasm,
        &st_opts,
        &[],
        &real_outline,
    )
    .unwrap();
    let outlined_cold = super::compile_wasm_to_aarch64_so_with_layout_and_outline(
        &startup_wasm,
        &st_uncached,
        &[],
        &real_outline,
    )
    .unwrap();
    assert_eq!(outlined_cached, outlined_cold);
    assert_ne!(
        outlined_cached, normal_cold.elf,
        "real outline plan must transform the emitted ELF"
    );

    // Verify cache files on disk were NOT corrupted or mutated, and normal warm build still hits 3/3!
    assert_eq!(snapshot_dir(&st_cache_dir), before_bypass);
    let normal_warm = compile_wasm_to_aarch64_for_test(&startup_wasm, &st_opts).unwrap();
    assert_eq!(normal_warm.inc_reused_funcs, 3);
    assert_eq!(normal_warm.elf, normal_cold.elf);

    let _ = std::fs::remove_dir_all(&root.0);
}

#[test]
fn aarch64_regalloc_scratch_reuse_and_parallel_batch_determinism() {
    use super::regalloc::{
        A64AllocConfig, A64RegAllocScratch, allocate_with_config, allocate_with_config_and_scratch,
    };
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    // Build a 160-function StoreCdylib module mixing many tiny (`<= 96` SSA vals, hitting batch
    // draining) and several larger multi-block functions to verify:
    // 1. `allocate_with_config_and_scratch` matches fresh `allocate_with_config` on every function.
    // 2. Parallel batched compilation (`jobs: 4`) is 100% byte-identical to `jobs: 1`.
    // 3. Warm 1-fn edit reuses 159/160 functions and writes a compact `.delta` much smaller than `.bin`.
    let make_many = |edited_val: i32| -> Vec<u8> {
        let mut bodies = Vec::with_capacity(160);
        for i in 0..160i32 {
            if i == 159 {
                let mut b = vec![0x20, 0, 0x41];
                leb_i32(&mut b, edited_val);
                b.push(0x6a);
                bodies.push(enc_body(&[], &b));
            } else if i % 20 == 0 {
                // Larger multi-block loop function (> 96 SSA values after unroll)
                let mut b = vec![0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x03, 0x40];
                for s in 0..6i32 {
                    b.extend_from_slice(&[0x20, 1, 0x20, 2, 0x41]);
                    leb_i32(&mut b, i + s + 3);
                    b.extend_from_slice(&[0x6c, 0x6a, 0x21, 1]);
                }
                b.extend_from_slice(&[
                    0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x41, 8, 0x48, 0x0d, 0, 0x0b, 0x20, 1, 0x20,
                    0, 0x6a,
                ]);
                bodies.push(enc_body(&[(2, 0x7f)], &b));
            } else {
                // Tiny leaf function (<= 96 SSA vals)
                let mut b = vec![0x20, 0, 0x41];
                leb_i32(&mut b, i * 7 + 1);
                b.extend_from_slice(&[0x6a, 0x41, 3, 0x6c]);
                bodies.push(enc_body(&[], &b));
            }
        }
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&vec![0u32; 160]),
            section(5, &[1, 0x01, 1, 1]),
            export_sec(&[("f0", 0, 0), ("last", 0, 159)]),
            code_sec(&bodies),
        ])
    };

    let w1 = make_many(111);
    let w2 = make_many(222);

    // 1. Direct scratch-reuse exact equivalence test across all 160 functions.
    let val =
        wtime_validate::validate(&w1, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = crate::x64::module::admit_x64_module_for_target(
        val.decoded(),
        X64Target::StoreCdylib,
        None,
    )
    .unwrap();
    let cfg = A64AllocConfig {
        is_store: true,
        ..Default::default()
    };
    let mut shared_scratch = A64RegAllocScratch::default();
    for fi in 0..160usize {
        let ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, fi).unwrap();
        let fresh = allocate_with_config(&ir, cfg, None).unwrap();
        let reused = allocate_with_config_and_scratch(&ir, cfg, None, &mut shared_scratch).unwrap();
        assert_eq!(fresh.locs, reused.locs, "locs mismatch on fn {fi}");
        assert_eq!(fresh.block_order, reused.block_order);
        assert_eq!(fresh.frame_size, reused.frame_size);
        assert_eq!(fresh.used_callee_gp, reused.used_callee_gp);
        assert_eq!(fresh.used_callee_fp, reused.used_callee_fp);
        assert_eq!(fresh.saved_fp_lr_off, reused.saved_fp_lr_off);
        assert_eq!(fresh.store_saved_ctx_off, reused.store_saved_ctx_off);
    }

    // 2. Parallel batching (`jobs: 4`) vs single-threaded (`jobs: 1`) determinism + `.delta` size.
    let root = crate::build::create_fresh_test_root("wtime-aot-a64-batch-delta");
    let inc_dir = root.0.join("a64-inc");
    let j1 = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            jobs: 1,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    let j4 = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            jobs: 4,
            verify: false,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: [0x55u8; 32],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        j1.elf, j4.elf,
        "parallel batch compile must match jobs=1 byte-for-byte"
    );

    let cold_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            jobs: 4,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            jobs: 4,
            verify: false,
            inc_cache_dir: Some(inc_dir.clone()),
            gen_fingerprint: [0x55u8; 32],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(warm_w2.inc_reused_funcs, 159);
    assert_eq!(warm_w2.elf, cold_w2.elf);

    let bin_bytes: u64 = std::fs::read_dir(&inc_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("bin"))
        .map(|e| e.metadata().unwrap().len())
        .sum();
    let delta_bytes: u64 = std::fs::read_dir(&inc_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("delta"))
        .map(|e| e.metadata().unwrap().len())
        .sum();
    eprintln!(
        "aarch64 160-fn StoreCdylib cache sizes: base .bin={bin_bytes} B, 1-fn .delta={delta_bytes} B"
    );
    assert!(
        delta_bytes > 0 && delta_bytes * 10 < bin_bytes,
        "1-fn .delta ({delta_bytes} B) should be >10x smaller than base .bin ({bin_bytes} B)"
    );

    let _ = std::fs::remove_dir_all(&root.0);
}

#[test]
fn aarch64_256fn_compact_elf_and_opt_size_density() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    const N: usize = 256;
    let mut bodies = Vec::with_capacity(N);
    for i in 0..N as i32 {
        match i % 4 {
            0 => {
                // Loop with memory load + div trap check
                let mut b = vec![0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x03, 0x40];
                b.extend_from_slice(&[0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0]); // i32.load(idx<<2)
                b.extend_from_slice(&[0x20, 0, 0x6d, 0x20, 1, 0x6a, 0x21, 1]); // div_s(param0) + acc
                b.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x41]);
                leb_i32(&mut b, 16 + (i % 7));
                b.extend_from_slice(&[0x48, 0x0d, 0, 0x0b, 0x20, 1]);
                bodies.push(enc_body(&[(2, 0x7f)], &b));
            }
            1 => {
                // Multi-branch with division/rem traps
                let mut b = vec![0x20, 0, 0x41, 0, 0x46, 0x04, 0x7f, 0x41];
                leb_i32(&mut b, i * 3 + 1);
                b.extend_from_slice(&[0x05, 0x20, 0, 0x41]);
                leb_i32(&mut b, (i & 31) + 3);
                b.extend_from_slice(&[0x6d, 0x20, 0, 0x41]);
                leb_i32(&mut b, (i & 15) + 5);
                b.extend_from_slice(&[0x6f, 0x6a, 0x0b]);
                bodies.push(enc_body(&[], &b));
            }
            2 => {
                // Calls preceding function + arithmetic
                let callee = (i - 1) as u32;
                let mut b = vec![0x20, 0, 0x10];
                crate::x64::tests_unit::leb_u32(&mut b, callee);
                b.extend_from_slice(&[0x41]);
                leb_i32(&mut b, i * 5 + 7);
                b.push(0x6a);
                bodies.push(enc_body(&[], &b));
            }
            _ => {
                // Compact leaf
                let mut b = vec![0x20, 0, 0x41];
                leb_i32(&mut b, i * 11 + 3);
                b.extend_from_slice(&[0x6a, 0x41, 7, 0x73]);
                bodies.push(enc_body(&[], &b));
            }
        }
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&vec![0u32; N]),
        section(5, &[1, 0x01, 1, 2]),
        export_sec(&[("f0", 0, 0), ("f2", 0, 2), ("f255", 0, 255)]),
        code_sec(&bodies),
    ]);

    let verify_compact_elf_phdrs = |label: &str, elf: &[u8], expected_loads: usize| {
        let e_phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
        let e_phentsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
        let e_phnum = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
        let mut loads = Vec::new();
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            let p_type = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
            let p_flags = u32::from_le_bytes(elf[off + 4..off + 8].try_into().unwrap());
            let p_offset = u64::from_le_bytes(elf[off + 8..off + 16].try_into().unwrap());
            let p_vaddr = u64::from_le_bytes(elf[off + 16..off + 24].try_into().unwrap());
            let p_filesz = u64::from_le_bytes(elf[off + 32..off + 40].try_into().unwrap());
            let p_memsz = u64::from_le_bytes(elf[off + 40..off + 48].try_into().unwrap());
            let p_align = u64::from_le_bytes(elf[off + 48..off + 56].try_into().unwrap());
            if p_type == 1 {
                assert_eq!(p_align, 0x10000, "{label}: PT_LOAD p_align must be 64 KiB");
                assert_ne!(p_flags & 3, 3, "{label}: W^X violated (PF_W|PF_X)");
                assert!(
                    p_vaddr >= p_offset,
                    "{label}: p_vaddr (0x{p_vaddr:x}) < p_offset (0x{p_offset:x})"
                );
                assert_eq!(
                    (p_vaddr - p_offset) & 0xffff,
                    0,
                    "{label}: p_vaddr % 64K != p_offset % 64K"
                );
                assert_eq!(
                    p_offset & 0xfff,
                    0,
                    "{label}: p_offset must be 4 KiB aligned"
                );
                assert!(p_offset + p_filesz <= elf.len() as u64);
                loads.push((p_flags, p_offset, p_vaddr, p_filesz, p_memsz));
            }
        }
        assert_eq!(loads.len(), expected_loads, "{label}: PT_LOAD count");
        // PT_LOAD[0] maps readable ELF header at offset 0.
        assert_eq!(loads[0].1, 0, "{label}: PT_LOAD[0].p_offset must be 0");
        assert_eq!(loads[0].0, 4, "{label}: PT_LOAD[0] must be PF_R");
        // Adjacent PT_LOAD segments must be strictly 64 KiB page-disjoint in virtual memory.
        for pair in loads.windows(2) {
            let prev_end_64k = (pair[0].2 + pair[0].4 + 0xffff) & !0xffff;
            let next_start_64k = pair[1].2 & !0xffff;
            assert!(
                next_start_64k >= prev_end_64k,
                "{label}: PT_LOAD segments share a 64 KiB virtual page (prev_end=0x{prev_end_64k:x}, next_start=0x{next_start_64k:x})"
            );
        }
    };

    let inc_root = crate::build::create_fresh_test_root("wtime-aot-a64-256fn-inc");
    let inc_dir = inc_root.0.join("a64-inc");

    for target in [X64Target::Cdylib, X64Target::StoreCdylib] {
        let speed_1 = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: false,
                jobs: 1,
                verify: false,
                ..Default::default()
            },
        )
        .unwrap();
        let speed = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: false,
                jobs: 4,
                verify: false,
                inc_cache_dir: Some(inc_dir.clone()),
                gen_fingerprint: [0x5au8; 32],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            speed.elf, speed_1.elf,
            "256-fn {target:?} speed jobs=4 parallel compile/link must match jobs=1 byte-for-byte"
        );
        let speed_warm = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: false,
                jobs: 4,
                verify: false,
                inc_cache_dir: Some(inc_dir.clone()),
                gen_fingerprint: [0x5au8; 32],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(speed_warm.inc_reused_funcs, 256);
        assert_eq!(
            speed_warm.elf, speed_1.elf,
            "256-fn {target:?} speed warm a64-inc must match cold jobs=1 byte-for-byte"
        );

        let size_1 = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: true,
                jobs: 1,
                verify: false,
                ..Default::default()
            },
        )
        .unwrap();
        let size = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: true,
                jobs: 4,
                verify: false,
                inc_cache_dir: Some(inc_dir.clone()),
                gen_fingerprint: [0x5au8; 32],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            size.elf, size_1.elf,
            "256-fn {target:?} opt-size jobs=4 parallel compile/link must match jobs=1 byte-for-byte"
        );
        let size_warm = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target,
                optimize: true,
                optimize_for_size: true,
                jobs: 4,
                verify: false,
                inc_cache_dir: Some(inc_dir.clone()),
                gen_fingerprint: [0x5au8; 32],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(size_warm.inc_reused_funcs, 256);
        assert_eq!(
            size_warm.elf, size_1.elf,
            "256-fn {target:?} opt-size warm a64-inc must match cold jobs=1 byte-for-byte"
        );
        eprintln!(
            "256-fn {target:?}: speed .so={} B (.text={} B), opt-size .so={} B (.text={} B)",
            speed.elf.len(),
            speed.text.len(),
            size.elf.len(),
            size.text.len(),
        );
        verify_compact_elf_phdrs("256fn_speed", &speed.elf, 3);
        verify_compact_elf_phdrs("256fn_size", &size.elf, 3);
        assert!(
            speed.elf.len() < 64 * 1024,
            "compact ELF .so must eliminate 64 KiB inter-segment padding ({} B)",
            speed.elf.len()
        );
        assert!(
            size.text.len() < speed.text.len(),
            "opt-size .text ({}) must be smaller than speed .text ({})",
            size.text.len(),
            speed.text.len()
        );
        assert!(
            size.elf.len() < speed.elf.len(),
            "compact ELF opt-size .so ({}) must be smaller than speed .so ({})",
            size.elf.len(),
            speed.elf.len()
        );
        verify_disasm_aarch64("256fn_speed", &speed.elf);
        verify_disasm_aarch64("256fn_size", &size.elf);
        if target == X64Target::Cdylib {
            let calls = [
                ("f0", Value::I32(3)),
                ("f0", Value::I32(0)), // div-by-zero trap
                ("f2", Value::I32(17)),
                ("f255", Value::I32(-9)),
            ];
            assert_aarch64_image_matches_oracle("256fn_speed", &wasm, &calls, 0, &speed);
            assert_aarch64_image_matches_oracle("256fn_size", &wasm, &calls, 0, &size);
        }
    }

    // Also verify compact ET_EXEC standalone layout!
    let exec_wasm = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        export_sec(&[("_start", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let exec = compile_wasm_to_aarch64_for_test(
        &exec_wasm,
        &A64CompileOptions {
            target: X64Target::StandaloneExec,
            optimize: true,
            optimize_for_size: true,
            jobs: 2,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    verify_compact_elf_phdrs("256fn_exec", &exec.elf, 2);
    assert!(exec.elf.len() < 64 * 1024);
    verify_disasm_aarch64("256fn_exec", &exec.elf);
}

#[test]
fn aarch64_aot_session_ram_incremental_and_wtime_session_parity() {
    use crate::WtimeAotSession;
    use crate::aarch64::{A64AotSession, compile_wasm_to_aarch64};
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    const N_FUNCS: usize = 64;
    let build_module = |edit_idx: usize, edit_const: i32| -> Vec<u8> {
        let mut bodies = Vec::with_capacity(N_FUNCS);
        for i in 0..N_FUNCS {
            let c = if i == edit_idx {
                edit_const
            } else {
                (i as i32) * 5 + 11
            };
            let mut b = vec![0x20, 0, 0x41];
            leb_i32(&mut b, c);
            b.extend_from_slice(&[0x6a, 0x41, 3, 0x6c]);
            bodies.push(enc_body(&[], &b));
        }
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&vec![0u32; N_FUNCS]),
            section(5, &[1, 0x01, 1, 1]),
            export_sec(&[
                ("f0", 0, 0),
                ("edited", 0, edit_idx as u32),
                ("last", 0, (N_FUNCS - 1) as u32),
            ]),
            code_sec(&bodies),
        ])
    };

    let wasm_v1 = build_module(31, 31 * 5 + 11);
    let wasm_v2 = build_module(31, 0x13579);

    for target in [X64Target::Cdylib, X64Target::StoreCdylib] {
        let opts = A64CompileOptions {
            target,
            optimize: true,
            jobs: 2,
            inc_cache_dir: None, // STRICTLY in-RAM: zero disk I/O!
            ..Default::default()
        };

        // 1. Direct `A64AotSession` in-RAM cold -> 1-fn warm -> 0-fn repeat -> clear().
        let a64_sess = A64AotSession::new();
        let cold_v1 = a64_sess.compile_aarch64(&wasm_v1, &opts).unwrap();
        assert_eq!(a64_sess.last_reused_funcs(), 0);
        assert!(!cold_v1.is_empty());

        let warm_v2_img = a64_sess.compile_aarch64_for_test(&wasm_v2, &opts).unwrap();
        assert_eq!(
            a64_sess.last_reused_funcs(),
            N_FUNCS - 1,
            "1-fn edit in A64AotSession ({target:?}) must reuse 63/64 functions in RAM"
        );
        assert_eq!(warm_v2_img.inc_reused_funcs, N_FUNCS - 1);

        let fresh_cold_v2 = compile_wasm_to_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(
            warm_v2_img.elf, fresh_cold_v2,
            "A64AotSession ({target:?}) in-RAM 1-fn warm ELF must be 100% byte-identical to cold"
        );

        let repeat_v2 = a64_sess.compile_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(a64_sess.last_reused_funcs(), N_FUNCS);
        assert_eq!(repeat_v2, fresh_cold_v2);

        a64_sess.clear();
        assert_eq!(a64_sess.last_reused_funcs(), 0);
        let after_clear = a64_sess.compile_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(a64_sess.last_reused_funcs(), 0);
        assert_eq!(after_clear, fresh_cold_v2);

        if target == X64Target::Cdylib {
            assert_aarch64_image_matches_oracle(
                "a64_session_ram_v2",
                &wasm_v2,
                &[
                    ("f0", Value::I32(7)),
                    ("edited", Value::I32(10)),
                    ("last", Value::I32(-4)),
                ],
                0,
                &warm_v2_img,
            );
        }

        // 2. Unified `WtimeAotSession::compile_aarch64` parity!
        let unified = WtimeAotSession::new();
        let u_v1 = unified.compile_aarch64(&wasm_v1, &opts).unwrap();
        assert_eq!(unified.last_reused_funcs(), 0);
        assert_eq!(u_v1, cold_v1);
        let u_v2 = unified.compile_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(unified.last_reused_funcs(), N_FUNCS - 1);
        assert_eq!(u_v2, fresh_cold_v2);
        let u_v2_rep = unified.compile_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(unified.last_reused_funcs(), N_FUNCS);
        assert_eq!(u_v2_rep, fresh_cold_v2);
        unified.clear();
        let u_after_clear = unified.compile_aarch64(&wasm_v2, &opts).unwrap();
        assert_eq!(unified.last_reused_funcs(), 0);
        assert_eq!(u_after_clear, fresh_cold_v2);
    }
}

#[test]
fn aarch64_cross_module_inline_validation_cache_isolation_and_vm_parity() {
    use crate::aarch64::{A64AotSession, compile_wasm_to_aarch64};
    use crate::x64::CrossModuleInline;
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, section, type_sec, wasm_module,
    };

    // Callee module with pure leaf functions:
    //  func 0: (i32) -> i32 : x + 1
    //  func 1: (i32) -> i32 : (x * 7) ^ 0x55
    //  func 2: (i32) -> i32 : i32::MIN / x  (signed division — preserves Wasm div-by-zero & overflow traps!)
    //  func 3: (i32, i32) -> i32 : a / b    (multi-arg StoreCdylib pure leaf!)
    let callee_pure = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f, 0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 1]),
        code_sec(&[
            enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]),
            {
                let mut b = vec![0x20, 0, 0x41, 7, 0x6c, 0x41];
                leb_i32(&mut b, 0x55);
                b.push(0x73);
                enc_body(&[], &b)
            },
            {
                let mut b = vec![0x41];
                leb_i32(&mut b, i32::MIN);
                b.extend_from_slice(&[0x20, 0, 0x6d]);
                enc_body(&[], &b)
            },
            enc_body(&[], &[0x20, 0, 0x20, 1, 0x6d]),
        ]),
    ]);

    // Impure callee (loads memory) — must be rejected cleanly by `prepare_cross_module_inlines`!
    let callee_mem_load = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x28, 2, 0])]),
    ]);

    // Cdylib caller module with 2 ABI-8-compatible `(i32) -> i32` imports:
    //  import 0: env.inc   (i32) -> i32
    //  import 1: env.sdiv  (i32) -> i32
    //  def 0 (idx 2): call_inc(x) = inc(x) + 10
    //  def 1 (idx 3): tail_inc(x) = return_call inc(x + 2)
    //  def 2 (idx 4): call_div(x) = sdiv(x)
    //  def 3 (idx 5): helper_edit(x) = x + c  (for 1-fn incremental edit test!)
    let build_caller = |c: i32| -> Vec<u8> {
        let mut imp = vec![2];
        imp.extend_from_slice(&[3, b'e', b'n', b'v', 3, b'i', b'n', b'c', 0x00, 0]);
        imp.extend_from_slice(&[3, b'e', b'n', b'v', 4, b's', b'd', b'i', b'v', 0x00, 0]);
        let mut b3 = vec![0x20, 0, 0x41];
        leb_i32(&mut b3, c);
        b3.push(0x6a);
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            section(2, &imp),
            func_sec(&[0, 0, 0, 0]),
            export_sec(&[
                ("call_inc", 0, 2),
                ("tail_inc", 0, 3),
                ("call_div", 0, 4),
                ("helper_edit", 0, 5),
            ]),
            code_sec(&[
                enc_body(&[], &[0x20, 0, 0x10, 0, 0x41, 10, 0x6a]),
                enc_body(&[], &[0x20, 0, 0x41, 2, 0x6a, 0x12, 0]),
                enc_body(&[], &[0x20, 0, 0x10, 1]),
                enc_body(&[], &b3),
            ]),
        ])
    };
    let caller_v1 = build_caller(5);
    let caller_v2 = build_caller(99);

    // 1. Impure callee (memory load) and signature mismatch must be rejected cleanly on AArch64!
    let bad_mem_err = compile_wasm_to_aarch64(
        &caller_v1,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            cross_module_inlines: vec![CrossModuleInline::new(0, callee_mem_load, 0)],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        bad_mem_err.to_string().contains("pure")
            || bad_mem_err.to_string().contains("cross-module"),
        "expected pure-leaf rejection, got: {bad_mem_err}"
    );
    let bad_sig_err = compile_wasm_to_aarch64(
        &caller_v1,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            cross_module_inlines: vec![CrossModuleInline::new(0, callee_pure.clone(), 3)],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        bad_sig_err.to_string().contains("signature")
            || bad_sig_err.to_string().contains("mismatch"),
        "expected signature mismatch rejection, got: {bad_sig_err}"
    );

    // 2. Cache isolation (`a64-inc`) + cold-vs-warm 1-fn edit byte-identical ELF parity + StoreCdylib!
    let root = crate::build::create_fresh_test_root("wtime-aot-a64-cross-inline");
    let cache_dir = root.0.join("a64-inc");
    let specs_a = vec![
        CrossModuleInline::new(0, callee_pure.clone(), 0),
        CrossModuleInline::new(1, callee_pure.clone(), 2),
    ];
    let specs_b = vec![
        CrossModuleInline::new(0, callee_pure.clone(), 1),
        CrossModuleInline::new(1, callee_pure.clone(), 2),
    ];
    let base_elf = compile_wasm_to_aarch64(
        &caller_v1,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            inc_cache_dir: Some(cache_dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let opts_a = A64CompileOptions {
        target: X64Target::Cdylib,
        inc_cache_dir: Some(cache_dir.clone()),
        cross_module_inlines: specs_a.clone(),
        ..Default::default()
    };
    let opts_b = A64CompileOptions {
        target: X64Target::Cdylib,
        inc_cache_dir: Some(cache_dir.clone()),
        cross_module_inlines: specs_b,
        ..Default::default()
    };
    let img_a_cold = compile_wasm_to_aarch64_for_test(&caller_v1, &opts_a).unwrap();
    let img_a_warm = compile_wasm_to_aarch64_for_test(&caller_v1, &opts_a).unwrap();
    let img_b_cold = compile_wasm_to_aarch64_for_test(&caller_v1, &opts_b).unwrap();
    assert_ne!(
        base_elf, img_a_cold.elf,
        "cross_module_inlines must change emitted AArch64 ELF and isolate a64-inc key"
    );
    assert_ne!(
        img_a_cold.elf, img_b_cold.elf,
        "different cross_module_inlines target bodies must isolate a64-inc keys"
    );
    assert_eq!(
        img_a_cold.elf, img_a_warm.elf,
        "a64-inc cold vs warm build with cross_module_inlines must be byte-identical"
    );
    assert_eq!(img_a_warm.inc_reused_funcs, 4);

    // 1-fn edit warm rebuild in `a64-inc` AND in-RAM `A64AotSession` must match fresh cold ELF!
    let fresh_v2 = compile_wasm_to_aarch64(
        &caller_v2,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            cross_module_inlines: specs_a.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let warm_v2 = compile_wasm_to_aarch64_for_test(&caller_v2, &opts_a).unwrap();
    assert_eq!(warm_v2.inc_reused_funcs, 3);
    assert_eq!(warm_v2.elf, fresh_v2);

    let ram_sess = A64AotSession::new();
    let ram_opts = A64CompileOptions {
        target: X64Target::Cdylib,
        cross_module_inlines: specs_a.clone(),
        ..Default::default()
    };
    let _ = ram_sess.compile_aarch64(&caller_v1, &ram_opts).unwrap();
    let ram_v2 = ram_sess.compile_aarch64(&caller_v2, &ram_opts).unwrap();
    assert_eq!(ram_sess.last_reused_funcs(), 3);
    assert_eq!(ram_v2, fresh_v2);

    // Also verify StoreCdylib compiles & verifies cleanly with multi-arg `(i32, i32) -> i32` cross-module inline!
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
    let store_elf = compile_wasm_to_aarch64(
        &store_caller_wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            verify: true,
            cross_module_inlines: vec![CrossModuleInline::new(0, callee_pure.clone(), 3)],
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("a64_cross_inline_store", &store_elf);
    verify_disasm_aarch64("a64_cross_inline_cdylib", &img_a_cold.elf);

    // 3. Live A64Vm execution with ZERO host callback (`host_cb = 0`):
    //    Any un-inlined import call would trap with "host function trap" instead of succeeding!
    let exp: std::collections::BTreeMap<String, u64> =
        img_a_cold.export_vaddrs.iter().cloned().collect();
    let mut vm = A64Vm::new(&img_a_cold);
    let page = vm.alloc_seg(4096);
    let res_buf = page;
    let trap_buf = page + 16;
    let name_buf = page + 128;

    // Instantiate with NULL host callback (`wtime_aot_new(user=0, cb=0, mem_limit=0, trap_out)`).
    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = trap_buf;
    vm.run_until_ret(exp["wtime_aot_new"], 200_000).unwrap();
    let inst = vm.x[0];
    assert_ne!(inst, 0, "wtime_aot_new returned null");

    let run_export = |vm: &mut A64Vm, name: &str, arg0: u64| -> (u32, u64, u8) {
        vm.write_bytes(name_buf, name.as_bytes()).unwrap();
        vm.write_bytes(res_buf, &0xdead_beefu64.to_le_bytes())
            .unwrap();
        vm.write_bytes(trap_buf, &0u64.to_le_bytes()).unwrap();
        vm.x[0] = inst;
        vm.x[1] = name_buf;
        vm.x[2] = name.len() as u64;
        vm.x[3] = arg0;
        vm.x[4] = res_buf;
        vm.x[5] = trap_buf;
        vm.run_until_ret(exp["wtime_aot_call_export"], 200_000)
            .unwrap();
        let rc = vm.x[0] as u32;
        let val = vm.read_u64(res_buf).unwrap();
        let trap_code = vm.read_bytes(trap_buf, 1).unwrap()[0];
        (rc, val, trap_code)
    };

    // call_inc(41) = (41 + 1) + 10 = 52 (ZERO host calls!)
    let (rc, val, trap) = run_export(&mut vm, "call_inc", 41);
    assert_eq!(
        rc, 0,
        "call_inc must not trap or invoke null host_cb (trap={trap})"
    );
    assert_eq!(val as i32, 52);

    // tail_inc(97) = (97 + 2) + 1 = 100 (return_call inlined!)
    let (rc, val, trap) = run_export(&mut vm, "tail_inc", 97);
    assert_eq!(
        rc, 0,
        "tail_inc must not trap or invoke null host_cb (trap={trap})"
    );
    assert_eq!(val as i32, 100);

    // call_div(2) = i32::MIN / 2 = -1073741824
    let (rc, val, trap) = run_export(&mut vm, "call_div", 2);
    assert_eq!(rc, 0, "call_div(2) failed (trap={trap})");
    assert_eq!(val as i32, i32::MIN / 2);

    // call_div(0) -> TRAP_DIV_ZERO (5), NOT TRAP_HOST (19)!
    let (rc, _, trap) = run_export(&mut vm, "call_div", 0);
    assert_eq!(rc, 1);
    assert_eq!(trap, crate::x64::TRAP_DIV_ZERO);

    // call_div(-1) -> i32::MIN / -1 -> TRAP_INT_OVERFLOW (6)!
    let (rc, _, trap) = run_export(&mut vm, "call_div", (-1i32) as u32 as u64);
    assert_eq!(rc, 1);
    assert_eq!(trap, crate::x64::TRAP_INT_OVERFLOW);

    vm.x[0] = inst;
    vm.run_until_ret(exp["wtime_aot_drop"], 20_000).unwrap();

    // Also verify specs_b executes the alternate pure leaf `(x * 7) ^ 0x55`:
    // call_inc(10) = ((10 * 7) ^ 0x55) + 10 = (70 ^ 85) + 10 = 19 + 10 = 29!
    let exp_b: std::collections::BTreeMap<String, u64> =
        img_b_cold.export_vaddrs.iter().cloned().collect();
    let mut vmb = A64Vm::new(&img_b_cold);
    let page_b = vmb.alloc_seg(4096);
    vmb.x[0] = 0;
    vmb.x[1] = 0;
    vmb.x[2] = 0;
    vmb.x[3] = page_b + 16;
    vmb.run_until_ret(exp_b["wtime_aot_new"], 200_000).unwrap();
    let inst_b = vmb.x[0];
    assert_ne!(inst_b, 0);
    vmb.write_bytes(page_b + 128, b"call_inc").unwrap();
    vmb.x[0] = inst_b;
    vmb.x[1] = page_b + 128;
    vmb.x[2] = 8;
    vmb.x[3] = 10;
    vmb.x[4] = page_b;
    vmb.x[5] = page_b + 16;
    vmb.run_until_ret(exp_b["wtime_aot_call_export"], 200_000)
        .unwrap();
    assert_eq!(vmb.x[0] as u32, 0);
    assert_eq!(vmb.read_u64(page_b).unwrap() as i32, ((10 * 7) ^ 0x55) + 10);
    vmb.x[0] = inst_b;
    vmb.run_until_ret(exp_b["wtime_aot_drop"], 20_000).unwrap();

    let _ = std::fs::remove_dir_all(&root.0);
}

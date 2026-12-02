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
                ("blot:memory", 2, 0),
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
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let cold_w1_cache = compile_wasm_to_aarch64_for_test(
        &w1,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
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
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w2 = compile_wasm_to_aarch64_for_test(
        &w2,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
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
            target: X64Target::BlotCdylib,
            optimize: true,
            jobs: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let warm_w3 = compile_wasm_to_aarch64_for_test(
        &w3,
        &A64CompileOptions {
            target: X64Target::BlotCdylib,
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
            target: X64Target::BlotCdylib,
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
        ci_sites: vec![crate::pgo::CiSiteProfile {
            total_hits: 500,
            top_hits: 500,
            top_target: 1,
        }],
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

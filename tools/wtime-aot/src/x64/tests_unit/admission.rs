use super::*;

// ---- 6. `verify_ir` and `verify_alloc` negative & real-module tests (§4.3.1) ----

#[test]
fn verifiers_catch_invalid_ir_and_alloc() {
    let empty_mod = X64Module {
        imports: Vec::new(),
        func_type_idx: vec![0],
        func_canon_sig: vec![0],
        module_types: vec![FuncType {
            params: vec![ValType::I32],
            results: vec![ValType::I32],
        }],
        globals: Vec::new(),
        global_inits: Vec::new(),
        global_consts: Vec::new(),
        pinned_global: None,
        pinned_global_2: None,
        exported_globals: Vec::new(),
        exported_funcs: Vec::new(),
        ci_index: Default::default(),
        ci_sigs: Vec::new(),
        uses_dyn_ci: false,
        uses_call_ref: false,
        table_lens: Vec::new(),
        table_is64: Vec::new(),
        mut_extern_tables: Default::default(),
        dyn_tables: Default::default(),
        memory: None,
        memory64: false,
        memory_shared: false,
        memory_page_size_log2: 16,
        extra_memories: Vec::new(),
        tags: Vec::new(),
        uses_exceptions: false,
        fixed32: None,
        active_elem_checks: Vec::new(),
        active_data_segs: Vec::new(),
        data_seg_count: 0,
        passive_data_segs: Vec::new(),
        uses_bulk_data: false,
        elem_segs: Vec::new(),
        uses_bulk_elem: false,
        uses_gc: false,
        compressed_gc_refs: false,
        uses_threads: false,
        uses_continuations: false,
        type_canon: Vec::new(),
        gc_canon_types: Vec::new(),
        type_kinds: Vec::new(),
        type_cont_func: Vec::new(),
        runtime_global_inits: Vec::new(),
        runtime_table_inits: Vec::new(),
        imported_globals: Vec::new(),
        imported_mems: Vec::new(),
        imported_tables: Vec::new(),
        imported_tags: Vec::new(),
        import_order: Vec::new(),
        all_mem_declared_max: Vec::new(),
        all_table_types: Vec::new(),
        exported_mems: Vec::new(),
        exported_tables: Vec::new(),
        exported_tags: Vec::new(),
        raw_type_groups: Vec::new(),
        start: None,
        squid_cold_funcs: Vec::new(),
        target: crate::x64::module::X64Target::Cdylib,
        standalone_start: None,
        standalone_goose_reserve: None,
    };

    // Valid simple IR: bb0(v0: I32) -> v1 = v0 + v0 -> Return(v1).
    let good_ir = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![Inst {
                res: Some(Val(1)),
                op: Op::I32Bin(IntBinOp::Add, Val(0), Val(0)),
            }],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    verify_ir(&good_ir, &empty_mod).unwrap();
    let good_alloc = allocate(&good_ir).unwrap();
    verify_alloc(&good_ir, &good_alloc).unwrap();

    // Negative 1: Type mismatch (I64 op on I32 value).
    let mut bad_ty = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![Inst {
                res: Some(Val(1)),
                op: Op::I64Eqz(Val(0)),
            }],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    assert!(verify_ir(&bad_ty, &empty_mod).is_err());

    // Negative 2: Use-before-def in same block.
    bad_ty.blocks[0].insts = vec![Inst {
        res: Some(Val(1)),
        op: Op::I32Eqz(Val(1)),
    }];
    assert!(verify_ir(&bad_ty, &empty_mod).is_err());

    // Negative 3: Non-dominating cross-block use (bb0 branches to bb1/bb2; bb2 uses val defined in bb1).
    let bad_dom = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![
            Block {
                params: vec![Val(0)],
                insts: vec![],
                term: Term::BranchIf {
                    cond: Val(0),
                    then_bb: BlockId(1),
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(2),
                    else_args: ValRange::EMPTY,
                },
                is_loop_header: false,
                preds: 0,
            },
            Block {
                params: vec![],
                insts: vec![Inst {
                    res: Some(Val(1)),
                    op: Op::ConstI32(7),
                }],
                term: Term::Return {
                    vals: ValRange { start: 0, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange { start: 0, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
        ],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    assert!(verify_ir(&bad_dom, &empty_mod).is_err());

    // Negative 4: verify_alloc catches two simultaneously live values sharing one GP register,
    // and catches non-allocatable scratch register assignment.
    let two_live_ir = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![
                Inst {
                    res: Some(Val(1)),
                    op: Op::ConstI32(10),
                },
                Inst {
                    res: Some(Val(2)),
                    op: Op::I32Bin(IntBinOp::Add, Val(0), Val(1)),
                },
            ],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(2)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    verify_ir(&two_live_ir, &empty_mod).unwrap();
    let mut bad_alloc = allocate(&two_live_ir).unwrap();
    verify_alloc(&two_live_ir, &bad_alloc).unwrap();
    bad_alloc.locs[0] = Loc::Gp(Gp::Rax);
    bad_alloc.locs[1] = Loc::Gp(Gp::Rax);
    assert!(verify_alloc(&two_live_ir, &bad_alloc).is_err());
    bad_alloc.locs[1] = Loc::Gp(Gp::R11); // non-allocatable scratch!
    assert!(verify_alloc(&two_live_ir, &bad_alloc).is_err());
}

// ---- 7. ISA profile syntax & resolution tests (§2.1 / §4.2) ----

#[test]
fn isa_profile_syntax_matches_pen_contract() {
    assert_eq!(parse_x64_target_cpu_syntax("native").unwrap(), None);
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v2").unwrap(),
        Some("x64-v2")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("generic").unwrap(),
        Some("x64-v2")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v3").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v4").unwrap(),
        Some("x64-v4")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("znver4").unwrap(),
        Some("x64-v4")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("znver3").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("haswell").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("graniterapids").unwrap(),
        Some("x64-v4")
    );
    assert!(parse_x64_target_cpu_syntax("znver").is_err());
    assert!(parse_x64_target_cpu_syntax("znver4a").is_err());
    assert!(parse_x64_target_cpu_syntax("pentium4").is_err());
    assert!(parse_x64_target_cpu_syntax("").is_err());
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        let (tag, isa) = resolve_x64_isa("x86-64-v2").unwrap();
        assert_eq!(tag, "x64-v2");
        assert!(!isa.has_abm_bmi1);
        assert!(!isa.has_bmi2);
        let (tag3, isa3) = resolve_x64_isa("znver3").unwrap();
        assert_eq!(tag3, "x64-v3");
        assert!(isa3.has_abm_bmi1);
        assert!(isa3.has_bmi2);
        assert!(isa3.has_avx2);
        assert!(!isa3.has_avx512);
        let (tag4, isa4) = resolve_x64_isa("znver4").unwrap();
        assert_eq!(tag4, "x64-v4");
        assert!(isa4.has_abm_bmi1);
        assert!(isa4.has_bmi2);
        assert!(isa4.has_avx2);
        assert!(isa4.has_avx512);
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        assert!(resolve_x64_isa("x86-64-v2").is_err());
        assert!(resolve_x64_isa("znver4").is_err());
    }
}

// ---- 8. Admission acceptance vs rejection suite (§4.3.3) ----

fn compile_admit_only(wasm: &[u8]) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_x64_so(
        wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            jobs: 1,
            deadline: None,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
}

#[test]
fn admission_accepts_stage1_features_and_rejects_disallowed_ones() {
    // 1. Accepted: single-value blocks (-1..-5 | -17), default-null funcref & externref tables,
    //    `wtime:memory` export, equivalent plain final Func types in call_indirect, imported start.
    let mut imp_p = vec![1]; // 1 import: env::init () -> ()
    enc_str(&mut imp_p, "env");
    enc_str(&mut imp_p, "init");
    imp_p.push(0x00); // func
    leb_u32(&mut imp_p, 0);
    // Table 0: funcref 2; Table 1: externref min=2 max=2
    let tbl_p = vec![2, 0x70, 0x00, 2, 0x6f, 0x01, 2, 2];
    let mem_p = vec![1, 0x01, 1, 2];
    // Elem: active table 0 offset 0 -> func 1
    let elem_p = vec![1, 0x00, 0x41, 0x00, 0x0b, 1, 1];
    // Body of func 1 (type 1: (i32)->(i32)): exercises blocks -1,-2,-3,-4,-5,-17 and call_indirect with equivalent type 2!
    let mut b1 = Vec::new();
    // block (result i32) i32.const 1 end drop
    b1.extend_from_slice(&[0x02, 0x7f, 0x41, 1, 0x0b, 0x1a]);
    // block (result i64) i64.const 1 end drop
    b1.extend_from_slice(&[0x02, 0x7e, 0x42, 1, 0x0b, 0x1a]);
    // block (result f32) f32.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7d, 0x43, 0, 0, 0, 0, 0x0b, 0x1a]);
    // block (result f64) f64.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7c, 0x44, 0, 0, 0, 0, 0, 0, 0, 0, 0x0b, 0x1a]);
    // block (result v128) v128.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7b, 0xfd, 0x0c]);
    b1.extend_from_slice(&[0u8; 16]);
    b1.extend_from_slice(&[0x0b, 0x1a]);
    // block (result externref) ref.null extern end drop
    b1.extend_from_slice(&[0x02, 0x6f, 0xd0, 0x6f, 0x0b, 0x1a]);
    // call_indirect type 2 (structurally identical to type 1!)
    b1.extend_from_slice(&[0x20, 0, 0x41, 0, 0x11, 2, 0]);
    let accepted = wasm_module(&[
        type_sec(&[(&[], &[]), (&[0x7f], &[0x7f]), (&[0x7f], &[0x7f])]),
        section(2, &imp_p),
        func_sec(&[1]),
        section(4, &tbl_p),
        section(5, &mem_p),
        export_sec(&[("wtime:memory", 2, 0), ("run", 0, 1)]),
        section(8, &[0]), // start = imported func 0!
        section(9, &elem_p),
        code_sec(&[enc_body(&[], &b1)]),
    ]);
    assert!(
        compile_admit_only(&accepted).is_ok(),
        "Stage 1 accepted module must compile cleanly"
    );

    // 2. Rejected: funcref block type (-16 / 0x70) in LIVE code AND in DEAD (unreachable) code.
    // 2-3. Admitted: funcref blocks and `ref.null func` (0xd0 0x70) in live and dead code.
    let dead_funcref_block = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0x02, 0x70, 0x00, 0x0b, 0x1a])]), // unreachable; block funcref; unreachable; end; drop
    ]);
    assert!(compile_admit_only(&dead_funcref_block).is_ok());
    let live_funcref_block = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x02, 0x70, 0xd0, 0x70, 0x0b, 0x1a])]),
    ]);
    assert!(compile_admit_only(&live_funcref_block).is_ok());

    let dead_ref_null_func = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xd0, 0x70, 0x1a])]),
    ]);
    assert!(compile_admit_only(&dead_ref_null_func).is_ok());

    // 4. Admitted: Wasm 3.0 `function-references` (explicit table initializer `0x40 0x00`,
    //    `call_ref`) and `table64` (`0x04` / `0x05` limits).
    let explicit_tbl_init = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        // table with 0x40 0x00 initializer: (table 1 funcref (ref.null func))
        section(4, &[1, 0x40, 0x00, 0x70, 0x00, 1, 0xd0, 0x70, 0x0b]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    assert!(compile_admit_only(&explicit_tbl_init).is_ok());
    let tbl64_and_call_ref = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(4, &[1, 0x40, 0x00, 0x64, 0x00, 0x05, 2, 4, 0xd2, 0, 0x0b]),
        section(9, &[1, 0x03, 0x00, 1, 0]),
        code_sec(&[enc_body(
            &[],
            &[0x20, 0, 0x42, 0, 0x25, 0, 0x14, 0], // (call_ref 0 (local.get 0) (table.get 0 (i64.const 0)))
        )]),
    ]);
    assert!(compile_admit_only(&tbl64_and_call_ref).is_ok());

    // 5. Admitted on x64, rejected on aarch64: Wasm GC non-final `(sub (func))` (`0x50 0x00 0x60 0x00 0x00`).
    let gc_sub_func = wasm_module(&[
        section(1, &[1, 0x50, 0x00, 0x60, 0x00, 0x00]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    assert!(compile_admit_only(&gc_sub_func).is_ok());
    assert!(matches!(
        crate::aarch64::compile_wasm_to_aarch64(
            &gc_sub_func,
            &crate::aarch64::A64CompileOptions::default()
        ),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 6. Rejected: exported table.
    let exp_tbl = wasm_module(&[section(4, &[1, 0x70, 0x00, 1]), export_sec(&[("t", 1, 0)])]);
    assert!(matches!(
        compile_admit_only(&exp_tbl),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 7. Admitted: growable externref table (min != max) backed by dynamic table descriptor.
    let unb_ext = wasm_module(&[section(4, &[1, 0x6f, 0x00, 4])]);
    assert!(compile_admit_only(&unb_ext).is_ok());

    // 8. Admitted: passive data segment.
    let passive_data = wasm_module(&[
        section(5, &[1, 0x00, 1]),
        section(12, &[1]),
        section(11, &[1, 0x01, 2, 0xaa, 0xbb]),
    ]);
    assert!(compile_admit_only(&passive_data).is_ok());

    // 9. Admitted: full 128-bit Wasm SIMD (e.g. i32x4.add = 0xfd 0xae 0x01) and memory64!
    let simd_mod = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xfd, 0xae, 0x01, 0x1a])]),
    ]);
    assert!(compile_admit_only(&simd_mod).is_ok());

    let mem64 = wasm_module(&[section(5, &[1, 0x04, 1])]);
    assert!(compile_admit_only(&mem64).is_ok());

    // 10. Admitted: relaxed SIMD (0xfd 0x80 0x02 = i8x16.relaxed_swizzle) and tail_call (0x12).
    let relaxed_simd = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xfd, 0x80, 0x02, 0x1a])]),
    ]);
    assert!(compile_admit_only(&relaxed_simd).is_ok());

    let tail_call_mod = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x12, 0])]),
    ]);
    assert!(compile_admit_only(&tail_call_mod).is_ok());

    // 11. Admitted on x64: multi-memory (`multi-memory`) and shared memory (`threads`, rejected on aarch64).
    let multi_mem = wasm_module(&[section(5, &[2, 0x00, 1, 0x00, 1])]);
    assert!(compile_admit_only(&multi_mem).is_ok());
    let shared_mem = wasm_module(&[section(5, &[1, 0x03, 1, 2])]);
    assert!(compile_admit_only(&shared_mem).is_ok());
    assert!(matches!(
        crate::aarch64::compile_wasm_to_aarch64(
            &shared_mem,
            &crate::aarch64::A64CompileOptions::default()
        ),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 12. Rejected: cdylib import with unsupported signature (e.g. (i32, i32) -> (i32)).
    let mut bad_imp = vec![1];
    enc_str(&mut bad_imp, "wtime:host/1");
    enc_str(&mut bad_imp, "bad");
    bad_imp.push(0x00);
    leb_u32(&mut bad_imp, 0);
    let bad_imp_mod = wasm_module(&[type_sec(&[(&[0x7f, 0x7f], &[0x7f])]), section(2, &bad_imp)]);
    assert!(matches!(
        compile_admit_only(&bad_imp_mod),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 13. Rejected: malformed Wasm -> Failed (NOT AdmissionRejected, so CLI exits 1 not 4!).
    assert!(matches!(
        compile_admit_only(b"not-wasm"),
        Err(X64CompileError::Failed(_))
    ));

    // 14. Synthetic `DecodedModule` defense-in-depth admission rejections (§4.3.3):
    //     descriptor types, ImportKind::ExactFunc, MAX_TOTAL_SIG_ARITY expansion,
    //     > MAX_EXPORTS, malformed `start` signature, MAX_AGGREGATE_BR_TABLE_ENTRIES,
    //     and MAX_BLOCKS_PER_FN.
    let base_empty = || {
        wtime_validate::validate(
            &wasm_module(&[]),
            &x64_validate_features(),
            &x64_validate_limits(),
        )
        .unwrap()
        .decoded()
        .clone()
    };

    // (a) Descriptor type (`st.descriptor.is_some()` / `st.describes.is_some()`).
    let mut dm_desc = base_empty();
    dm_desc.type_groups.push(wtime_types::TypeGroup {
        explicit: false,
        types: vec![wtime_types::SubType {
            final_: true,
            supertype: None,
            descriptor: Some(wtime_types::TypeIdx(0)),
            describes: None,
            composite: wtime_types::CompositeType::Func(FuncType {
                params: vec![],
                results: vec![],
            }),
        }],
    });
    assert!(
        admit_x64_module(&dm_desc).is_err(),
        "descriptor type must be rejected"
    );

    // (b) `ImportKind::ExactFunc`.
    let mut dm_exact = base_empty();
    dm_exact.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_exact.imports.push(wtime_validate::Import {
        module: "env".into(),
        name: "exact".into(),
        kind: wtime_validate::ImportKind::ExactFunc(wtime_types::TypeIdx(0)),
    });
    assert!(
        admit_x64_module(&dm_exact).is_err(),
        "ImportKind::ExactFunc must be rejected"
    );

    // (c) `MAX_TOTAL_SIG_ARITY` via wide-result signature expansion across call sites.
    let mut dm_arity = base_empty();
    dm_arity.types.push(FuncType {
        params: vec![],
        results: vec![ValType::I32; 1000],
    });
    dm_arity.functions.push(wtime_types::TypeIdx(0));
    dm_arity.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![
            wtime_validate::Instruction {
                opcode: 0x10,
                immediate: wtime_validate::Immediate::Index(0)
            };
            1005
        ],
        offsets: vec![0; 1005],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    assert!(
        admit_x64_module(&dm_arity).is_err(),
        "MAX_TOTAL_SIG_ARITY expansion must be rejected"
    );

    // (d) Export count > MAX_EXPORTS.
    let mut dm_exps = base_empty();
    dm_exps.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_exps.functions.push(wtime_types::TypeIdx(0));
    dm_exps.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![],
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    dm_exps.exports = (0..=crate::x64::module::MAX_EXPORTS)
        .map(|i| wtime_validate::Export {
            name: format!("e{i}"),
            kind: wtime_validate::ExternalKind::Func,
            index: 0,
        })
        .collect();
    assert!(
        admit_x64_module(&dm_exps).is_err(),
        "> MAX_EXPORTS must be rejected"
    );

    // (e) Malformed `start` function signature (`(i32)->()` instead of `()->()`).
    let mut dm_start = base_empty();
    dm_start.types.push(FuncType {
        params: vec![ValType::I32],
        results: vec![],
    });
    dm_start.functions.push(wtime_types::TypeIdx(0));
    dm_start.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![],
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    dm_start.start = Some(wtime_types::FuncIdx(0));
    assert!(
        admit_x64_module(&dm_start).is_err(),
        "malformed start signature must be rejected"
    );

    // (f) Aggregate `br_table` entries > MAX_AGGREGATE_BR_TABLE_ENTRIES.
    let mut dm_brt = base_empty();
    dm_brt.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_brt.functions.push(wtime_types::TypeIdx(0));
    let big_targets: Box<[u32]> = vec![0u32; 1_000_000].into_boxed_slice();
    dm_brt.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![
            wtime_validate::Instruction {
                opcode: 0x0e,
                immediate: wtime_validate::Immediate::BrTable(big_targets, 0),
            };
            5
        ],
        offsets: vec![0; 5],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    assert!(
        admit_x64_module(&dm_brt).is_err(),
        "MAX_AGGREGATE_BR_TABLE_ENTRIES overflow must be rejected"
    );

    // (g) `MAX_BLOCKS_PER_FN` cap enforced by IR lowering.
    let mut dm_blks = base_empty();
    dm_blks.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_blks.functions.push(wtime_types::TypeIdx(0));
    let n_blocks = crate::x64::module::MAX_BLOCKS_PER_FN + 2;
    let mut insns = Vec::with_capacity(n_blocks * 2 + 1);
    for _ in 0..n_blocks {
        insns.push(wtime_validate::Instruction {
            opcode: 0x02,
            immediate: wtime_validate::Immediate::Block(-64),
        });
        insns.push(wtime_validate::Instruction {
            opcode: 0x0b,
            immediate: wtime_validate::Immediate::None,
        });
    }
    insns.push(wtime_validate::Instruction {
        opcode: 0x0b,
        immediate: wtime_validate::Immediate::None,
    });
    dm_blks.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: insns,
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    let mod_blks = admit_x64_module(&dm_blks).unwrap();
    assert!(
        lower_wasm_to_ir(&dm_blks, &mod_blks, 0).is_err(),
        "MAX_BLOCKS_PER_FN overflow must be rejected"
    );
}

#[test]
#[ignore = "requires external gdev game.wasm"]
fn verify_ir_and_alloc_pass_on_unopt_and_opt_for_gdev_if_present() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../gdev/.pen/runtime/game.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let validated =
        wtime_validate::validate(&bytes, &x64_validate_features(), &x64_validate_limits())
            .expect("gdev game.wasm should validate under Stage 1 features");
    let decoded = validated.decoded();
    let module = admit_x64_module(decoded).expect("gdev game.wasm should pass Stage 1 admission");
    // Verify a deterministic sample of >600 real gdev functions in BOTH raw unopt AND full Stage 2 opt
    // (including inlining, effect analysis, LICM, GVN/BCE, diamond if-conversion, and Step 8a/8b elision)!
    let mut stage2_irs: Vec<IrFunc> = (0..decoded.code.len())
        .map(|bi| lower_wasm_to_ir(decoded, &module, module.imports.len() + bi).unwrap())
        .collect();
    crate::x64::opt::inline_small_helpers(&mut stage2_irs, &module, None).unwrap();
    let effects = crate::x64::opt::compute_module_effects(&stage2_irs, &module, None).unwrap();
    for bi in (0..decoded.code.len()).step_by(8) {
        let fi = module.imports.len() + bi;
        let ir_u = lower_wasm_to_ir_unopt(decoded, &module, fi).unwrap();
        verify_ir(&ir_u, &module).unwrap();
        let alloc_u = allocate(&ir_u).unwrap();
        verify_alloc(&ir_u, &alloc_u).unwrap();

        crate::x64::opt::optimize_func_stage2(&mut stage2_irs[bi], &module, &effects, None)
            .unwrap();
        verify_ir(&stage2_irs[bi], &module).unwrap();
        let alloc_o = allocate(&stage2_irs[bi]).unwrap();
        verify_alloc(&stage2_irs[bi], &alloc_o).unwrap();
    }
    // Full parallel build determinism check: `--jobs 1` vs `--jobs 8` MUST emit byte-identical `.so`!
    let so_j1 = compile_wasm_to_x64_so(
        &bytes,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 1,
            deadline: None,
            opt: true,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    let so_j8 = compile_wasm_to_x64_so(
        &bytes,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 8,
            deadline: None,
            opt: true,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        so_j1, so_j8,
        "x64 parallel compilation must produce 100% deterministic ELF bytes"
    );
}

#[test]
fn baseline_preserves_validation_errors_and_mixed_tier_output_across_worker_counts() {
    // Force the large-module path with an inert custom section. The callee
    // uses SIMD so direct and fallback code must agree across both schedules.
    let callee = [0x41, 0, 0xfd, 0x0f, 0x1a, 0x20, 0]; // i8x16.splat
    let build = |last: &[u8]| {
        wasm_module(&[
            section(0, &vec![0; 256 * 1024]),
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0]),
            export_sec(&[("run", 0, 1)]),
            code_sec(&[
                enc_body(&[], &callee),
                enc_body(&[], &[0x20, 0, 0x10, 0]),
                enc_body(&[], last),
            ]),
        ])
    };
    let compile = |bytes: &[u8], jobs| {
        crate::x64::compile_wasm_to_x64_baseline(
            bytes,
            &X64CompileOptions {
                jobs,
                ..Default::default()
            },
        )
    };
    // Mix a retained call and br_table with inline and wide constants.
    // The full and projected paths index the retained operands differently.
    let valid = build(&[
        0x20, 0, 0x10, 0, // call
        0x42, 0x7f, 0xa7, 0x6a, // add low bits of i64.const -1
        0x44, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f, 0xbd, 0xa7, 0x73, // xor f64 bits
        0x02, 0x40, 0x20, 0, 0x0e, 1, 0, 0, 0xb, // br_table inside a block
    ]);
    assert_eq!(compile(&valid, 1).unwrap(), compile(&valid, 3).unwrap());
    // A nonstandard IR limit selects the full validation path. The limit
    // is still well above this fixture's size and cannot affect output.
    let mut full = X64CompileOptions::default();
    full.fn_limits.max_blocks_per_fn -= 1;
    assert_eq!(
        compile_wasm_to_x64_so(&valid, &Default::default()).unwrap(),
        compile_wasm_to_x64_so(&valid, &full).unwrap()
    );
    // An invalid local index in the last function must never reach codegen.
    let invalid = build(&[0x20, 1]);
    let expected = compile_wasm_to_x64_so(&invalid, &Default::default()).unwrap_err();
    for jobs in [1, 3] {
        assert_eq!(
            compile(&invalid, jobs).unwrap_err().to_string(),
            expected.to_string()
        );
    }
}

#[test]
fn baseline_incremental_matches_clean_after_edits_and_missing_code() {
    use crate::x64::{
        compile_wasm_to_x64_baseline, compile_wasm_to_x64_so_with_pending_save, inc_cache,
        wait_pending_inc_cache_save,
    };
    let root = crate::build::create_fresh_test_root("wtime-x64-baseline-edit");
    let opts = X64CompileOptions {
        jobs: 2,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some([5; 32]),
        ..Default::default()
    };
    let module = |imm: u8| {
        wasm_module(&[
            section(0, &vec![0; 256 * 1024]),
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0]),
            export_sec(&[("run", 0, 2)]),
            code_sec(&[
                enc_body(&[], &[0x20, 0, 0x41, imm, 0x6a]),
                enc_body(&[], &[0x20, 0, 0x10, 0]),
                enc_body(&[], &[0x20, 0, 0x10, 1]),
            ]),
        ])
    };
    let build = |wasm: &[u8]| {
        let (_, scan) = inc_cache::scan_wasm_for_x64_build(wasm, 2).unwrap();
        let (image, pending) =
            compile_wasm_to_x64_so_with_pending_save(wasm, &opts, Some(scan), true)?;
        if let Some(pending) = pending {
            wait_pending_inc_cache_save(pending, None);
        }
        Ok::<_, X64CompileError>(image)
    };
    let first = build(&module(2)).unwrap();
    let edited = module(3);
    let second = build(&edited).unwrap();
    assert_ne!(first, second);
    assert_eq!(
        second,
        compile_wasm_to_x64_baseline(&edited, &opts).unwrap()
    );
    let files = |extension: &str| {
        std::fs::read_dir(root.0.join("x64-inc"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| p.extension().is_some_and(|x| x == extension))
            .unwrap()
    };
    assert!(files("delta").is_file());
    std::fs::remove_file(files("bin")).unwrap();
    assert_eq!(build(&edited).unwrap(), second);
    // Changed bodies must be validated even when their signatures are unchanged.
    let mut invalid = module(4);
    let i = invalid
        .windows(5)
        .position(|s| s == [0x20, 0, 0x41, 4, 0x6a])
        .unwrap();
    invalid[i + 1] = 1;
    assert!(build(&invalid).is_err());
}

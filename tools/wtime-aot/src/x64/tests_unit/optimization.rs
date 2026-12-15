use super::*;

#[test]
fn stage2_opt_inlining_licm_wrap_bce_diamond_and_stack_trap_elision() {
    use crate::x64::opt;

    // Module 1 (bounded 1-page memory):
    //   g0 = mut i32 (10, pinned), g1 = mut i32 (20, read-only inside licm_fn)
    //   f0: small_leaf(x) = x * 3 + 7 (internal, pure, inlined into f2, elided stack + !fn_can_trap)
    //   f1: medium_pure(x) = >144 pure adds/xors (internal, NOT inlined due to >144 insts, still elided stack + !fn_can_trap!)
    //   f2: entry_caller(x) = calls f0(x) + f1(x) + diamond if(x > 5){x+1}else{x-1} (exported -> retains stack check + elided_callee_stack_bytes > 0!)
    //   f3: rec_fn(x) = if x <= 0 { 0 } else { rec_fn(x-1) + 1 } (recursive -> MUST retain stack check!)
    //   f4: tbl_fn(x) = x + 2 (in call_indirect table -> MUST retain stack check!)
    //   f5: licm_fn(n) = loop reading g1 (pure -> hoisted!) and conditionally loading mem[n] + dividing by n (trapping -> NEVER hoisted!)
    //   f6: wrap_bce(p) = load(p) + load(p + 8) -> in 1-page memory, p + 8 MUST fold to (p, offset=8)!
    let mut glob_p = vec![2];
    glob_p.extend_from_slice(&[0x7f, 1, 0x41, 10, 0x0b]); // g0
    glob_p.extend_from_slice(&[0x7f, 1, 0x41, 20, 0x0b]); // g1

    let b0 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 7, 0x6a]; // small_leaf
    let mut b1 = vec![0x20, 0];
    for k in 1..=160i32 {
        // Alternate add & xor so local folding doesn't collapse below the single-caller 144-inst cap.
        b1.push(0x41);
        leb_i32(&mut b1, k);
        b1.push(if k % 2 == 0 { 0x6a } else { 0x73 });
    }
    // f2: call f0(x) + call f1(x) + if(x >s 5){x+1}else{x-1} + write g0 so g0 is pinned, write g1 in f2 only
    let b2 = vec![
        0x23, 0, 0x20, 0, 0x6a, 0x24, 0, // g0 += x (makes g0 hottest -> pinned!)
        0x20, 0, 0x24, 1, // g1 = x (makes g1 mutable/unfolded!)
        0x20, 0, 0x10, 0, // call f0
        0x20, 0, 0x10, 1, // call f1
        0x6a, 0x20, 0, 0x41, 5, 0x4a, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6a, 0x05, 0x20, 0, 0x41, 1,
        0x6b, 0x0b, 0x6a, 0x20, 0, 0x10, 3, 0x6a, // call rec_fn
        0x20, 0, 0x41, 0, 0x11, 0, 0, 0x6a, // call_indirect tbl_fn
    ];
    let b3 = vec![
        0x20, 0, 0x41, 0, 0x4c, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x10, 3, 0x41,
        1, 0x6a, 0x0b,
    ];
    let b4 = vec![0x20, 0, 0x41, 2, 0x6a];
    // f5(n): local i=0, sum=0; loop { br_if(i >=u n); sum += global.get g1 + memory.size; if (i > 0) { sum += load(n) + (100 / n); } i += 1; br loop; }
    let b5 = vec![
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 2, 0x23, 1, 0x3f, 0, 0x6a,
        0x6a, 0x21, 2, // sum += g1 + mem.size
        0x20, 1, 0x41, 0, 0x4a, 0x04, 0x40, 0x20, 2, 0x20, 0, 0x28, 2, 0, 0x41, 100, 0x20, 0, 0x6d,
        0x6a, 0x6a, 0x21, 2, 0x0b, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];
    // f6(p): load(p) + load(p + 8)
    let b6 = vec![
        0x20, 0, 0x28, 2, 0, 0x20, 0, 0x41, 8, 0x6a, 0x28, 2, 0, 0x6a,
    ];

    let build_mod = |mem_sec: &[u8]| {
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0, 0, 0, 0, 0]),
            section(4, &[1, 0x70, 0x00, 1]), // funcref table len=1
            section(5, mem_sec),
            section(6, &glob_p),
            export_sec(&[
                ("entry_caller", 0, 2),
                ("licm_fn", 0, 5),
                ("wrap_bce", 0, 6),
            ]),
            section(9, &[1, 0x00, 0x41, 0, 0x0b, 1, 4]), // table[0] = f4
            code_sec(&[
                enc_body(&[], &b0),
                enc_body(&[], &b1),
                enc_body(&[], &b2),
                enc_body(&[], &b3),
                enc_body(&[], &b4),
                enc_body(&[(2, 0x7f)], &b5),
                enc_body(&[], &b6),
            ]),
        ])
    };

    // Bounded growable 4-page memory (`min=1, max=4` -> 256 KiB < 4 GiB, non-fixed so MemSize is NOT const-folded):
    let wasm_1p = build_mod(&[1, 0x01, 1, 4]);
    let val = wtime_validate::validate(&wasm_1p, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }
    let allocs: Vec<_> = irs.iter().map(|ir| allocate(ir).unwrap()).collect();
    for (ir, al) in irs.iter().zip(&allocs) {
        verify_alloc(ir, al).unwrap();
    }
    let fn_can_trap = opt::run_stack_and_trap_elision(&mut irs, &allocs, &module, None).unwrap();

    // 1. Small leaf f0 was inlined into f2 (no Op::Call { func: 0 } left in f2!), while f1 was NOT inlined.
    let f2_calls: Vec<u32> = irs[2]
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|i| {
            if let Op::Call { func, .. } = i.op {
                Some(func)
            } else {
                None
            }
        })
        .collect();
    assert!(
        !f2_calls.contains(&0),
        "small_leaf f0 must be inlined into f2"
    );
    assert!(
        f2_calls.contains(&1),
        "medium_pure f1 (>144 insts) must remain a direct call"
    );

    // 2. Diamond if/else in f2 converted to branchless Op::CmpSelect!
    assert!(
        irs[2]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::CmpSelect { .. }))),
        "trivial pure diamond in f2 must lower to Op::CmpSelect"
    );

    // 3. Step 8a + 8b invariants:
    assert!(
        !irs[0].needs_stack_check && !fn_can_trap[0],
        "internal pure leaf f0 elides stack + trap check"
    );
    assert!(
        !irs[1].needs_stack_check && !fn_can_trap[1],
        "internal pure medium f1 elides stack + trap check"
    );
    assert!(
        irs[2].needs_stack_check && fn_can_trap[2],
        "exported f2 MUST retain stack check"
    );
    assert!(
        irs[2].elided_callee_stack_bytes > 0,
        "retaining caller f2 MUST reserve elided callee f1 stack bytes"
    );
    assert!(
        irs[3].needs_stack_check && fn_can_trap[3],
        "recursive f3 MUST retain stack check"
    );
    assert!(
        irs[4].needs_stack_check && fn_can_trap[4],
        "call_indirect target f4 MUST retain stack check"
    );

    // 4. LICM legality in f5: pure GlobalGet(1) & MemSize hoisted into preheader bb0, while trapping Load/Div stay inside loop!
    assert!(
        irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::GlobalGet(1))),
        "loop-invariant GlobalGet(1) must hoist to preheader bb0"
    );
    assert!(
        irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::MemSize)),
        "loop-invariant MemSize must hoist to preheader bb0"
    );
    assert!(
        !irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { .. } | Op::I32Bin(IntBinOp::DivS, _, _))),
        "trapping Load/Div inside loop must NEVER hoist to preheader bb0!"
    );

    // 5. Wrap-safe addressing-mode folding in bounded 1-page memory: f6's second load folds to (p, offset=8)!
    assert!(
        irs[6].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { offset: 8, .. })),
        "bounded 1-page memory must fold load(p + 8) to offset=8"
    );

    // 6. Unbounded 4 GiB memory (`min=1, no max`): load(p + 8) MUST NOT fold (can wrap at 0xffff_fff8)!
    let wasm_4g = build_mod(&[1, 0x00, 1]);
    let val4 = wtime_validate::validate(&wasm_4g, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let dec4 = val4.decoded();
    let mod4 = admit_x64_module(dec4).unwrap();
    let mut irs4: Vec<IrFunc> = (0..dec4.code.len())
        .map(|bi| lower_wasm_to_ir(dec4, &mod4, bi).unwrap())
        .collect();
    let eff4 = opt::compute_module_effects(&irs4, &mod4, None).unwrap();
    opt::optimize_func_stage2(&mut irs4[6], &mod4, &eff4, None).unwrap();
    verify_ir(&irs4[6], &mod4).unwrap();
    assert!(
        !irs4[6].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { offset: 8, .. })),
        "unbounded 4 GiB memory MUST NOT wrap-fold load(p + 8)!"
    );
}

#[test]
fn stage2_audit_br_table_not_inlined_and_val_pool_cap_atomic() {
    use crate::x64::opt;
    // Callee f0 has 0 instructions + a br_table with 64 targets; caller f1 calls f0 twice.
    // `inline_small_helpers` MUST skip f0 (no br_table duplication DoS) and leave f1 valid!
    let mut b0 = vec![0x02, 0x40, 0x20, 0, 0x0e, 64];
    b0.extend(std::iter::repeat_n(0u8, 64));
    b0.push(0); // default
    b0.push(0x0b); // end block
    let b1 = vec![0x20, 0, 0x10, 0, 0x20, 0, 0x10, 0];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[])]),
        func_sec(&[0, 0]),
        export_sec(&[("caller", 0, 1)]),
        code_sec(&[enc_body(&[], &b0), enc_body(&[], &b1)]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    assert!(
        irs[1].br_tables.is_empty(),
        "callee with br_table must not be inlined"
    );
    verify_ir(&irs[1], &module).unwrap();

    // Atomic val_pool rejection: pad caller.val_pool near MAX_VAL_POOL_PER_FN and verify
    // `inline_small_helpers` leaves caller completely intact (no Term::Unreachable corruption!).
    let b_leaf = vec![0x20, 0, 0x41, 1, 0x6a];
    let b_call = vec![0x20, 0, 0x10, 0];
    let wasm2 = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        export_sec(&[("call_leaf", 0, 1)]),
        code_sec(&[enc_body(&[], &b_leaf), enc_body(&[], &b_call)]),
    ]);
    let val2 =
        wtime_validate::validate(&wasm2, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec2 = val2.decoded();
    let mod2 = admit_x64_module(dec2).unwrap();
    let mut irs2: Vec<IrFunc> = (0..dec2.code.len())
        .map(|bi| lower_wasm_to_ir(dec2, &mod2, bi).unwrap())
        .collect();
    // Fill caller's val_pool to MAX_VAL_POOL_PER_FN so cloning callee's return val_range exceeds cap.
    irs2[1].val_pool.resize(
        crate::x64::module::MAX_VAL_POOL_PER_FN,
        crate::x64::ir::Val(0),
    );
    opt::inline_small_helpers(&mut irs2, &mod2, None).unwrap();
    verify_ir(&irs2[1], &mod2).unwrap();
    assert!(
        irs2[1].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 0, .. })),
        "rejected inline due to val_pool cap must leave original Op::Call untouched"
    );
}

#[test]
fn stage25_prune_block_params_const_fold_and_short_jump_relaxation() {
    use crate::x64::asm::RelocTarget;
    use crate::x64::opt;
    use crate::x64::regalloc::AllocConfig;

    // 1. Short-jump relaxation (`rel8` 2B vs `rel32` 5-6B) + exact reloc & jump-table offset shifting:
    let mut a = Asm::new();
    let l_short = a.new_label();
    let l_far = a.new_label();
    a.jmp(l_short);
    a.jcc(Cond::Ne, l_short);
    a.jmp(l_far);
    a.bind(l_short);
    // Emit a local rodata reloc AFTER a relaxed short jump to prove reloc.at shifts accurately.
    let loff = a.intern_f32(1.5f32.to_bits());
    let loff_dup = a.intern_f32(1.5f32.to_bits());
    assert_eq!(
        loff, loff_dup,
        "intern_f32 must deduplicate identical bit patterns"
    );
    a.movss_rip(Xmm::Xmm0, RelocTarget::LocalRodata(loff));
    let jt = a.add_jump_table(&[l_short, l_far]);
    a.lea_rip(Gp::Rax, RelocTarget::LocalRodata(jt));
    // Pad >130 bytes so `l_far` stays rel32 while `l_short` relaxes to rel8.
    for _ in 0..40 {
        a.add_ri(true, Gp::Rax, 1);
    }
    a.bind(l_far);
    a.ret();
    let pre_len = a.code.len();
    a.finish_labels().unwrap();
    // Relaxing `jmp l_short` (-3 B) + `jne l_short` (-4 B) must shrink code by exactly 7 bytes.
    assert_eq!(
        a.code.len(),
        pre_len - 7,
        "short-jump relaxation must shrink rel8 branches accurately"
    );
    assert_eq!(a.code[0], 0xeb, "first jmp must relax to short rel8 (0xeb)");
    assert_eq!(
        a.code[2], 0x75,
        "jcc Cond::Ne must relax to short rel8 (0x75)"
    );
    assert_eq!(a.code[4], 0xe9, "far jmp >127B must stay rel32 (0xe9)");
    assert_eq!(a.relocs.len(), 2);
    assert_eq!(
        a.relocs[0].patch_off,
        4 + 5 + 4,
        "movss_rip reloc patch_off must shift cleanly after rel8 relaxation"
    );
    assert_eq!(
        a.relocs[0].next_ip_off,
        4 + 5 + 8,
        "movss_rip reloc next_ip_off must shift cleanly after rel8 relaxation"
    );

    // 2. Dead loop-carried phi cycle pruning + post-inlining const32 folding:
    // f0: inlineable helper(x): `(x + 15) & -16`
    let mut b0 = vec![0x20, 0, 0x41, 15, 0x6a, 0x41];
    leb_i32(&mut b0, -16);
    b0.push(0x71);
    // f1(n): loop `i` from 0..n, modifying 20 loop-local temporaries (l2..l21) that are OVERWRITTEN
    // before being read in every iteration + calling f0(136) (must const-fold to 144!).
    let mut b1 = Vec::new();
    // l1 = i = 0; l2..l21 = dead/loop-local f32/i32 temporaries
    b1.extend_from_slice(&[0x41, 0, 0x21, 1]);
    b1.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block; loop
    b1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // br_if done (i >=u n)
    for lx in 2u32..22 {
        // lx = i + lx (overwritten every iter, read inside same iter, never loop-carried!)
        b1.push(0x20);
        b1.push(1);
        b1.push(0x41);
        leb_i32(&mut b1, lx as i32);
        b1.push(0x6a);
        b1.push(0x21);
        leb_u32(&mut b1, lx);
    }
    // Use l2 once inside loop, leave l3..l21 unused (dead phi cycles across loop if unpruned!)
    b1.extend_from_slice(&[0x20, 2, 0x1a]); // drop(l2)
    b1.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    // Return f0(136) + i
    b1.push(0x41);
    leb_i32(&mut b1, 136);
    b1.extend_from_slice(&[0x10, 0, 0x20, 1, 0x6a]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]), // fixed 1-page memory -> frees R13!
        export_sec(&[("test_fn", 0, 1)]),
        code_sec(&[enc_body(&[], &b0), enc_body(&[(21, 0x7f)], &b1)]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    assert_eq!(module.fixed32, Some(65_536), "min==max==1 must set fixed32");
    assert_eq!(module.pinned_global, None, "no globals -> R12 freed");

    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| {
            let mut ir = lower_wasm_to_ir(dec, &module, bi).unwrap();
            opt::prune_early_block_params(&mut ir, None).unwrap();
            ir
        })
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    opt::optimize_func_stage2(&mut irs[1], &module, &eff, None).unwrap();
    verify_ir(&irs[1], &module).unwrap();

    // Every single one of the 20 loop-local temporaries must have been pruned from the loop header!
    let max_params = irs[1]
        .blocks
        .iter()
        .skip(1)
        .map(|b| b.params.len())
        .max()
        .unwrap_or(0);
    assert!(
        max_params <= 2,
        "dead loop-carried local cycles must be pruned (got {max_params} params on loop/merge block)"
    );
    // Inlined `f0(136)` -> `(136 + 15) & -16` must constant-fold to `144` (either as `ConstI32(144)`
    // or further folded directly into `I32BinImm(Add, i, 144)`!).
    let has_144 = irs[1].blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i.op,
                Op::ConstI32(144) | Op::I32BinImm(crate::x64::ir::IntBinOp::Add, _, 144)
            )
        })
    });
    assert!(
        has_144,
        "post-inlining const32 folding must fold f0(136) -> 144 (ConstI32 or I32BinImm)"
    );

    // Dynamic R12 + R13 allocation verifier check:
    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        has_bmi2: false,
        allow_xmm16_31: false,
        ..Default::default()
    };
    let alloc = crate::x64::regalloc::allocate_with_config(&irs[1], cfg, None).unwrap();
    crate::x64::verify::verify_alloc_with_config(&irs[1], &alloc, cfg).unwrap();
}

#[test]
fn stage3_bmi2_encodings_zero_byte_jmp_and_live_range_holes() {
    use crate::x64::asm::RelocTarget;
    use crate::x64::ir::{
        Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
    };
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // 1. BMI2 VEX3 encodings verified byte-for-byte against Intel SDM / objdump.
    let mut a = Asm::new();
    a.shlx(false, Gp::Rax, Gp::Rdi, Gp::Rsi);
    assert_eq!(a.code, [0xc4, 0xe2, 0x49, 0xf7, 0xc7]);

    let mut a = Asm::new();
    a.shrx(true, Gp::R8, Gp::R9, Gp::R10);
    assert_eq!(a.code, [0xc4, 0x42, 0xab, 0xf7, 0xc1]);

    let mut a = Asm::new();
    a.sarx(true, Gp::R11, Gp::Rax, Gp::Rcx);
    assert_eq!(a.code, [0xc4, 0x62, 0xf2, 0xf7, 0xd8]);

    let mut a = Asm::new();
    a.rorx(false, Gp::Rdx, Gp::R8, 7);
    assert_eq!(a.code, [0xc4, 0xc3, 0x7b, 0xf0, 0xd0, 0x07]);

    // 2. 0-byte fallthrough `jmp` elimination in `finish_labels()`, shifting labels & relocs accurately.
    let mut a = Asm::new();
    let l_skip = a.new_label();
    let l_next = a.new_label();
    a.jcc(Cond::E, l_skip);
    a.jmp(l_next); // lands directly on l_next -> 5 B -> 0 B!
    a.bind(l_next);
    a.call_reloc(RelocTarget::Func(3));
    a.bind(l_skip);
    a.ret();
    a.finish_labels().unwrap();
    // Expect: 2-byte `je +5` (0x74, 0x05), 5-byte `call rel32`, 1-byte `ret` -> 8 bytes total!
    assert_eq!(a.code.len(), 8);
    assert_eq!(&a.code[0..2], &[0x74, 0x05]);
    assert_eq!(a.code[2], 0xe8);
    assert_eq!(a.code[7], 0xc3);
    assert_eq!(a.relocs.len(), 1);
    assert_eq!(a.relocs[0].patch_off, 3);
    assert_eq!(a.relocs[0].next_ip_off, 7);

    // 3. Exact per-block live-range holes: loop header param `acc` used in latch AND in `exit`
    //    (ordered AFTER latch in RPO!). `acc_next` (computed in latch after `acc`'s last use) must
    //    coalesce into `acc`'s exact register despite `exit` extending `acc`'s hull past latch!
    let mut ir = IrFunc {
        func_index: 0,
        params: vec![Val(0), Val(1)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32; 7],
        val_pool: vec![
            Val(1), // 0: init i = param1
            Val(0), // 1: init acc = param0
            Val(5), // 2: next i = i_next
            Val(4), // 3: next acc = acc_next
            Val(3), // 4: return acc
        ],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        blocks: vec![
            // bb0: Jump bb1(v1, v0)
            Block {
                params: vec![Val(0), Val(1)],
                insts: vec![],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 0, len: 2 },
                },
                is_loop_header: false,
                preds: 0,
            },
            // bb1 (loop header): params (v2=i, v3=acc); if i <u param0 goto bb2 else goto bb3
            Block {
                params: vec![Val(2), Val(3)],
                insts: vec![],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: Val(2),
                    b: Val(0),
                    then_bb: BlockId(2),
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(3),
                    else_args: ValRange::EMPTY,
                },
                is_loop_header: true,
                preds: 2,
            },
            // bb2 (latch): v4 = acc + i; v5 = i + 1; v6 = v4 ^ 7; Jump bb1(v5, v4)
            // Note: v3 dies at inst 0, v4 is live from inst 0 to term; v3 is live again in bb3!
            Block {
                params: vec![],
                insts: vec![
                    Inst {
                        res: Some(Val(4)),
                        op: Op::I32Bin(IntBinOp::Add, Val(3), Val(2)),
                    },
                    Inst {
                        res: Some(Val(5)),
                        op: Op::I32BinImm(IntBinOp::Add, Val(2), 1),
                    },
                    Inst {
                        res: Some(Val(6)),
                        op: Op::I32BinImm(IntBinOp::Xor, Val(4), 7),
                    },
                ],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 2, len: 2 },
                },
                is_loop_header: false,
                preds: 1,
            },
            // bb3 (exit, ordered AFTER bb2 in RPO): return v3 (acc)
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange { start: 4, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
        ],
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
    let alloc = allocate_with_config(&ir, AllocConfig::default(), None).unwrap();
    verify_alloc_with_config(&ir, &alloc, AllocConfig::default()).unwrap();
    assert_eq!(
        alloc.locs[3], alloc.locs[4],
        "live-range holes must let latch update v4 coalesce into loop header param v3"
    );

    // 4. BMI2 `has_bmi2 = true` allows a value to stay in RCX across `Shl`, while `has_bmi2 = false` rejects it!
    ir.blocks[2].insts[0].op = Op::I32Bin(IntBinOp::Shl, Val(3), Val(2));
    let mut forced = allocate_with_config(
        &ir,
        AllocConfig {
            allow_r12: false,
            allow_r13: false,
            has_bmi2: true,
            allow_xmm16_31: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Place loop-invariant `v0` (live across `Shl` in bb2!) explicitly in RCX if not already there.
    let v0_orig = forced.locs[0];
    let rcx_owner = forced.locs.iter().position(|&l| l == Loc::Gp(Gp::Rcx));
    if let Some(oi) = rcx_owner {
        forced.locs[oi] = v0_orig;
    }
    forced.locs[0] = Loc::Gp(Gp::Rcx);
    verify_alloc_with_config(
        &ir,
        &forced,
        AllocConfig {
            allow_r12: false,
            allow_r13: false,
            has_bmi2: true,
            allow_xmm16_31: false,
            ..Default::default()
        },
    )
    .expect("BMI2 mode must allow RCX live across Shl");
    assert!(
        verify_alloc_with_config(
            &ir,
            &forced,
            AllocConfig {
                allow_r12: false,
                allow_r13: false,
                has_bmi2: false,
                allow_xmm16_31: false,
                ..Default::default()
            },
        )
        .is_err(),
        "non-BMI2 mode must reject RCX live across Shl"
    );
}

#[test]
fn stage3_store_to_load_forwarding_guarded_licm_and_triangle_if() {
    use crate::x64::ir::{IntBinOp, LoadKind, Op};
    use crate::x64::opt;

    // f0(p, v, w): store i32 [p+0]=v; store i32 [p+4]=w; load i32 [p+0] -> forwarded (0 loads left!)
    let b0 = vec![
        0x20, 0, 0x20, 1, 0x36, 2, 0, // store [p+0] = v
        0x20, 0, 0x20, 2, 0x36, 2, 4, // store [p+4] = w (disjoint!)
        0x20, 0, 0x28, 2, 0, // load [p+0] -> forwarded to v!
    ];
    // f1(p, v, w): store i32 [p+0]=v; store i32 [p+2]=w; load i32 [p+0] -> overlaps! load MUST remain!
    let b1 = vec![
        0x20, 0, 0x20, 1, 0x36, 2, 0, 0x20, 0, 0x20, 2, 0x36, 2, 2, 0x20, 0, 0x28, 2, 0,
    ];
    // f2(d): local i=0, sum=0; loop { br_if(i >=u d); sum += 100u / d; i += 1; br loop; } -> guarded LICM hoists DivU!
    let b2 = vec![
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if(i >=u d) exit
        0x20, 2, 0x41, 0xe4, 0x00, 0x20, 0, 0x6e, 0x6a, 0x21, 2, // sum += 100u / d
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];
    // f3(x): local y = 0; if x != 0 { y = x - 1 }; return y -> triangle if-conversion to CmpSelect!
    let b3 = vec![
        0x20, 0, 0x41, 0, 0x47, 0x04, 0x40, 0x20, 0, 0x41, 1, 0x6b, 0x21, 1, 0x0b, 0x20, 1,
    ];
    // f4(dst, src): load [src+0] + load [src+12] (proves src+16 checked), then memory.copy(dst, src, 16) -> src_checked == true!
    let b4 = vec![
        0x20, 1, 0x28, 2, 0, 0x1a, 0x20, 1, 0x28, 2, 12, 0x1a, 0x20, 0, 0x20, 1, 0x41, 16, 0xfc,
        0x0a, 0x00, 0x00, 0x41, 0,
    ];

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f, 0x7f], &[0x7f]),
            (&[0x7f], &[0x7f]),
            (&[0x7f, 0x7f], &[0x7f]),
        ]),
        func_sec(&[0, 0, 1, 1, 2]),
        section(5, &[1, 0x01, 1, 4]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[(2, 0x7f)], &b2),
            enc_body(&[(1, 0x7f)], &b3),
            enc_body(&[], &b4),
        ]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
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
        !irs[0]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::Load { .. }))),
        "disjoint store [p+4] must not kill store-to-load forwarding of [p+0]"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::Load {
                    kind: LoadKind::I32,
                    ..
                }
            ))),
        "overlapping store [p+2] MUST kill forwarding of [p+0]"
    );
    // In f2, `DivU` must be hoisted out of the loop body into a non-loop guarded preheader!
    let loop_hdrs: Vec<usize> = irs[2]
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(bi, b)| b.is_loop_header.then_some(bi))
        .collect();
    assert!(!loop_hdrs.is_empty());
    let div_in_non_loop = irs[2].blocks.iter().any(|b| {
        !b.is_loop_header
            && b.preds == 1
            && b.insts
                .iter()
                .any(|i| matches!(i.op, Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, _, _)))
    });
    assert!(
        div_in_non_loop,
        "guarded LICM must hoist divisor-guarded DivU into a non-loop preheader"
    );
    assert!(
        irs[3]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::CmpSelect { .. }))),
        "triangle if without else must convert to Op::CmpSelect"
    );
    assert!(
        irs[4]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::MemCopyConst {
                    len: 16,
                    src_checked: true,
                    dst_checked: false,
                    ..
                }
            ))),
        "MemCopyConst BCE must elide dominated src bounds check while retaining unchecked dst"
    );
}

#[test]
fn stage4_hills_ir_loop_versioning_short_circuit_and_parallel_admit() {
    use crate::x64::ir::{Op, Term};

    // 1. `image_filter.wasm` fixture: verify `version_checked_counted_loops` emits checked fast
    //    loops with folded `+4096` offset, and both `verify_ir` and `verify_alloc` pass!
    let img_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm");
    let img_wasm = std::fs::read(&img_path).expect("read image_filter.wasm");
    let val = wtime_validate::validate(
        &img_wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 1).unwrap();
    let eff = crate::x64::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
    crate::x64::verify::verify_ir(&ir, &module).unwrap();
    let alloc = crate::x64::regalloc::allocate(&ir).unwrap();
    crate::x64::verify::verify_alloc(&ir, &alloc).unwrap();
    let has_folded_checked_load = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|ins| {
            matches!(
                ins.op,
                Op::Load {
                    offset: 4096,
                    checked: true,
                    ..
                }
            )
        })
    });
    let has_folded_checked_store = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|ins| {
            matches!(
                ins.op,
                Op::Store {
                    offset: 4096,
                    checked: true,
                    ..
                }
            )
        })
    });
    assert!(
        has_folded_checked_load && has_folded_checked_store,
        "image_filter must version both counted loops with checked=true and folded +4096 offset"
    );

    // 2. `graph_bfs.wasm` fixture: verify `split_short_circuit_branches` eliminated `Or` before
    //    `BranchIf` in `run` (after inlining `$edge`) and passes IR/alloc verification.
    let bfs_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm");
    let bfs_wasm = std::fs::read(&bfs_path).expect("read graph_bfs.wasm");
    let val_bfs = wtime_validate::validate(
        &bfs_wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let mod_bfs = crate::x64::module::admit_x64_module(val_bfs.decoded()).unwrap();
    let mut irs_bfs: Vec<_> = (0..val_bfs.decoded().code.len())
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val_bfs.decoded(), &mod_bfs, bi).unwrap())
        .collect();
    crate::x64::opt::inline_small_helpers(&mut irs_bfs, &mod_bfs, None).unwrap();
    let eff_bfs = crate::x64::opt::compute_module_effects(&irs_bfs, &mod_bfs, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut irs_bfs[2], &mod_bfs, &eff_bfs, None).unwrap();
    crate::x64::verify::verify_ir(&irs_bfs[2], &mod_bfs).unwrap();
    let alloc_bfs = crate::x64::regalloc::allocate(&irs_bfs[2]).unwrap();
    crate::x64::verify::verify_alloc(&irs_bfs[2], &alloc_bfs).unwrap();
    let has_or_inst = irs_bfs[2].blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|ins| matches!(ins.op, Op::I32Bin(crate::x64::ir::IntBinOp::Or, _, _)))
    });
    assert!(
        !has_or_inst,
        "graph_bfs `Or(eq1, eq2)` branch must be split into short-circuit CmpBranch"
    );
    let cmp_branches = irs_bfs[2]
        .blocks
        .iter()
        .filter(|bb| matches!(bb.term, Term::CmpBranch { .. }))
        .count();
    assert!(
        cmp_branches >= 4,
        "expected short-circuit CmpBranch fusion in graph_bfs (got {cmp_branches})"
    );

    // 3. Parallel `admit_x64_module_with_budget` (>= 256 functions) + incremental cache parity on
    //    both unchanged-callees/effects edit AND changed-callees/effects edit.
    let build_big = |edit_kind: u8| -> Vec<u8> {
        let n_fns = 300usize;
        let mut func_types = vec![0u8; n_fns];
        func_types[0] = 0;
        let mut bodies = Vec::with_capacity(n_fns);
        for i in 0..n_fns {
            let body = if i == 0 {
                match edit_kind {
                    0 => vec![0x20, 0, 0x41, 1, 0x6a], // x + 1
                    1 => vec![0x20, 0, 0x41, 2, 0x6a], // x + 2 (same callees & effects -> fast path!)
                    _ => vec![0x20, 0, 0x41, 0, 0x20, 0, 0x36, 2, 0, 0x41, 3, 0x6a], // writes mem!
                }
            } else if i == 150 {
                // call_indirect via table 1
                vec![0x20, 0, 0x20, 0, 0x11, 0, 1]
            } else if i == 290 {
                // call_indirect via table 0
                vec![0x20, 0, 0x20, 0, 0x11, 0, 0]
            } else {
                // call f0(x) + i
                let mut b = vec![0x20, 0, 0x10, 0, 0x41];
                leb_i32(&mut b, (i & 31) as i32);
                b.push(0x6a);
                b
            };
            bodies.push(enc_body(&[], &body));
        }
        let mut fsec = Vec::new();
        leb_u32(&mut fsec, n_fns as u32);
        fsec.extend_from_slice(&func_types);
        let mut csec = Vec::new();
        leb_u32(&mut csec, n_fns as u32);
        for b in bodies {
            csec.extend_from_slice(&b);
        }
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            section(3, &fsec),
            section(4, &[2, 0x70, 0x01, 1, 1, 0x70, 0x01, 1, 1]),
            section(5, &[1, 0x01, 1, 1]),
            export_sec(&[("f0", 0, 0), ("f150", 0, 150), ("f290", 0, 290)]),
            section(
                9,
                &[
                    2, 0x00, 0x41, 0, 0x0b, 1, 0, 0x02, 1, 0x41, 0, 0x0b, 0x00, 1, 0,
                ],
            ),
            section(10, &csec),
        ])
    };
    let root = crate::build::create_fresh_test_root("wtime-aot-stage4-big");
    let opts_inc = X64CompileOptions {
        jobs: 4,
        opt: true,
        verify: true,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some([0x5au8; 32]),
        ..Default::default()
    };
    let opts_cold = X64CompileOptions {
        inc_cache_dir: None,
        ..opts_inc.clone()
    };
    for edit_kind in [0u8, 1, 2] {
        let w = build_big(edit_kind);
        let so_inc = compile_wasm_to_x64_so(&w, &opts_inc).unwrap();
        let so_cold = compile_wasm_to_x64_so(&w, &opts_cold).unwrap();
        assert_eq!(
            so_inc, so_cold,
            "300-fn parallel admit + inc cache parity failed on edit_kind={edit_kind}"
        );
    }
}

#[test]
fn stage5_wave2_rotation_alignment_memcopy_forward_and_inc_v6() {
    use crate::x64::asm::{Asm, Cond, Gp, RelocTarget};
    use crate::x64::ir::{Op, StoreKind, Term};
    use crate::x64::opt;

    // 1. `graph_bfs.wasm` + `image_filter.wasm`: verify loop rotation turns top-tested loops into
    //    bottom-tested loops (`is_loop_header` blocks contain actual loop work) and hot-fallthrough
    //    layout keeps loop latches contiguous while sinking cold side bodies.
    {
        let bfs_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm");
        let bfs_wasm = std::fs::read(&bfs_path).expect("read graph_bfs.wasm");
        let val = wtime_validate::validate(
            &bfs_wasm,
            &crate::x64::module::x64_validate_features(),
            &crate::x64::module::x64_validate_limits(),
        )
        .unwrap();
        let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..val.decoded().code.len())
            .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
        opt::optimize_func_stage2(&mut irs[2], &module, &eff, None).unwrap();
        verify_ir(&irs[2], &module).unwrap();
        let alloc = crate::x64::regalloc::allocate(&irs[2]).unwrap();
        verify_alloc(&irs[2], &alloc).unwrap();

        let inner_hdr_oi = alloc
            .block_order
            .iter()
            .position(|&b| {
                let bb = &irs[2].blocks[b as usize];
                bb.is_loop_header
                    && matches!(bb.term, Term::CmpBranch { .. })
                    && bb.insts.is_empty()
            })
            .expect("expected rotated inner loop header in graph_bfs");
        let next_b = alloc.block_order[inner_hdr_oi + 1];
        let next_has_store = irs[2].blocks[next_b as usize]
            .insts
            .iter()
            .any(|ins| matches!(ins.op, Op::Store { .. }));
        assert!(
            !next_has_store,
            "hot-fallthrough layout must sink store-heavy `hit` block out of line after inner loop latch"
        );
    }
    {
        let img_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm");
        let img_wasm = std::fs::read(&img_path).expect("read image_filter.wasm");
        let val = wtime_validate::validate(
            &img_wasm,
            &crate::x64::module::x64_validate_features(),
            &crate::x64::module::x64_validate_limits(),
        )
        .unwrap();
        let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..val.decoded().code.len())
            .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
        opt::optimize_func_stage2(&mut irs[1], &module, &eff, None).unwrap();
        verify_ir(&irs[1], &module).unwrap();
        let alloc = crate::x64::regalloc::allocate(&irs[1]).unwrap();
        verify_alloc(&irs[1], &alloc).unwrap();

        let fast_rotated_hdrs = irs[1]
            .blocks
            .iter()
            .filter(|bb| {
                bb.is_loop_header
                    && bb.insts.iter().any(|ins| {
                        matches!(
                            ins.op,
                            Op::Load { checked: true, .. } | Op::Store { checked: true, .. }
                        )
                    })
            })
            .count();
        assert!(
            fast_rotated_hdrs >= 2,
            "both fast versioned loops in image_filter must rotate (got {fast_rotated_hdrs})"
        );
    }

    // 2. `Asm::mark_align16`: verify exact 16-byte alignment, relocation offset preservation across
    //    NOP padding, and safe skipping when padding would overflow a crossing `rel8` branch.
    {
        let mut a = Asm::new();
        let lbl_loop = a.new_label();
        let lbl_exit = a.new_label();
        a.nop(); // 1 B -> call at 1..6 (`next_ip_off == 6`)
        a.call_reloc(RelocTarget::Func(0));
        let pre_reloc_patch = a.relocs[0].patch_off;
        let pre_reloc_next = a.relocs[0].next_ip_off;
        a.mark_align16(lbl_loop);
        a.bind(lbl_loop);
        a.call_reloc(RelocTarget::Func(1));
        let post_reloc_orig_patch = a.relocs[1].patch_off;
        a.cmp_ri(false, Gp::Rax, 0);
        a.jcc(Cond::E, lbl_exit);
        a.jmp(lbl_loop);
        a.bind(lbl_exit);
        a.ret();
        a.finish_labels().unwrap();

        assert_eq!(
            a.relocs[0].patch_off, pre_reloc_patch,
            "reloc ending right before aligned label must keep patch_off unshifted"
        );
        assert_eq!(
            a.relocs[0].next_ip_off, pre_reloc_next,
            "reloc ending right before aligned label must keep next_ip_off unshifted"
        );
        assert_eq!(
            a.relocs[1].patch_off,
            post_reloc_orig_patch + 10,
            "reloc starting at aligned label must shift forward by exact NOP pad (10 B)"
        );
        assert_eq!(
            (a.relocs[1].patch_off - 1) & 15,
            0,
            "aligned loop header start must sit on an exact 16-byte boundary"
        );
    }
    {
        // `rel8` / `align16` boundary safety: forward `jcc` crosses a misaligned `align16` label
        // with displacement `+124`; keeping it `rel32` preserves 16-byte alignment of `lbl_mid`
        // without overflowing `i8` (1 B nop + 6 B `je rel32` + 9 B align pad => `lbl_mid` at 16,
        // displacement `+133` to `lbl_far`).
        let mut a = Asm::new();
        let lbl_mid = a.new_label();
        let lbl_far = a.new_label();
        a.nop();
        a.jcc(Cond::E, lbl_far);
        a.mark_align16(lbl_mid);
        a.bind(lbl_mid);
        for _ in 0..124 {
            a.nop();
        }
        a.bind(lbl_far);
        a.ret();
        a.finish_labels().unwrap();
        assert_eq!(
            &a.code[1..3],
            &[0x0f, 0x84],
            "crossing jcc near +127 B must stay je rel32 to preserve align16 headroom"
        );
        let disp = i32::from_le_bytes(a.code[3..7].try_into().unwrap());
        assert_eq!(
            disp, 133,
            "je rel32 displacement must include the exact 9 B alignment pad (+133)"
        );
    }

    // 3. `MemCopyConst` store-to-load forwarding + checked-store offset folding in counted loops.
    {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        body.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]);
        body.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x21, 2]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 0, 0x21, 3]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 8, 0x21, 4]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 16, 0x21, 5]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 24, 0x21, 6]);
        body.extend_from_slice(&[0x20, 2, 0x20, 3, 0x20, 5, 0xa0, 0x39, 3, 0]);
        body.extend_from_slice(&[0x20, 2, 0x20, 4, 0x20, 6, 0xa0, 0x39, 3, 8]);
        body.extend_from_slice(&[0x20, 2, 0x41]);
        leb_i32(&mut body, 4096);
        body.extend_from_slice(&[0x6a, 0x20, 2, 0x41, 32, 0xfc, 0x0a, 0, 0]);
        body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
        let wasm = wasm_module(&[
            type_sec(&[(&[0x7f], &[])]),
            func_sec(&[0]),
            section(5, &[1, 0x01, 2, 2]),
            export_sec(&[("f", 0, 0)]),
            code_sec(&[enc_body(&[(2, 0x7f), (4, 0x7c)], &body)]),
        ]);
        let val = wtime_validate::validate(
            &wasm,
            &crate::x64::module::x64_validate_features(),
            &crate::x64::module::x64_validate_limits(),
        )
        .unwrap();
        let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
        let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
        let eff = opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
        opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
        verify_ir(&ir, &module).unwrap();

        let has_memcopy = ir.blocks.iter().any(|b| {
            b.insts
                .iter()
                .any(|ins| matches!(ins.op, Op::MemCopyConst { .. }))
        });
        assert!(
            !has_memcopy,
            "fully register-resident 32B MemCopyConst must be forwarded to direct checked f64 stores"
        );
        let folded_dest_bytes: usize = ir
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .map(|ins| match ins.op {
                Op::Store {
                    kind: StoreKind::F64,
                    offset: 4096 | 4104 | 4112 | 4120,
                    checked: true,
                    ..
                } => 8,
                Op::Store {
                    kind: StoreKind::V128,
                    offset: 4096 | 4112,
                    checked: true,
                    ..
                } => 16,
                _ => 0,
            })
            .sum();
        assert!(
            folded_dest_bytes >= 32,
            "forwarded f64/v128 stores must fold +4096 base offset (got {folded_dest_bytes} bytes)"
        );
        let has_bce_free_loop = ir.blocks.iter().any(|b| {
            b.is_loop_header
                && b.insts.iter().any(|ins| {
                    matches!(
                        ins.op,
                        Op::Store {
                            kind: StoreKind::F64 | StoreKind::V128,
                            offset: 4096,
                            checked: true,
                            ..
                        }
                    )
                })
                && !b
                    .insts
                    .iter()
                    .any(|ins| matches!(ins.op, Op::BoundsCheck { .. }))
        });
        assert!(
            has_bce_free_loop,
            "versioned rotated fast loop must have folded f64/v128 stores with zero BoundsChecks"
        );
    }

    // 4. `inc_cache` v6 offset-table integrity hardening: crafted malformed offset tables and
    //    trailing bytes inside an entry slice must all be rejected cleanly with `None`.
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-inc-v6-hardening");
        let w = wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0]),
            code_sec(&[
                enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]),
                enc_body(&[], &[0x20, 0, 0x41, 2, 0x6a]),
            ]),
        ]);
        let opts = X64CompileOptions {
            opt: true,
            inc_cache_dir: Some(root.0.clone()),
            cache_key_salt: Some([0x77u8; 32]),
            ..Default::default()
        };
        let expected_so = compile_wasm_to_x64_so(&w, &opts).unwrap();
        let inc_dir = root.0.join("x64-inc");
        let bin_path = std::fs::read_dir(&inc_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "bin"))
            .expect("v6 cache file");
        let orig = std::fs::read(&bin_path).unwrap();
        let orig_payload = &orig[..orig.len() - 32];
        let abi: [u8; 32] = orig_payload[12..44].try_into().unwrap();
        let entries_base = 53 + 3 * 4;
        let off1 = u32::from_le_bytes(orig_payload[53 + 4..53 + 8].try_into().unwrap());
        let off2 = u32::from_le_bytes(orig_payload[53 + 8..53 + 12].try_into().unwrap());
        let bh0: [u8; 32] = orig_payload[entries_base..entries_base + 32]
            .try_into()
            .unwrap();
        let bh1: [u8; 32] = orig_payload
            [entries_base + off1 as usize..entries_base + off1 as usize + 32]
            .try_into()
            .unwrap();
        let bhs = [bh0, bh1];

        let sign = |p: &[u8]| -> Vec<u8> {
            let mut out = p.to_vec();
            let sum = crate::x64::inc_cache::parallel_payload_digest(p).unwrap();
            out.extend_from_slice(&sum);
            out
        };

        assert!(
            crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_some(),
            "valid v6 cache file must load"
        );

        // Case A: non-zero `offsets[0]`
        {
            let mut p = orig_payload.to_vec();
            p[53..57].copy_from_slice(&4u32.to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "non-zero offsets[0] must be rejected"
            );
        }
        // Case B: non-monotonic offsets (`offsets[1] > offsets[2]`)
        {
            let mut p = orig_payload.to_vec();
            p[57..61].copy_from_slice(&(off2 + 4).to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "non-monotonic offset table must be rejected"
            );
        }
        // Case C: `offsets[n_defs]` != `entries.len()`
        {
            let mut p = orig_payload.to_vec();
            p[61..65].copy_from_slice(&(off2 - 1).to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "mismatched final offset must be rejected"
            );
        }
        // Case D: truncated offset table
        {
            let p = orig_payload[..57].to_vec();
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "truncated offset table must be rejected"
            );
        }
        // Case E: extra trailing byte inside entry 0's slice
        {
            let mut p = orig_payload[..entries_base].to_vec();
            p[57..61].copy_from_slice(&(off1 + 1).to_le_bytes());
            p[61..65].copy_from_slice(&(off2 + 1).to_le_bytes());
            p.extend_from_slice(&orig_payload[entries_base..entries_base + off1 as usize]);
            p.push(0u8);
            p.extend_from_slice(&orig_payload[entries_base + off1 as usize..]);
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                crate::x64::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "trailing byte inside v6 entry slice must be rejected"
            );
        }
        assert_eq!(compile_wasm_to_x64_so(&w, &opts).unwrap(), expected_so);
    }
}

#[test]
fn stage6_graph_bfs_ir_and_narrowing_check() {
    let wasm = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/graph_bfs.wasm"
    ))
    .expect("read graph_bfs.wasm");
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
    crate::x64::opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let effects = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    let mut ir = irs[2].clone();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    crate::x64::verify::verify_ir(&ir, &module).unwrap();
    // Sparse equality-filtered loop narrowing must eliminate the `v == k1 || v == k2` scan loop
    // in `graph_bfs::run` and emit branchless `CmpSelect` min/max preheader ordering!
    let has_cmp_select = ir.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|ins| matches!(ins.op, crate::x64::ir::Op::CmpSelect { .. }))
    });
    assert!(
        has_cmp_select,
        "graph_bfs::run must narrow the equality-filtered inner scan loop"
    );
}

#[test]
fn licm_hoists_provably_readonly_safe_loads_and_preserves_oob_traps() {
    use crate::x64::opt;

    // Pack `(n: u32, addr: u32)` into a single `i64` arg (lo32 = n, hi32 = addr) so the native
    // oracle driver (`wtime_aot_call_export`) can invoke every export directly.
    //   locals: 0=packed(i64), 1=n(i32), 2=addr(i32), 3=i(i32), 4=sum(i32)
    let unpack_n_addr: &[u8] = &[
        0x20, 0, 0xa7, 0x21, 1, // n = i32.wrap_i64(packed)
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2, // addr = i32.wrap_i64(packed >>u 32)
    ];

    // f0(packed): read-only loop loading const addr 0 (within 1-page min_bytes) AND
    //             dyn addr AFTER dominating load(addr) before the loop -> BOTH hoist!
    let mut b0 = unpack_n_addr.to_vec();
    b0.extend_from_slice(&[
        0x20, 2, 0x28, 2, 0, 0x21, 4, // sum = i32.load(addr)  (dominating bounds check!)
        0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 1, 0x4f, 0x0d, 1, // if i >=u n break
        0x20, 4, 0x41, 0, 0x28, 2, 0, 0x6a, // + i32.load(0)
        0x20, 2, 0x28, 2, 0, 0x6a, // + i32.load(addr)
        0x21, 4, 0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // f1(packed): read-only loop loading dyn `addr` with NO dominating check -> MUST NOT hoist
    //             (so `f1(0, 0x20000)` returns 0 without trapping!).
    let mut b1 = unpack_n_addr.to_vec();
    b1.extend_from_slice(&[
        0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 1, 0x4f, 0x0d, 1, // if i >=u n break
        0x20, 4, 0x20, 2, 0x28, 2, 0, 0x6a, 0x21, 4, // sum += i32.load(addr)
        0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // f2(packed): loop that STORES to addr 0 each iteration and loads addr 0 -> MUST NOT hoist!
    let mut b2 = unpack_n_addr.to_vec();
    b2.extend_from_slice(&[
        0x41, 0, 0x41, 1, 0x36, 2, 0, // mem[0] = 1
        0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 1, 0x4f, 0x0d, 1, // if i >=u n break
        0x20, 4, 0x41, 0, 0x28, 2, 0, 0x6a, 0x21, 4, // sum += mem[0]
        0x41, 0, 0x41, 0, 0x28, 2, 0, 0x41, 1, 0x6a, 0x36, 2, 0, // mem[0] += 1
        0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // f3(packed): low-pressure loop with 18 distinct pure loop-invariant ops -> verifies raised cap (>12).
    let mut b3 = unpack_n_addr.to_vec();
    b3.extend_from_slice(&[0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 1, 0x4f, 0x0d, 1]);
    // sum += sum_k=1..18 ((x ^ k) * (k | 1))  (18 pure non-const invariant ops!)
    b3.extend_from_slice(&[0x20, 4]);
    for k in 1u8..=18 {
        b3.extend_from_slice(&[0x20, 2, 0x41, k, 0x73, 0x41, k | 1, 0x6c, 0x6a]);
    }
    b3.extend_from_slice(&[
        0x21, 4, 0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // f4(packed): loop storing to mem 0 while reading from `host_ro` extra mem 1 after a dominating
    //             load from mem 1 -> `LoadMem(1)` MUST hoist out of the loop!
    let mut b4 = unpack_n_addr.to_vec();
    b4.extend_from_slice(&[
        // sum = i32.load mem=1 (addr)  (dominating check on extra mem 1!)
        0x20, 2, 0x28, 0x42, 1, 0, 0x21, 4, 0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 1, 0x4f, 0x0d, 1,
        // mem0[0] = i  (writes mem 0, does NOT alias host_ro mem 1!)
        0x41, 0, 0x20, 3, 0x36, 2, 0, // sum += i32.load mem=1 (addr)
        0x20, 4, 0x20, 2, 0x28, 0x42, 1, 0, 0x6a, 0x21, 4, 0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c,
        0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // Two memories: mem 0 (min=1, max=4), mem 1 (min=0, max=1, exported as "squid:host_ro").
    let mem_sec = &[2, 0x01, 1, 4, 0x01, 0, 1];
    let data_sec = &[1, 0x00, 0x41, 0, 0x0b, 8, 7, 0, 0, 0, 11, 0, 0, 0]; // mem0[0]=7, mem0[4]=11
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0]),
        section(5, mem_sec),
        export_sec(&[
            ("ro_hoist", 0, 0),
            ("zero_trip_oob", 0, 1),
            ("store_alias", 0, 2),
            ("many_hoist", 0, 3),
            ("host_ro_hoist", 0, 4),
            ("squid:host_ro", 2, 1),
        ]),
        code_sec(&[
            enc_body(&[(4, 0x7f)], &b0),
            enc_body(&[(4, 0x7f)], &b1),
            enc_body(&[(4, 0x7f)], &b2),
            enc_body(&[(4, 0x7f)], &b3),
            enc_body(&[(4, 0x7f)], &b4),
        ]),
        section(11, data_sec),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    assert!(module.extra_memories[0].host_ro);
    let mut irs: Vec<IrFunc> = (0..5)
        .map(|bi| lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    let loop_body_blocks = |ir: &IrFunc| -> std::collections::HashSet<u32> {
        let mut preds: Vec<Vec<u32>> = vec![Vec::new(); ir.blocks.len()];
        for (bi, bb) in ir.blocks.iter().enumerate() {
            bb.term.for_each_succ(&ir.br_tables, |s| {
                preds[s.0 as usize].push(bi as u32);
            });
        }
        let mut in_loop = std::collections::HashSet::new();
        for (hi, hb) in ir.blocks.iter().enumerate() {
            if !hb.is_loop_header {
                continue;
            }
            let h = hi as u32;
            // Collect blocks on any cycle through `h`: reachable from `h` AND able to reach `h`.
            let mut fwd = std::collections::HashSet::new();
            let mut stk = vec![h];
            while let Some(u) = stk.pop() {
                if fwd.insert(u) {
                    ir.blocks[u as usize]
                        .term
                        .for_each_succ(&ir.br_tables, |s| stk.push(s.0));
                }
            }
            let mut bwd = std::collections::HashSet::new();
            for &p in &preds[hi] {
                if fwd.contains(&p) {
                    stk.push(p);
                }
            }
            while let Some(u) = stk.pop() {
                if bwd.insert(u) && u != h {
                    for &p in &preds[u as usize] {
                        if fwd.contains(&p) {
                            stk.push(p);
                        }
                    }
                }
            }
            if !bwd.is_empty() {
                in_loop.insert(h);
                in_loop.extend(bwd);
            }
        }
        in_loop
    };

    let count_loads_in_loops = |ir: &IrFunc, extra_mem: Option<u32>| -> usize {
        loop_body_blocks(ir)
            .into_iter()
            .flat_map(|bi| &ir.blocks[bi as usize].insts)
            .filter(|i| match extra_mem {
                None => matches!(i.op, Op::Load { .. }),
                Some(m) => matches!(i.op, Op::LoadMem { mem, .. } if mem == m),
            })
            .count()
    };

    // f0: both Load(0) and Load(addr) hoisted out of the loop body (zero Loads left inside loop blocks!).
    let f0_loop_loads = count_loads_in_loops(&irs[0], None);
    assert_eq!(
        f0_loop_loads, 0,
        "f0 read-only safe loads must hoist out of loop"
    );
    assert!(
        irs[0]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i.op, Op::Load { .. }))
            .count()
            >= 2,
        "f0 preheader/entry should contain both hoisted loads"
    );

    // f1: unchecked dynamic Load(addr) with no dominating check MUST NOT hoist to bb0.
    assert!(
        !irs[1].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { .. })),
        "f1 unguarded dynamic load must NOT hoist into bb0"
    );

    // f2: store-aliased Load(0) MUST remain inside the loop (not hoisted into bb0).
    assert!(
        count_loads_in_loops(&irs[2], None) > 0,
        "f2 store-aliased load must remain inside loop"
    );

    // f3: low-pressure loop hoists > 12 invariant instructions out of loop body into preheader!
    let f3_non_loop_insts: usize = {
        let loop_blocks = loop_body_blocks(&irs[3]);
        irs[3]
            .blocks
            .iter()
            .enumerate()
            .filter(|(bi, _)| !loop_blocks.contains(&(*bi as u32)))
            .map(|(_, b)| b.insts.len())
            .sum()
    };
    assert!(
        f3_non_loop_insts > 14,
        "f3 low-pressure loop should hoist >12 invariant ops (got {f3_non_loop_insts} non-loop insts)"
    );

    // f4: host_ro LoadMem(1) hoists out of loop despite stores to mem 0!
    let f4_loop_loadmems = count_loads_in_loops(&irs[4], Some(1));
    assert_eq!(
        f4_loop_loadmems, 0,
        "f4 host_ro LoadMem(1) must hoist out of loop despite stores to mem 0"
    );

    // Native oracle verification of f0, f1 (0-trip OOB must NOT trap!), and f2 (store aliasing).
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _a64 = crate::aarch64::compile_wasm_to_aarch64(
        &wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let pack = |n: u32, addr: u32| -> u64 { (u64::from(addr) << 32) | u64::from(n) };
        let root = crate::build::create_fresh_test_root("wtime-aot-licm-loads");
        let so_path = root.0.join("licm.so");
        std::fs::write(&so_path, &so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // ro_hoist(5, 4): 11 + 5*(7 + 11) = 101 = 0x65
        // zero_trip_oob(0, 0x20000): 0 trips -> MUST return 0 (no OOB trap!)
        // zero_trip_oob(1, 0x20000): 1 trip -> MUST trap OOB!
        // store_alias(5, 0): 1 + 2 + 3 + 4 + 5 = 15 = 0xf
        let cmds = format!(
            "call ro_hoist {:x}\ncall zero_trip_oob {:x}\ncall zero_trip_oob {:x}\ncall store_alias {:x}\n",
            pack(5, 4),
            pack(0, 0x20000),
            pack(1, 0x20000),
            pack(5, 0),
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(cmds.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "licm oracle failed: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe {oob} 0\nCALL 0 {:016x} 0 0\n",
                101u64,
                0u64,
                15u64,
                oob = crate::x64::TRAP_OOB,
            )
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = so;
}

#[test]
fn static_single_target_call_indirect_devirt_and_trap_parity() {
    use crate::x64::opt;

    // Types:
    //   0: (i32) -> i32
    //   1: (i64) -> i32  (packed lo32=x, hi32=idx; also occupies table slot 1 with mismatched sig!)
    // Tables:
    //   0: private immutable 4-slot funcref table: [null, f1 (type 1), f0 (type 0), null]
    //   1: private mutable 2-slot funcref table (written by table.set in f3): [f0, null]
    //   2: private immutable 2-slot funcref table with TWO type-0 funcs: [f0, f4]
    // Functions:
    //   f0 (type 0): x -> x * 7 + 3  (single matching target in table 0 at slot 2!)
    //   f1 (type 1): packed -> i32.wrap_i64(packed)
    //   f2 (type 1): packed -> call_indirect (table 0, type 0)(x, idx)
    //   f3 (type 1): packed -> table.set 1 (0, null); call_indirect (table 1, type 0)(x, idx)
    //   f4 (type 0): x -> x + 1
    //   f5 (type 1): packed -> call_indirect (table 2, type 0)(x, idx)
    let f0 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a];
    let f1 = vec![0x20, 0, 0xa7];
    let f2 = vec![
        0x20, 0, 0xa7, // x
        0x20, 0, 0x42, 32, 0x88, 0xa7, // idx
        0x11, 0, 0,
    ];
    let f3 = vec![
        0x41, 0, 0xd0, 0x70, 0x26, 1, 0x20, 0, 0xa7, 0x20, 0, 0x42, 32, 0x88, 0xa7, 0x11, 0, 1,
    ];
    let f4 = vec![0x20, 0, 0x41, 1, 0x6a];
    let f5 = vec![0x20, 0, 0xa7, 0x20, 0, 0x42, 32, 0x88, 0xa7, 0x11, 0, 2];

    let tables = &[
        3, // 3 tables
        0x70, 0x01, 4, 4, // table 0: funcref 4..4
        0x70, 0x01, 2, 2, // table 1: funcref 2..2
        0x70, 0x01, 2, 2, // table 2: funcref 2..2
    ];
    let elems = &[
        3, // 3 active elem segments
        // seg 0: table 0, offset 1 -> [f1, f0]  (so slot 0=null, 1=f1(type1), 2=f0(type0), 3=null)
        0x02, 0, 0x41, 1, 0x0b, 0x00, 2, 1, 0, // seg 1: table 1, offset 0 -> [f0]
        0x02, 1, 0x41, 0, 0x0b, 0x00, 1, 0, // seg 2: table 2, offset 0 -> [f0, f4]
        0x02, 2, 0x41, 0, 0x0b, 0x00, 2, 0, 4,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7f])]),
        func_sec(&[0, 1, 1, 1, 0, 1]),
        section(4, tables),
        export_sec(&[
            ("call_single", 0, 2),
            ("call_mut", 0, 3),
            ("call_multi", 0, 5),
        ]),
        section(9, elems),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(&[], &f4),
            enc_body(&[], &f5),
        ]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    for target in [
        crate::x64::module::X64Target::Cdylib,
        crate::x64::module::X64Target::StoreCdylib,
    ] {
        let module =
            crate::x64::module::admit_x64_module_for_target(val.decoded(), target, None).unwrap();
        let ci_t0 = module.ci_sigs[*module.ci_index.get(&(0, 0)).unwrap()].static_single_target;
        let ci_t1 = module.ci_sigs[*module.ci_index.get(&(1, 0)).unwrap()].static_single_target;
        let ci_t2 = module.ci_sigs[*module.ci_index.get(&(2, 0)).unwrap()].static_single_target;
        assert_eq!(
            ci_t0,
            Some((2, 0)),
            "{target:?}: table 0 must detect unique target (slot 2, func 0)"
        );
        assert_eq!(
            ci_t1, None,
            "{target:?}: mutable table 1 (written by table.set) must NOT devirtualize"
        );
        assert_eq!(
            ci_t2, None,
            "{target:?}: multi-target table 2 must NOT devirtualize"
        );

        let mut irs: Vec<IrFunc> = (0..6)
            .map(|bi| lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        let devirted =
            opt::devirtualize_static_single_target_indirect_calls(&mut irs, &module).unwrap();
        assert_eq!(
            devirted, 1,
            "{target:?}: expected exactly 1 static devirt site"
        );
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
        opt::optimize_func_stage2(&mut irs[2], &module, &effects, None).unwrap();
        verify_ir(&irs[2], &module).unwrap();

        // f0 (`x * 7 + 3`) must now be INLINED into f2's fast arm (zero direct `Op::Call` left!),
        // while the guarded slow arm still retains `Op::CallIndirect` for exact trap semantics.
        let has_direct_call = irs[2]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, Op::Call { func: 0, .. }));
        let has_inlined_mul = irs[2].blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i.op,
                Op::I32BinImm(IntBinOp::Mul, _, 7)
                    | Op::AddScaled { .. }
                    | Op::I32BinImm(IntBinOp::Add, _, 3)
            )
        });
        assert!(
            !has_direct_call,
            "{target:?}: devirtualized f0 must be inlined"
        );
        assert!(
            has_inlined_mul,
            "{target:?}: expected inlined f0 body inside f2"
        );
    }

    // Verify 100% cold vs incremental ELF byte parity on both x64-inc and a64-inc!
    let x64_cache = crate::build::create_fresh_test_root("wtime-aot-devirt-x64-inc");
    let x64_cold = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: true,
            verify: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let x64_inc_opts = X64CompileOptions {
        opt: true,
        verify: true,
        jobs: 1,
        inc_cache_dir: Some(x64_cache.0.clone()),
        cache_key_salt: Some([0x77; 32]),
        ..Default::default()
    };
    assert_eq!(
        compile_wasm_to_x64_so(&wasm, &x64_inc_opts).unwrap(),
        x64_cold
    );
    assert_eq!(
        compile_wasm_to_x64_so(&wasm, &x64_inc_opts).unwrap(),
        x64_cold
    );

    let a64_cache = crate::build::create_fresh_test_root("wtime-aot-devirt-a64-inc");
    let a64_cold = crate::aarch64::compile_wasm_to_aarch64_so(
        &wasm,
        &crate::aarch64::A64CompileOptions {
            optimize: true,
            verify: true,
            jobs: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let a64_inc_opts = crate::aarch64::A64CompileOptions {
        optimize: true,
        verify: true,
        jobs: 1,
        inc_cache_dir: Some(a64_cache.0.clone()),
        gen_fingerprint: [0x77; 32],
        ..Default::default()
    };
    assert_eq!(
        crate::aarch64::compile_wasm_to_aarch64_so(&wasm, &a64_inc_opts).unwrap(),
        a64_cold
    );
    assert_eq!(
        crate::aarch64::compile_wasm_to_aarch64_so(&wasm, &a64_inc_opts).unwrap(),
        a64_cold
    );

    // Native x64 oracle verification: valid slot 2 returns exact `x * 7 + 3`, while null slot 0,
    // wrong-signature slot 1, null slot 3, and OOB slot 99 ALL trap `TRAP_INDIRECT_CALL`!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let pack = |x: u32, idx: u32| -> u64 { (u64::from(idx) << 32) | u64::from(x) };
        let root = crate::build::create_fresh_test_root("wtime-aot-devirt-oracle");
        let so_path = root.0.join("devirt.so");
        std::fs::write(&so_path, &x64_cold).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let cmds = format!(
            "call call_single {:x}\ncall call_single {:x}\ncall call_single {:x}\ncall call_single {:x}\ncall call_single {:x}\n",
            pack(10, 2),
            pack(10, 0),
            pack(10, 1),
            pack(10, 3),
            pack(10, 99),
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(cmds.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "devirt oracle failed: {out:?}");
        let trap_ci = crate::x64::TRAP_INDIRECT_CALL;
        let trap_tbl = crate::x64::TRAP_TABLE_OOB;
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe {trap_ci} 0\nCALL 1 deadbeefcafebabe {trap_ci} 0\nCALL 1 deadbeefcafebabe {trap_ci} 0\nCALL 1 deadbeefcafebabe {trap_tbl} 0\n",
                73u64, // 10 * 7 + 3 = 73
            )
        );
    }
}

#[test]
fn host_ro_variable_step_loop_versioning_and_trap_parity() {
    use crate::x64::opt;

    // Function `scan(packed: i64) -> i32`:
    //   lo32 = lim_a, hi32 = lim_b
    //   pa = 0, pb = 0, sum = 0
    //   loop:
    //     if pa >u lim_a { break }
    //     if pb >u lim_b { break }
    //     v = v128.load(mem=1, pa)
    //     step = i32.ctz(i8x16.bitmask(v) | 16) & 15
    //     q = i64.load(mem=1, offset=1, pa + step)
    //     b = i32.load8_u(mem=1, pb)
    //     sum += i32.wrap_i64(q) + b
    //     pa += step + 1
    //     pb += 1
    // locals: 0=packed(i64), 1=lim_a(i32), 2=lim_b(i32), 3=pa(i32), 4=pb(i32), 5=step(i32), 6=sum(i32)
    let body: Vec<u8> = vec![
        0x20, 0, 0xa7, 0x21, 1, // lim_a = lo32
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2, // lim_b = hi32
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 3, 0x20, 1, 0x4b, 0x0d, 1, // if pa >u lim_a break
        0x20, 4, 0x20, 2, 0x4b, 0x0d, 1, // if pb >u lim_b break
        // step = ctz(i8x16.bitmask(v128.load(mem=1, pa)) | 16) & 15
        0x20, 3, 0xfd, 0x00, 0x40, 1, 0, // v128.load align=0 mem=1 offset=0
        0xfd, 0x64, // i8x16.bitmask
        0x41, 16, 0x72, // | 16
        0x68, // i32.ctz
        0x41, 15, 0x71, // & 15
        0x21, 5, // step
        // sum += i32.wrap_i64(i64.load(mem=1, offset=1, pa + step)) + i32.load8_u(mem=1, pb)
        0x20, 6, // sum
        0x20, 3, 0x20, 5, 0x6a, // pa + step
        0x29, 0x40, 1, 1,    // i64.load align=0 mem=1 offset=1
        0xa7, // i32.wrap_i64
        0x6a, // +
        0x20, 4, 0x2d, 0x40, 1, 0,    // i32.load8_u align=0 mem=1 offset=0
        0x6a, // +
        0x21, 6, // sum =
        // pa += step + 1; pb += 1
        0x20, 3, 0x20, 5, 0x6a, 0x41, 1, 0x6a, 0x21, 3, 0x20, 4, 0x41, 1, 0x6a, 0x21, 4, 0x0c,
        0, // br loop
        0x0b, 0x0b, // end loop, end block
        0x20, 6, // return sum
    ];

    // 3 memories: mem 0 (min=1, max=1), mem 1 (host_ro), mem 2 (host_rw for oracle `views` cmd)
    let mem_sec = &[3, 0x01, 1, 1, 0x01, 0, 1, 0x01, 0, 1];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7f])]),
        func_sec(&[0]),
        section(5, mem_sec),
        export_sec(&[
            ("scan", 0, 0),
            ("squid:host_ro", 2, 1),
            ("squid:host_rw", 2, 2),
        ]),
        code_sec(&[enc_body(&[(6, 0x7f)], &body)]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    assert!(module.extra_memories[0].host_ro);
    let mut ir = lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects = opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let checked_loads = ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::LoadMem {
                    mem: 1,
                    checked: true,
                    ..
                }
            )
        })
        .count();
    let mem_byte_lens = ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::MemByteLen(1)))
        .count();
    assert!(
        checked_loads >= 3,
        "expected all 3 host_ro loads in fast loop to become checked: true, got {checked_loads}"
    );
    assert!(
        mem_byte_lens >= 1,
        "expected Op::MemByteLen(1) preheader guard, got {mem_byte_lens}"
    );

    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _a64 = crate::aarch64::compile_wasm_to_aarch64(
        &wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();

    let mut ro = [0u8; 65536];
    for (i, b) in ro.iter_mut().enumerate() {
        *b = (i.wrapping_mul(13).wrapping_add(19)) as u8;
    }
    let ref_scan = |lim_a: u32, lim_b: u32| -> Option<u32> {
        let (mut pa, mut pb, mut sum) = (0u32, 0u32, 0u32);
        while pa <= lim_a && pb <= lim_b {
            let p = pa as usize;
            if p + 16 > ro.len() {
                return None;
            }
            let mut mask = 0u32;
            for k in 0..16 {
                if (ro[p + k] & 0x80) != 0 {
                    mask |= 1 << k;
                }
            }
            let step = (mask | 16).trailing_zeros() & 15;
            let qp = (pa.wrapping_add(step) as usize) + 1;
            if qp + 8 > ro.len() || (pb as usize) >= ro.len() {
                return None;
            }
            let q = u64::from_le_bytes(ro[qp..qp + 8].try_into().unwrap());
            let b = u32::from(ro[pb as usize]);
            sum = sum.wrapping_add(q as u32).wrapping_add(b);
            pa = pa.wrapping_add(step).wrapping_add(1);
            pb = pb.wrapping_add(1);
        }
        Some(sum)
    };

    let fast_expected = ref_scan(1000, 1000).unwrap();
    let slow_valid_expected = ref_scan(65515, 65515).unwrap();
    assert!(ref_scan(65530, 65530).is_none());

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let pack = |a: u32, b: u32| -> u64 { (u64::from(b) << 32) | u64::from(a) };
        let root = crate::build::create_fresh_test_root("wtime-aot-host-ro-ver");
        let so_path = root.0.join("host_ro_ver.so");
        std::fs::write(&so_path, &so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let cmds = format!(
            "views\ncall scan {:x}\ncall scan {:x}\ncall scan {:x}\n",
            pack(1000, 1000),
            pack(65515, 65515),
            pack(65530, 65530),
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(cmds.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "host_ro oracle failed: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe {oob} 0\n",
                u64::from(fast_expected),
                u64::from(slow_valid_expected),
                oob = crate::x64::TRAP_OOB,
            )
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so, fast_expected, slow_valid_expected);
}

#[test]
fn host_ro_multi_exit_join_and_slice_trap_hoisting_parity() {
    use crate::x64::opt;

    // Function `scan_join(packed: i64) -> i32`:
    //   lo32 = lim, hi32 = slice_len
    //   pa = 0, pb = 0, sum = 0
    //   loop:
    //     if pa >u lim { res = 1; break }
    //     if pb >u lim { res = 2; break }
    //     if (slice_len <u 16) | (pa >u slice_len - 16) { unreachable }
    //     v = v128.load(mem=1, pa)
    //     step = (i32.ctz(i8x16.bitmask(v) | 16) & 15) + 1
    //     sum += step
    //     pa += step; pb += 1
    //   return sum + pa + res  // uses loop-header `pa` in the multi-exit join block!
    // locals: 0=packed(i64), 1=lim(i32), 2=slice_len(i32), 3=pa(i32), 4=pb(i32), 5=sum(i32), 6=res(i32), 7=step(i32)
    let body: Vec<u8> = vec![
        0x20, 0, 0xa7, 0x21, 1, // lim = lo32
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2, // slice_len = hi32
        0x02, 0x40, // block $out
        0x03, 0x40, // loop $lp
        // if pa >u lim { res = 1; br $out }
        0x20, 3, 0x20, 1, 0x4b, 0x04, 0x40, 0x41, 1, 0x21, 6, 0x0c, 2, 0x0b,
        // if pb >u lim { res = 2; br $out }
        0x20, 4, 0x20, 1, 0x4b, 0x04, 0x40, 0x41, 2, 0x21, 6, 0x0c, 2, 0x0b,
        // if (slice_len <u 16) | (pa >u slice_len - 16) { unreachable }
        0x20, 2, 0x41, 16, 0x49, 0x20, 3, 0x20, 2, 0x41, 16, 0x6b, 0x4b, 0x72, 0x04, 0x40, 0x00,
        0x0b, // step = (ctz(bitmask(v128.load(mem=1, pa)) | 16) & 15) + 1
        0x20, 3, 0xfd, 0x00, 0x40, 1, 0, 0xfd, 0x64, 0x41, 16, 0x72, 0x68, 0x41, 15, 0x71, 0x41, 1,
        0x6a, 0x21, 7, // sum += step; pa += step; pb += 1
        0x20, 5, 0x20, 7, 0x6a, 0x21, 5, 0x20, 3, 0x20, 7, 0x6a, 0x21, 3, 0x20, 4, 0x41, 1, 0x6a,
        0x21, 4, 0x0c, 0, // br $lp
        0x0b, 0x0b, // end loop, end block
        // return sum + pa + res
        0x20, 5, 0x20, 3, 0x6a, 0x20, 6, 0x6a,
    ];

    let mem_sec = &[3, 0x01, 1, 1, 0x01, 0, 1, 0x01, 0, 1];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7f])]),
        func_sec(&[0]),
        section(5, mem_sec),
        export_sec(&[
            ("scan_join", 0, 0),
            ("squid:host_ro", 2, 1),
            ("squid:host_rw", 2, 2),
        ]),
        code_sec(&[enc_body(&[(7, 0x7f)], &body)]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects = opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let checked_loads = ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::LoadMem {
                    mem: 1,
                    checked: true,
                    ..
                }
            )
        })
        .count();
    assert!(
        checked_loads >= 1,
        "expected multi-exit join loop to version with checked: true LoadMem, got {checked_loads}"
    );
    // Verify fast loop contains a checked LoadMem block that does not branch to Unreachable.
    let fast_block_has_no_trap = ir.blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i.op,
                Op::LoadMem {
                    mem: 1,
                    checked: true,
                    ..
                }
            )
        }) && !matches!(b.term, Term::Unreachable)
    });
    assert!(fast_block_has_no_trap);

    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();

    let mut ro = [0u8; 65536];
    for (i, b) in ro.iter_mut().enumerate() {
        *b = (i.wrapping_mul(13).wrapping_add(19)) as u8;
    }
    let ref_scan = |lim: u32, slice_len: u32| -> Result<u32, u8> {
        let (mut pa, mut pb, mut sum) = (0u32, 0u32, 0u32);
        let res = loop {
            if pa > lim {
                break 1u32;
            }
            if pb > lim {
                break 2u32;
            }
            if slice_len < 16 || pa > slice_len - 16 {
                return Err(crate::x64::TRAP_UNREACHABLE);
            }
            let p = pa as usize;
            if p + 16 > ro.len() {
                return Err(crate::x64::TRAP_OOB);
            }
            let mut mask = 0u32;
            for k in 0..16 {
                if (ro[p + k] & 0x80) != 0 {
                    mask |= 1 << k;
                }
            }
            let step = ((mask | 16).trailing_zeros() & 15) + 1;
            sum = sum.wrapping_add(step);
            pa = pa.wrapping_add(step);
            pb = pb.wrapping_add(1);
        };
        Ok(sum.wrapping_add(pa).wrapping_add(res))
    };

    let fast_ok = ref_scan(500, 1024).unwrap();
    let slow_unreach = ref_scan(500, 10).unwrap_err();
    let slow_slice_oob = ref_scan(500, 505).unwrap_err();
    let slow_mem_oob = ref_scan(65530, 70000).unwrap_err();
    assert_eq!(slow_unreach, crate::x64::TRAP_UNREACHABLE);
    assert_eq!(slow_slice_oob, crate::x64::TRAP_UNREACHABLE);
    assert_eq!(slow_mem_oob, crate::x64::TRAP_OOB);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let pack = |lim: u32, slen: u32| -> u64 { (u64::from(slen) << 32) | u64::from(lim) };
        let root = crate::build::create_fresh_test_root("wtime-aot-host-ro-join");
        let so_path = root.0.join("host_ro_join.so");
        std::fs::write(&so_path, &so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let cmds = format!(
            "views\ncall scan_join {:x}\ncall scan_join {:x}\ncall scan_join {:x}\ncall scan_join {:x}\n",
            pack(500, 1024),
            pack(500, 10),
            pack(500, 505),
            pack(65530, 70000),
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(cmds.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "host_ro join oracle failed: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe {unr} 0\nCALL 1 deadbeefcafebabe {unr} 0\nCALL 1 deadbeefcafebabe {oob} 0\n",
                u64::from(fast_ok),
                unr = crate::x64::TRAP_UNREACHABLE,
                oob = crate::x64::TRAP_OOB,
            )
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so, fast_ok);
}

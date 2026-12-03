use super::*;

#[test]
fn x64_gc_finish_labels_safepoint_alignment_boundary() {
    use crate::x64::asm::{Asm, RelocTarget};

    let mut a = Asm::new();
    let lbl_after = a.new_label();
    let lbl_loop = a.new_label();

    // Short forward jump: relaxes from rel32 (5B) to rel8 (2B) -> shifts everything after by -3.
    a.jmp(lbl_after);
    a.nop();
    a.bind(lbl_after);

    // Call 0 followed immediately by an aligned loop header at the exact return address.
    // `finish_labels` inserts alignment NOPs right before `lbl_loop`; the return address of
    // Call 0 MUST stay before those NOPs (`sp0.code_off == rel0.next_ip_off`).
    a.call_reloc(RelocTarget::Helper(0));
    a.record_safepoint(40, vec![0, 8], vec![16]);
    a.mark_align16(lbl_loop);
    a.bind(lbl_loop);

    // Call 1 inside the aligned loop MUST be shifted by both relaxation AND alignment NOPs.
    a.call_reloc(RelocTarget::Helper(1));
    a.record_safepoint(40, vec![0], vec![]);
    a.ret();

    a.finish_labels().expect("finish_labels must succeed");

    assert_eq!(a.relocs.len(), 2);
    assert_eq!(a.safepoints.len(), 2);
    assert_eq!(
        a.safepoints[0].code_off, a.relocs[0].next_ip_off,
        "safepoint immediately before an aligned label must stay at the call return address"
    );
    assert_eq!(
        a.safepoints[1].code_off, a.relocs[1].next_ip_off,
        "safepoint after an aligned label must include alignment padding shift"
    );
    // Call 0 ends at offset 2 (jmp rel8) + 1 (nop) + 5 (call rel32) = 8, so lbl_loop must be
    // padded by 8 bytes to offset 16, strictly after safepoint 0.
    assert_eq!(a.safepoints[0].code_off, 8);
    assert_eq!(a.safepoints[1].code_off, 21);
}

#[test]
fn x64_gc_canonical_rec_groups_and_deep_subtyping() {
    // Construct a module with:
    // - Type 0: singleton `(struct (field i32))`
    // - Type 1: singleton `(struct (field i32))` (must canonicalize equal to Type 0)
    // - Rec group A: Type 2 = `(struct (field (ref null 3)))`, Type 3 = `(array i16)`
    // - Rec group B: Type 4 = `(struct (field (ref null 5)))`, Type 5 = `(array i16)`
    //   (must canonicalize equal to Rec group A, and Type 2 != Type 0)
    // - Deep open subtype chain Types 6..=18 (depths 0..=12, crossing GC_DISPLAY_LEN = 10)
    //   where Type 18 is final.
    let mut tsec = Vec::new();
    // 4 rec-group/singleton entries + 13 chain entries = 17 type entries in Type section.
    leb_u32(&mut tsec, 17);
    // Type 0: (struct (field i32))
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    // Type 1: (struct (field i32))
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    // Rec group A: Types 2, 3
    tsec.extend_from_slice(&[0x4e, 2, 0x5f, 1, 0x63, 3, 0, 0x5e, 0x77, 0]);
    // Rec group B: Types 4, 5
    tsec.extend_from_slice(&[0x4e, 2, 0x5f, 1, 0x63, 5, 0, 0x5e, 0x77, 0]);
    // Type 6 (depth 0): (sub (struct (field i32)))
    tsec.extend_from_slice(&[0x50, 0, 0x5f, 1, 0x7f, 0]);
    // Types 7..=17 (depths 1..=11): open subtypes of previous type
    for super_idx in 6u32..=16 {
        tsec.push(0x50);
        tsec.push(1);
        leb_u32(&mut tsec, super_idx);
        tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    }
    // Type 18 (depth 12): final subtype of Type 17
    tsec.push(0x4f);
    tsec.push(1);
    leb_u32(&mut tsec, 17);
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);

    let wasm = wasm_module(&[section(1, &tsec)]);
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .expect("valid GC rec-group module");
    let m = crate::x64::module::admit_x64_module(val.decoded()).expect("admit GC module");
    assert!(m.uses_gc);
    assert_eq!(m.type_canon[0], m.type_canon[1]);
    assert_eq!(m.type_canon[2], m.type_canon[4]);
    assert_eq!(m.type_canon[3], m.type_canon[5]);
    assert_ne!(m.type_canon[0], m.type_canon[2]);

    let c6 = m.type_canon[6];
    let c16 = m.type_canon[16];
    let c17 = m.type_canon[17];
    let c18 = m.type_canon[18];
    assert_eq!(m.gc_canon_types[c18 as usize].depth, 12);
    assert!(m.is_canon_subtype(c18, c6));
    assert!(m.is_canon_subtype(c18, c16));
    assert!(m.is_canon_subtype(c18, c17));
    assert!(m.is_canon_subtype(c18, c18));
    assert!(!m.is_canon_subtype(c16, c17));
    assert!(!m.is_canon_subtype(c6, c18));
    assert!(!m.is_canon_subtype(m.type_canon[0], c6));
}

#[test]
#[ignore = "requires dumped Scriptw smoke.wasm + smoke.wasm.runtime.wasm"]
fn x64_store_probe_scriptw_real_r_and_p() {
    let dir = std::path::Path::new(
        "/home/mewhhaha/.gemini/antigravity-cli/brain/9263a17a-e037-4d2f-8e79-4415cd4c465c/scratch/scriptw_smoke",
    );
    let (_, isa) = crate::x64::resolve_x64_isa("native").expect("native isa");
    for fname in ["tiny.wasm", "smoke.wasm", "smoke.wasm.runtime.wasm"] {
        let path = dir.join(fname);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {fname}: {e}"));
        let t0 = std::time::Instant::now();
        let opts = crate::x64::X64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            isa,
            opt: true,
            verify: true,
            ..Default::default()
        };
        let so = crate::x64::compile_wasm_to_x64_so(&bytes, &opts)
            .unwrap_or_else(|e| panic!("{fname} StoreCdylib compile failed: {e}"));
        assert!(so.starts_with(b"\x7fELF"), "{fname}: expected ELF magic");
        let meta_magic = &crate::x64::store_rt::STORE_META_MAGIC;
        let meta_pos = so
            .windows(meta_magic.len())
            .position(|w| w == meta_magic)
            .unwrap_or_else(|| panic!("{fname}: missing WTST0001 metadata magic"));
        let meta = crate::x64::store_rt::decode_store_metadata(&so[meta_pos..])
            .unwrap_or_else(|e| panic!("{fname}: decode_store_metadata failed: {e}"));
        eprintln!(
            "[{fname}] StoreCdylib ELF64 .so compiled + verified in {:?}: wasm={}B -> so={}B | defs={} imp_fn={} imp_g={} imp_m={} exp_fn={} exp_g={} host_tramps={} exp_tramps={} canon={} gc={} threads={} exn={}",
            t0.elapsed(),
            bytes.len(),
            so.len(),
            meta.n_defs,
            meta.imported_funcs.len(),
            meta.imported_globals.len(),
            meta.imported_mems.len(),
            meta.exported_funcs.len(),
            meta.exported_globals.len(),
            meta.host_tramp_sigs.len(),
            meta.export_tramp_sigs.len(),
            meta.n_local_canon,
            meta.uses_gc,
            meta.uses_threads,
            meta.uses_exceptions,
        );
    }
}

#[test]
fn x64_store_callee_saved_gc_regs_avoid_spills_and_verify() {
    use crate::x64::ir::lower_wasm_to_ir;
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    use crate::x64::regalloc::{AllocConfig, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // Memoryless GC Store module with an imported `gc_hook` so `caller` cannot inline it:
    //   type 0: (struct (field i32))
    //   type 1: (func (param i32) (result i32))
    //   type 2: (func (param i32) (result i32))
    // `caller(x)` allocates 3 distinct structs, calls imported `gc_hook(x)` (call safepoint!),
    // then reads fields from all 3 structs and sums them.
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 2);
    // type 0: (struct (field i32))
    ty_body.extend_from_slice(&[0x5f, 0x01, 0x7f, 0x00]);
    // type 1: (func (param i32) (result i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);

    // Import 0: env.gc_hook : type 1
    let mut imp_body = Vec::new();
    leb_u32(&mut imp_body, 1);
    imp_body.push(3);
    imp_body.extend_from_slice(b"env");
    imp_body.push(7);
    imp_body.extend_from_slice(b"gc_hook");
    imp_body.push(0x00); // func
    leb_u32(&mut imp_body, 1);

    // Function 1 (defined 0): caller(x: i32) -> i32
    // Locals: 1, 2, 3 : (ref null 0)
    let mut body = Vec::new();
    leb_u32(&mut body, 1); // 1 local decl group
    body.extend_from_slice(&[3, 0x63, 0x00]); // 3 x (ref null 0)
    // s1 = struct.new 0 (x + 1)
    body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0x00, 0x21, 1]);
    // s2 = struct.new 0 (x + 2)
    body.extend_from_slice(&[0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0x00, 0x21, 2]);
    // s3 = struct.new 0 (x + 3)
    body.extend_from_slice(&[0x20, 0, 0x41, 3, 0x6a, 0xfb, 0x00, 0x00, 0x21, 3]);
    // r = call 0 (x)
    body.extend_from_slice(&[0x20, 0, 0x10, 0]);
    // return r + s1.0 + s2.0 + s3.0
    body.extend_from_slice(&[
        0x20, 1, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s1.0
        0x20, 2, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s2.0
        0x20, 3, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s3.0
        0x0b,
    ]);
    let mut code_body = Vec::new();
    leb_u32(&mut code_body, 1);
    leb_u32(&mut code_body, body.len() as u32);
    code_body.extend_from_slice(&body);

    let wasm = wasm_module(&[
        section(1, &ty_body),
        section(2, &imp_body),
        func_sec(&[1]),
        export_sec(&[("caller", 0, 1)]),
        section(10, &code_body),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let ir = lower_wasm_to_ir(dec, &module, 1).unwrap();
    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: false,
        allow_r14: false,
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: 1,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    }
    .for_function(&ir);
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    verify_alloc_with_config(&ir, &alloc, cfg)
        .expect("verify_alloc must accept callee-saved GC regs");

    // All 3 live structs across `call 0` must stay in Rbx, Rbp, R12 with ZERO stack root spills!
    let call_sp = alloc
        .safepoints
        .iter()
        .find(|sp| {
            let bb = &ir.blocks[sp.block_id as usize];
            matches!(
                bb.insts.get(sp.inst_idx as usize).map(|i| i.op),
                Some(Op::Call { func: 0, .. })
            )
        })
        .expect("call safepoint missing");
    assert_eq!(
        call_sp.gc_regs.len(),
        3,
        "expected all 3 live structs in callee-saved regs across call, got regs={:?} slots={:?}",
        call_sp.gc_regs,
        call_sp.gc_slots
    );
    assert!(
        call_sp.gc_slots.is_empty(),
        "expected zero spilled GC slots when 3 callee-saved regs are free, got {:?}",
        call_sp.gc_slots
    );

    // Full StoreCdylib compilation with verify=true must also succeed.
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with callee-saved GC regs must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_wasm_gc_opt_bce_licm_subtype_sra_and_inlining() {
    use crate::x64::ir::lower_wasm_to_ir;
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    use crate::x64::opt;
    use crate::x64::verify::verify_ir;

    // Types:
    //   0: (array (mut i32))
    //   1: (sub (struct (field (mut i32)) (field (mut i32))))
    //   2: (sub final 1 (struct (field (mut i32)) (field (mut i32)) (field i8)))
    //   3: (sub final 1 (struct (field (mut i32)) (field (mut i32))))
    //   4: (func (param (ref null 0)) (result i32))           -- array sum loop (LICM + BCE)
    //   5: (func (param anyref) (result i32))                 -- subtype branch narrowing
    //   6: (func (param (ref null 1) i32 i32) (result i32))   -- per-field StructSet forwarding
    //   7: (func (param i32) (result i32))                    -- SRA on StructNewDefault + i8 pack
    //   8: (func (param i32) (result i32))                    -- return_call wrapper + caller
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 9);
    // 0: (array (mut i32))
    ty_body.extend_from_slice(&[0x5e, 0x7f, 0x01]);
    // 1: (sub (struct (mut i32) (mut i32)))
    ty_body.extend_from_slice(&[0x50, 0x00, 0x5f, 0x02, 0x7f, 0x01, 0x7f, 0x01]);
    // 2: (sub final 1 (struct (mut i32) (mut i32) (i8)))
    ty_body.extend_from_slice(&[
        0x4f, 0x01, 0x01, 0x5f, 0x03, 0x7f, 0x01, 0x7f, 0x01, 0x78, 0x00,
    ]);
    // 3: (sub final 1 (struct (mut i32) (mut i32)))
    ty_body.extend_from_slice(&[0x4f, 0x01, 0x01, 0x5f, 0x02, 0x7f, 0x01, 0x7f, 0x01]);
    // 4: (func ((ref null 0)) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x63, 0x00, 0x01, 0x7f]);
    // 5: (func (anyref) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x6e, 0x01, 0x7f]);
    // 6: (func ((ref null 1), i32, i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x03, 0x63, 0x01, 0x7f, 0x7f, 0x01, 0x7f]);
    // 7: (func (i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);
    // 8: (func (i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);

    // f0: sum_arr(a: (ref null 0)) -> i32
    // Pre-check `array.len(a)` (proves non-null before loop), then `for i = 0; i <s array.len(a); i++`
    // sums `array.get 0 (a, i)`.
    // Locals: 1=i(i32), 2=sum(i32)
    let mut b0 = Vec::new();
    // drop(array.len(a)) to establish non-null before loop, then loop calls array.len(a) inside!
    b0.extend_from_slice(&[
        0x20, 0, 0xfb, 0x0f, 0x1a, // drop(array.len(a))
        0x02, 0x40, // block $exit
        0x03, 0x40, // loop $lp
        0x20, 1, 0x20, 0, 0xfb, 0x0f, 0x4e, // i >=s array.len(a)
        0x0d, 1, // br_if $exit
        0x20, 2, 0x20, 0, 0x20, 1, 0xfb, 0x0b, 0x00, // array.get 0 (a, i)
        0x6a, 0x21, 2, // sum += elem
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0, // br $lp
        0x0b, 0x0b, // end loop, end block
        0x20, 2, // return sum
    ]);

    // f1: subtype_narrow(x: anyref) -> i32
    // if ref.test (ref 2) x {
    //   let b = ref.cast (ref 1) x;      // MUST fold away (2 <: 1)!
    //   let bad = ref.test (ref 3) x;    // MUST fold to 0 (2 disjoint from 3)!
    //   return struct.get 1 0 b + bad;
    // } else {
    //   return ref.test (ref 2) x;       // MUST fold to 0!
    // }
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[
        0x20, 0, 0xfb, 0x14, 0x02, // ref.test (ref 2) x
        0x04, 0x7f, // if (result i32)
        0x20, 0, 0xfb, 0x16, 0x01, // ref.cast (ref 1) x
        0xfb, 0x02, 0x01, 0x00, // struct.get 1 0
        0x20, 0, 0xfb, 0x14, 0x03, // ref.test (ref 3) x
        0x6a, // add
        0x05, // else
        0x20, 0, 0xfb, 0x14, 0x02, // ref.test (ref 2) x
        0x0b, // end if
    ]);

    // f2: per_field_fwd(s: (ref null 1), a: i32, b: i32) -> i32
    // s.f0 = a; s.f1 = b; return s.f0 + s.f1;  (both StructGets must forward!)
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x20, 0, 0x20, 1, 0xfb, 0x05, 0x01, 0x00, // struct.set 1 0 (s, a)
        0x20, 0, 0x20, 2, 0xfb, 0x05, 0x01, 0x01, // struct.set 1 1 (s, b)
        0x20, 0, 0xfb, 0x02, 0x01, 0x00, // struct.get 1 0 s
        0x20, 0, 0xfb, 0x02, 0x01, 0x01, // struct.get 1 1 s
        0x6a,
    ]);

    // f3: sra_struct(x: i32) -> i32
    // let s = struct.new_default 2; s.f0 = x; return s.f0 + struct.get_s 2 2 s;
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[
        0xfb, 0x01, 0x02, 0x21, 1, // s = struct.new_default 2
        0x20, 1, 0x20, 0, 0xfb, 0x05, 0x02, 0x00, // s.f0 = x
        0x20, 1, 0xfb, 0x02, 0x02, 0x00, // s.f0
        0x20, 1, 0xfb, 0x03, 0x02, 0x02, // struct.get_s 2 2 s
        0x6a,
    ]);

    // f4: leaf_impl(x: i32) -> i32 = x + 7
    let b4 = vec![0x20, 0, 0x41, 7, 0x6a];
    // f5: tail_wrap(x: i32) -> i32 = return_call f4 (x + 1)
    let b5 = vec![0x20, 0, 0x41, 1, 0x6a, 0x12, 4];
    // f6: tail_caller(x: i32) -> i32 = call f5 (x)
    let b6 = vec![0x20, 0, 0x10, 5];

    let enc = |locals: &[(u32, &[u8])], body: &[u8]| -> Vec<u8> {
        let mut out = Vec::new();
        leb_u32(&mut out, locals.len() as u32);
        for &(cnt, ty) in locals {
            leb_u32(&mut out, cnt);
            out.extend_from_slice(ty);
        }
        out.extend_from_slice(body);
        out.push(0x0b);
        out
    };
    let bodies = [
        enc(&[(2, &[0x7f])], &b0),
        enc(&[], &b1),
        enc(&[], &b2),
        enc(&[(1, &[0x63, 0x02])], &b3),
        enc(&[], &b4),
        enc(&[], &b5),
        enc(&[], &b6),
    ];
    let mut code_body = Vec::new();
    leb_u32(&mut code_body, bodies.len() as u32);
    for b in &bodies {
        leb_u32(&mut code_body, b.len() as u32);
        code_body.extend_from_slice(b);
    }

    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[4, 5, 6, 7, 8, 8, 8]),
        export_sec(&[
            ("sum_arr", 0, 0),
            ("subtype_narrow", 0, 1),
            ("per_field_fwd", 0, 2),
            ("sra_struct", 0, 3),
            ("tail_caller", 0, 6),
        ]),
        section(10, &code_body),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| {
            let mut ir = lower_wasm_to_ir(dec, &module, bi).unwrap();
            opt::prune_early_block_params(&mut ir, None).unwrap();
            ir
        })
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // 1. f0: ArrayGet inside the counted loop must be marked `checked: true`!
    let has_checked_array_get = irs[0].blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::ArrayGet { checked: true, .. }))
    });
    assert!(
        has_checked_array_get,
        "expected GC ArrayGet inside counted loop to be BCE-checked"
    );

    // 2. f1: inner RefCast (2 <: 1) and disjoint/negated RefTests must all fold away!
    let f1_ref_casts = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::RefCast { .. }))
        .count();
    let f1_ref_tests = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::RefTest { .. }))
        .count();
    assert_eq!(f1_ref_casts, 0, "redundant subtype RefCast must fold away");
    assert_eq!(
        f1_ref_tests, 1,
        "only the outer RefTest should remain; inner disjoint and else RefTests must fold"
    );

    // 3. f2: per-field StructSet epochs must forward BOTH s.f0 and s.f1 (0 StructGets left)!
    let f2_gets = irs[2]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::StructGet { .. }))
        .count();
    assert_eq!(
        f2_gets, 0,
        "writing s.f1 must not invalidate forwarded s.f0"
    );

    // 4. f3: non-escaping StructNewDefault + StructSet + StructGet must be scalar-replaced!
    let f3_allocs = irs[3]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::StructNew { .. } | Op::StructNewDefault(_)))
        .count();
    assert_eq!(
        f3_allocs, 0,
        "non-escaping StructNewDefault must be SRA-eliminated"
    );

    // 5. f6: calling tail_wrap (which uses return_call f4) must inline cleanly (0 Op::Call left)!
    let f6_calls = irs[6]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::Call { .. }))
        .count();
    assert_eq!(
        f6_calls, 0,
        "inlining return_call wrapper + leaf must leave zero Call instructions"
    );

    // Full StoreCdylib compilation with verify=true must pass!
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with all Step 7a GC optimizations must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_edge_opt_br_table_inline_array_sra_alloc_fold_and_stub_dedup() {
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    use crate::x64::opt;
    use crate::x64::regalloc::{AllocConfig, allocate_with_config};
    use crate::x64::{CompileBudget, TargetIsa, build_shared_rodata};

    // Types:
    //  0: (struct (field (mut i32)))
    //  1: (struct (field (ref 0)) (field (ref 0)))
    //  2: (array (mut (ref 0)))
    //  3: (func (param i32) (result i32))
    //  4: (func (param i32) (result (ref 1)))
    //  5: (func (param i32) (result (ref 0)))
    let mut ty_body = vec![6u8];
    // type 0: struct (mut i32)
    ty_body.extend_from_slice(&[0x5f, 1, 0x7f, 1]);
    // type 1: struct ((ref 0), (ref 0))
    ty_body.extend_from_slice(&[0x5f, 2, 0x64, 0, 0, 0x64, 0, 0]);
    // type 2: array (mut (ref 0))
    ty_body.extend_from_slice(&[0x5e, 0x64, 0, 1]);
    // type 3: (i32) -> i32
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    // type 4: (i32) -> (ref 1)
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 1]);
    // type 5: (i32) -> (ref 0)
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 0]);

    // f0: small 3-target br_table switch(x): 0 -> 10, 1 -> 20, 2 -> 30, default -> 40
    let f0 = vec![
        0x02, 0x7f, // block (result i32)
        0x02, 0x40, // block $d
        0x02, 0x40, // block $c
        0x02, 0x40, // block $b
        0x02, 0x40, // block $a
        0x20, 0, // local.get 0
        0x0e, 3, 0, 1, 2, 3,    // br_table 0 1 2 3
        0x0b, // end $a
        0x41, 10, 0x0c, 3,    // i32.const 10; br 3
        0x0b, // end $b
        0x41, 20, 0x0c, 2,    // i32.const 20; br 2
        0x0b, // end $c
        0x41, 30, 0x0c, 1,    // i32.const 30; br 1
        0x0b, // end $d
        0x41, 40,   // i32.const 40
        0x0b, // end block
    ];
    // f1: calls f0(x) + f0(x + 1)
    let f1 = vec![
        0x20, 0, 0x10, 0, // call f0
        0x20, 0, 0x41, 1, 0x6a, 0x10, 0,    // call f0(x + 1)
        0x6a, // i32.add
    ];
    // f2: non-escaping nested ArrayNewFixed([StructNew(x), StructNew(x + 5)]) -> get[0].0 + get[1].0 + array.len
    let f2 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x20, 0, 0x41, 5, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 5)
        0xfb, 0x08, 2, 2, // array.new_fixed 2 2
        0x22, 1, // local.tee $arr
        0x41, 0, 0xfb, 0x0b, 2, // array.get 2 (0)
        0xfb, 0x02, 0, 0, // struct.get 0 0
        0x20, 1, 0x41, 1, 0xfb, 0x0b, 2, // array.get 2 (1)
        0xfb, 0x02, 0, 0,    // struct.get 0 0
        0x6a, // add
        0x20, 1, 0xfb, 0x0f, // array.len
        0x6a, // add
    ];
    // f3: 3 back-to-back escaping fixed allocations -> folded into 1 bump check & 1 safepoint!
    let f3 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 1)
        0xfb, 0x00, 1, // struct.new 1 (a, b)
    ];
    // f4: 2 escaping allocations separated by a global.set (barrier!) sharing identical empty root set -> deduped to 1 safepoint!
    let f4 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x24,
        0, // global.set 0 (barrier, so not folded; root set at 2nd alloc is still empty!)
        0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 2)
    ];
    // f5: bounded 16-iteration counted loop -> cancel poll elided!
    let f5 = vec![
        0x41, 0, 0x21, 1, // i = 0
        0x41, 0, 0x21, 2, // acc = 0
        0x03, 0x40, // loop
        0x20, 2, 0x20, 0, 0x6a, 0x20, 1, 0x6a, 0x21, 2, // acc += x + i
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, // i = i + 1
        0x41, 16, 0x48, 0x0d, 0,    // br_if 0 (i <s 16)
        0x0b, // end loop
        0x20, 2,
    ];

    // Global 0: (mut (ref null 0)) = ref.null 0
    let glob_body = vec![1u8, 0x63, 0, 1, 0xd0, 0, 0x0b];
    let enc_f2 = {
        let mut b = vec![1u8, 1, 0x63, 2]; // 1 local of (ref null 2)
        b.extend_from_slice(&f2);
        b.push(0x0b);
        let mut out = vec![b.len() as u8];
        out.extend_from_slice(&b);
        out
    };
    let mut code = vec![6u8];
    code.extend_from_slice(&enc_body(&[], &f0));
    code.extend_from_slice(&enc_body(&[], &f1));
    code.extend_from_slice(&enc_f2);
    code.extend_from_slice(&enc_body(&[], &f3));
    code.extend_from_slice(&enc_body(&[], &f4));
    code.extend_from_slice(&enc_body(&[(2, 0x7f)], &f5));

    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[3, 3, 3, 4, 5, 3]),
        section(6, &glob_body),
        export_sec(&[
            ("sw", 0, 1),
            ("sra", 0, 2),
            ("fold", 0, 3),
            ("dedup", 0, 4),
            ("bounded", 0, 5),
        ]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // 1. Small br_table helper f0 was inlined into f1 (zero Op::Call left).
    let f1_calls = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::Call { .. }))
        .count();
    assert_eq!(f1_calls, 0, "small br_table helper must be inlined into f1");

    // 2. Nested non-escaping ArrayNewFixed + StructNew in f2 both eliminated by SRA!
    let f2_allocs = irs[2]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::ArrayNewFixed { .. } | Op::StructNew { .. }))
        .count();
    assert_eq!(
        f2_allocs,
        0,
        "nested non-escaping ArrayNewFixed + StructNew must both be SRA-eliminated; insts={:?}",
        irs[2].blocks[0]
            .insts
            .iter()
            .map(|i| (i.res, i.op))
            .collect::<Vec<_>>()
    );

    // 3. Lower f3 (3 folded allocs) and f4 (2 deduped stubs) in StoreCdylib mode!
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let shared =
        build_shared_rodata(dec, &module, &layout, None, &CompileBudget::new(None)).unwrap();
    let base_cfg = AllocConfig {
        allow_r12: layout.pinned_global.is_none(),
        allow_r13: false,
        allow_r14: module.memory.is_none(),
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: 0,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    };
    let cfg3 = base_cfg.for_function(&irs[3]);
    let alloc3 = allocate_with_config(&irs[3], cfg3, None).unwrap();
    let asm3 = crate::x64::lower::lower_ir_to_x64(
        &irs[3],
        &alloc3,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    assert_eq!(
        asm3.safepoints.len(),
        1,
        "3 back-to-back fixed GC allocations must fold into 1 safepoint, got {}",
        asm3.safepoints.len()
    );
    // Single-store batch commit: `mov [r11], r10` (`4d 89 13`) must appear only once for all 3 allocs.
    let alloc_ptr_stores = asm3
        .code
        .windows(3)
        .filter(|w| *w == [0x4d, 0x89, 0x13])
        .count();
    assert_eq!(
        alloc_ptr_stores, 1,
        "3 folded fixed GC allocations must commit gc_alloc_ptr once, got {alloc_ptr_stores}"
    );

    let cfg4 = base_cfg.for_function(&irs[4]);
    let alloc4 = allocate_with_config(&irs[4], cfg4, None).unwrap();
    let asm4 = crate::x64::lower::lower_ir_to_x64(
        &irs[4],
        &alloc4,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    assert_eq!(
        asm4.safepoints.len(),
        1,
        "2 cold GC stubs with identical root set must deduplicate into 1 shared safepoint, got {}",
        asm4.safepoints.len()
    );

    // 4. Bounded 64-iteration leaf loop `f5` (even after 4x unrolling) elides the cancellation poll.
    let cfg5 = base_cfg.for_function(&irs[5]);
    let alloc5 = allocate_with_config(&irs[5], cfg5, None).unwrap();
    let asm5 = crate::x64::lower::lower_ir_to_x64(
        &irs[5],
        &alloc5,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    let int_word_loads = asm5
        .code
        .windows(4)
        .filter(|w| *w == (crate::x64::OFF_STORE_INTERRUPT_WORD).to_le_bytes())
        .count();
    assert_eq!(
        int_word_loads, 0,
        "bounded 64-iter leaf loop must elide cancellation poll even when unrolled, got {int_word_loads}"
    );

    // 5. Branch relaxation must preserve 16-byte loop alignment when a crossing branch sits near +127 B.
    let mut align_asm = Asm::new();
    let lbl_loop = align_asm.new_label();
    let lbl_cold = align_asm.new_label();
    align_asm.test_rr(false, Gp::Rdi, Gp::Rdi);
    align_asm.jcc(Cond::Le, lbl_cold);
    align_asm.xor_rr(false, Gp::Rax, Gp::Rax);
    align_asm.mark_align16(lbl_loop);
    align_asm.bind(lbl_loop);
    align_asm.call_reloc(crate::x64::asm::RelocTarget::Func(0));
    for _ in 0..37 {
        align_asm.add_ri(false, Gp::Rax, 1); // ~116..125 bytes crossing loop
    }
    align_asm.cmp_rr(false, Gp::Rax, Gp::Rdi);
    align_asm.jcc(Cond::L, lbl_loop);
    align_asm.ret();
    align_asm.bind(lbl_cold);
    align_asm.xor_rr(false, Gp::Rax, Gp::Rax);
    align_asm.ret();
    align_asm.finish_labels().unwrap();
    let loop_off = align_asm.relocs[0].patch_off - 1;
    assert_eq!(
        loop_off & 15,
        0,
        "crossing branch near +127 B must stay rel32 so loop header stays 16-byte aligned (off={loop_off:#x})"
    );

    // Full StoreCdylib compile with verify=true must succeed cleanly!
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with edge opts must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_store_memoryless_transitive_import_call_preserves_r13_r14() {
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    use crate::x64::regalloc::AllocConfig;
    // Memoryless StoreCdylib module:
    // - import func 0: (i32) -> i32
    // - def 0 (func 1, $mid_import): calls import 0 non-tail (clobbers R13/R14 without restoring)
    // - def 1 (func 2, $outer_calls_mid): calls local func 1 (`callee_may_switch_context == false`,
    //   `callee_may_clobber_mem_regs == true`, so MUST NOT unlock R13/R14)
    // - def 2 (func 3, $pure_leaf): local leaf
    // - def 3 (func 4, $pure_caller): calls local func 3 (MUST still unlock R13 & R14)
    let ty_body = vec![
        2u8, // 2 types
        0x60, 1, 0x7f, 1, 0x7f, // type 0: (i32) -> i32
        0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 1: (i32, i32) -> i32
    ];
    // import "env" "imp" (func (type 0))
    let imp_body = vec![1u8, 3, b'e', b'n', b'v', 3, b'i', b'm', b'p', 0x00, 0];
    let f_mid = [0x20, 0, 0x10, 0, 0x41, 1, 0x6a]; // local.get 0; call 0; i32.const 1; i32.add
    let f_outer = [0x20, 0, 0x10, 1, 0x20, 1, 0x6a]; // local.get 0; call 1; local.get 1; i32.add
    let f_leaf = [0x20, 0, 0x41, 7, 0x6a]; // local.get 0; i32.const 7; i32.add
    let f_pure = [0x20, 0, 0x10, 3, 0x20, 1, 0x6a]; // local.get 0; call 3; local.get 1; i32.add
    let mut code = vec![4u8];
    code.extend_from_slice(&enc_body(&[], &f_mid));
    code.extend_from_slice(&enc_body(&[], &f_outer));
    code.extend_from_slice(&enc_body(&[], &f_leaf));
    code.extend_from_slice(&enc_body(&[], &f_pure));
    let wasm = wasm_module(&[
        section(1, &ty_body),
        section(2, &imp_body),
        func_sec(&[0, 1, 0, 1]),
        export_sec(&[("outer", 0, 2), ("pure", 0, 4)]),
        section(10, &code),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    assert!(module.memory.is_none());
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, module.imports.len() + bi).unwrap())
        .collect();
    crate::x64::opt::mark_context_switching_functions(
        &mut irs,
        module.imports.len(),
        &CompileBudget::new(None),
    )
    .unwrap();

    let mid_idx = module.imports.len() as u32;
    let pure_leaf_idx = (module.imports.len() + 2) as u32;
    let outer_ir = &irs[1];
    let pure_caller_ir = &irs[3];
    assert!(
        !outer_ir.callee_may_switch_context(mid_idx),
        "non-tail import caller should not force R15 save in caller"
    );
    assert!(
        outer_ir.callee_may_clobber_mem_regs(mid_idx),
        "non-tail import caller MUST be marked as clobbering R13/R14"
    );
    assert!(
        !pure_caller_ir.callee_may_clobber_mem_regs(pure_leaf_idx),
        "pure local callee must not clobber R13/R14"
    );

    let base_cfg = AllocConfig {
        allow_r12: true,
        allow_r13: false,
        allow_r14: true,
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: module.imports.len(),
        coalesce_joins: false,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    };
    let outer_cfg = base_cfg.for_function(outer_ir);
    assert!(
        !outer_cfg.allow_r13 && !outer_cfg.allow_r14,
        "transitive import caller must not borrow R13 or R14"
    );
    let pure_cfg = base_cfg.for_function(pure_caller_ir);
    assert!(
        pure_cfg.allow_r13 && pure_cfg.allow_r14,
        "pure local caller in memoryless Store module should still borrow R13 and R14"
    );
}

#[test]
fn x64_jump_table_targets_shared_trap_bodies() {
    use crate::x64::{TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INVALID_CONV, TRAP_OOB};
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[])]),
        func_sec(&[0]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let mut ir = lower_wasm_to_ir_unopt(val.decoded(), &module, 0).unwrap();
    ir.blocks.truncate(1);
    let codes = [
        TRAP_DIV_ZERO,
        TRAP_INDIRECT_CALL,
        TRAP_OOB,
        TRAP_INVALID_CONV,
    ]
    .repeat(2);
    let targets: Vec<_> = codes
        .iter()
        .map(|&code| {
            let bid = BlockId(ir.blocks.len() as u32);
            ir.blocks.push(Block {
                params: vec![],
                insts: vec![Inst {
                    res: None,
                    op: Op::Trap(code),
                }],
                term: Term::Unreachable,
                is_loop_header: false,
                preds: 1,
            });
            (bid, ValRange::EMPTY)
        })
        .collect();
    ir.blocks[0].term = Term::BrTable {
        idx: ir.params[0],
        table_idx: 0,
    };
    ir.br_tables.push(crate::x64::ir::BrTableData {
        default: targets[0],
        unique_edges: targets.clone(),
        targets,
    });
    let alloc = allocate(&ir).unwrap();
    let asm = crate::x64::lower::lower_ir_to_x64_with_outline(
        &ir,
        &alloc,
        &module,
        &layout,
        &crate::x64::RodataConsts::default(),
        TargetIsa::default(),
        None,
        None,
        None,
        None,
        true,
        false,
    )
    .unwrap();
    let ranges = asm.block_range_offsets().unwrap();
    let entries = asm.try_export_jt_entries().unwrap();
    assert_eq!(entries.len(), codes.len());
    for (&code, &(_, _, offset)) in codes.iter().zip(&entries) {
        let mut stub = Asm::new();
        stub.mov_ri32(Gp::R11, u32::from(code));
        assert!(asm.code[offset as usize..].starts_with(&stub.code));
        assert_eq!(
            asm.code
                .windows(stub.code.len())
                .filter(|w| *w == stub.code)
                .count(),
            1
        );
    }
    assert!(ranges[1..].iter().all(|r| r.is_empty()));
}

#[test]
fn x64_dominated_gc_guards_and_dynamic_array_scratch() {
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    let wasm = wasm_module(&[
        section(
            1,
            &[3, 0x5e, 0x7f, 0, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f],
        ),
        func_sec(&[2, 2]),
        export_sec(&[("array", 0, 0), ("struct", 0, 1)]),
        code_sec(&[
            // array.new followed by two ref.as_non_null guards and array.len
            enc_body(&[], &[0x41, 9, 0x20, 0, 0xfb, 6, 0, 0xd4, 0xd4, 0xfb, 15]),
            // struct.new followed by two ref.as_non_null guards and struct.get
            enc_body(&[], &[0x20, 0, 0xfb, 0, 1, 0xd4, 0xd4, 0xfb, 2, 1, 0]),
        ]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module_for_target(val.decoded(), X64Target::StoreCdylib, None).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    for func in 0..2 {
        let ir = lower_wasm_to_ir_unopt(val.decoded(), &module, func).unwrap();
        let config = crate::x64::regalloc::AllocConfig {
            is_store: true,
            ..Default::default()
        }
        .for_function(&ir);
        let alloc = crate::x64::regalloc::allocate_with_config(&ir, config, None).unwrap();
        let asm = crate::x64::lower::lower_ir_to_x64_with_outline(
            &ir,
            &alloc,
            &module,
            &layout,
            &crate::x64::RodataConsts::default(),
            TargetIsa::default(),
            None,
            None,
            None,
            None,
            true,
            false,
        )
        .unwrap();
        let ranges = asm.block_range_offsets().unwrap();
        // R15-relative disp8 memory operands in the array allocation used to read
        // or write offset 0x40 on both sides of the collection safepoint.
        let accesses = asm
            .code
            .windows(4)
            .filter(|w| {
                (w[0] & 0xf9) == 0x49
                    && matches!(w[1], 0x89 | 0x8b | 0x03 | 0x2b)
                    && w[2] & 0xc7 == 0x47
                    && w[3] == crate::x64::OFF_SCRATCH_TMP as u8
            })
            .count();
        if func == 0 {
            assert_eq!(accesses, 0);
        }
        let mut dominated_guards = 0;
        for (&bid, range) in alloc.block_order.iter().zip(ranges) {
            let bb = &ir.blocks[bid as usize];
            if bid != 0 && bb.insts.is_empty() && matches!(bb.term, Term::CmpBranch { .. }) {
                dominated_guards += 1;
                let code = &asm.code[range.start as usize..range.end as usize];
                assert!(
                    code.is_empty() || matches!(code, [0xeb, _] | [0xe9, _, _, _, _]),
                    "redundant null guard: {code:02x?}"
                );
            }
        }
        assert_eq!(dominated_guards, 1);
    }
}

#[test]
fn x64_store_callee_saved_loop_interrupt_hoisting_and_gc_safepoints() {
    use crate::x64::module::{X64Target, admit_x64_module_for_target};
    use crate::x64::regalloc::{AllocConfig, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // Types:
    //   0: struct $node (field i64)
    //   1: func (i32) -> i32  (recursive barrier f0)
    //   2: func (i32) -> i64  (f1: loop with GC alloc + call, free callee-saved GP!)
    //   3: func (i32) -> i64  (f2: loop with GC alloc + call + 8 live values occupying all callee-saved GPs!)
    let mut ty_sec = vec![3u8];
    ty_sec.extend_from_slice(&[0x5f, 1, 0x7e, 0]); // struct { i64 }
    ty_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    ty_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7e]);

    let f0_body = vec![
        0x20, 0, 0x41, 0, 0x4c, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x20, 0, 0x41, 1, 0x6b, 0x10,
        0, 0x6a, 0x0b,
    ];

    // f1(n: i32) -> i64:
    //   locals: 0=n(i32), 1=i(i32), 2=acc(i64), 3=obj(ref null 0)
    //   for i in 0..n {
    //     obj = struct.new 0 (acc + i64.extend_i32_u(f0(i & 3)))
    //     acc = struct.get 0 0 obj
    //   }
    //   return acc
    let f1_body = vec![
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4e, 0x0d, 1, // if i >=s n break
        0x20, 2, 0x20, 1, 0x41, 3, 0x71, 0x10, 0, 0xad, 0x7c, // acc + f0(i & 3)
        0xfb, 0x00, 0, 0x22, 3, // obj = struct.new 0 (...)
        0xfb, 0x02, 0, 0, 0x21, 2, // acc = obj.f0
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, // i += 1; br 0
        0x20, 2,
    ];

    // f2(n: i32) -> i64: 6 live GC refs + scalars across call in loop, occupying all callee-saved GPs.
    let mut f2_body = Vec::new();
    for k in 0u8..6 {
        f2_body.extend_from_slice(&[0x20, 0, 0xad, 0x42, k + 1, 0x7c, 0xfb, 0x00, 0, 0x21, 3 + k]);
    }
    f2_body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4e, 0x0d, 1]);
    f2_body.extend_from_slice(&[0x20, 2, 0x20, 1, 0x41, 3, 0x71, 0x10, 0, 0xad, 0x7c]);
    for k in 0u8..6 {
        f2_body.extend_from_slice(&[0x20, 3 + k, 0xfb, 0x02, 0, 0, 0x7c]);
    }
    f2_body.extend_from_slice(&[
        0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    f2_body.extend_from_slice(&[0x20, 2]);
    for k in 0u8..6 {
        f2_body.extend_from_slice(&[0x20, 3 + k, 0xfb, 0x02, 0, 0, 0x85]);
    }

    let enc_gc_body = |groups: &[(u32, &[u8])], body: &[u8]| -> Vec<u8> {
        let mut payload = Vec::new();
        leb_u32(&mut payload, groups.len() as u32);
        for &(cnt, ty_bytes) in groups {
            leb_u32(&mut payload, cnt);
            payload.extend_from_slice(ty_bytes);
        }
        payload.extend_from_slice(body);
        payload.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(&payload);
        out
    };

    let mut code = vec![3u8];
    code.extend_from_slice(&enc_body(&[], &f0_body));
    code.extend_from_slice(&enc_gc_body(
        &[(1, &[0x7f]), (1, &[0x7e]), (1, &[0x63, 0])],
        &f1_body,
    ));
    code.extend_from_slice(&enc_gc_body(
        &[(1, &[0x7f]), (1, &[0x7e]), (6, &[0x63, 0])],
        &f2_body,
    ));

    let wasm = wasm_module(&[
        section(1, &ty_sec),
        func_sec(&[1, 2, 2]),
        export_sec(&[("hoist", 0, 1), ("fallback", 0, 2)]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module_for_target(val.decoded(), X64Target::StoreCdylib, None).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let mut irs: Vec<IrFunc> = (0..3)
        .map(|bi| lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let effects = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }
    crate::x64::opt::mark_context_switching_functions(
        &mut irs,
        module.imports.len(),
        &CompileBudget::new(None),
    )
    .unwrap();

    let base_cfg = AllocConfig {
        coalesce_joins: true,
        allow_r12: true,
        allow_r13: false,
        allow_r14: true,
        has_bmi2: true,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: 0,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    };

    // f1: must hoist `[R15 + OFF_STORE_INTERRUPT_WORD]` into a free callee-saved GP (`Rbx`..`R14`)
    // that is NOT used by `alloc`, included in `pushed_callee_mask`, and strictly CLEAR in every
    // safepoint's `live_callee_mask`.
    let cfg1 = base_cfg.for_function(&irs[1]);
    let alloc1 = allocate_with_config(&irs[1], cfg1, None).unwrap();
    verify_alloc_with_config(&irs[1], &alloc1, cfg1).unwrap();
    assert!(!alloc1.safepoints.is_empty(), "f1 must have GC safepoints");
    let alloc1_pushed_mask: u8 = alloc1
        .used_callee_gp
        .iter()
        .filter_map(|&g| match g {
            Gp::Rbx => Some(1u8 << 0),
            Gp::Rbp => Some(1u8 << 1),
            Gp::R12 => Some(1u8 << 2),
            Gp::R13 => Some(1u8 << 3),
            Gp::R14 => Some(1u8 << 4),
            _ => None,
        })
        .fold(0u8, |a, b| a | b);
    let asm1 = crate::x64::lower::lower_ir_to_x64_with_outline(
        &irs[1],
        &alloc1,
        &module,
        &layout,
        &crate::x64::RodataConsts::default(),
        TargetIsa::default(),
        None,
        None,
        None,
        None,
        true,
        false,
    )
    .unwrap();
    assert!(!asm1.safepoints.is_empty());
    let emitted_pushed_mask = asm1.safepoints[0].pushed_callee_mask;
    let hoisted_bit = emitted_pushed_mask & !alloc1_pushed_mask;
    assert_eq!(
        hoisted_bit.count_ones(),
        1,
        "expected exactly 1 extra hoisted callee-saved GP in pushed_callee_mask (alloc={alloc1_pushed_mask:#b}, emitted={emitted_pushed_mask:#b})"
    );
    for sp in &asm1.safepoints {
        assert_eq!(sp.pushed_callee_mask, emitted_pushed_mask);
        assert_eq!(
            sp.live_callee_mask & hoisted_bit,
            0,
            "hoisted interrupt pointer GP must NEVER appear in live_callee_mask"
        );
        assert_eq!(
            sp.frame_caller_ret_off % 16,
            8,
            "frame_caller_ret_off ({}) must preserve 16-byte stack alignment before calls",
            sp.frame_caller_ret_off
        );
    }

    // f2: when all callee-saved GPs are occupied by live GC refs/scalars, lowering falls back cleanly.
    let cfg2 = base_cfg.for_function(&irs[2]);
    let alloc2 = allocate_with_config(&irs[2], cfg2, None).unwrap();
    verify_alloc_with_config(&irs[2], &alloc2, cfg2).unwrap();
    let asm2 = crate::x64::lower::lower_ir_to_x64_with_outline(
        &irs[2],
        &alloc2,
        &module,
        &layout,
        &crate::x64::RodataConsts::default(),
        TargetIsa::default(),
        None,
        None,
        None,
        None,
        true,
        false,
    )
    .unwrap();
    for sp in &asm2.safepoints {
        assert_eq!(sp.frame_caller_ret_off % 16, 8);
    }
}

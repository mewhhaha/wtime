use super::*;

#[test]
fn peel_boundary_clamped_loops_remaps_load_scaled_and_axpy_keeps_unrelated_checks() {
    use crate::x64::ir::{CmpBranchKind, CmpOp, FloatBinOp, LoadKind, StoreKind};
    // Build a minimal admitted module with 1 page of memory for IR verification.
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f, 0x7c], &[])]),
        func_sec(&[0]),
        section(5, &[1, 0x00, 1]),
        export_sec(&[("f", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();

    // 1. Boundary-clamped loop containing `LoadScaled` + `AddScaled` + `StoreScaled` + boundary select.
    let mut ir = IrFunc {
        func_index: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        params: vec![Val(0), Val(1), Val(2)],
        result_tys: vec![],
        val_tys: vec![
            Ty::I32, // v0: init
            Ty::I32, // v1: limit
            Ty::F64, // v2: unused param
            Ty::I32, // v3: iv
            Ty::I32, // v4: next_i = iv + 1
            Ty::I32, // v5: clamped = (iv == 0) ? v0 : iv
            Ty::I32, // v6: loaded = LoadScaled(I32, clamped, 4, 0)
            Ty::I32, // v7: scaled = AddScaled(v6, clamped, 2, 16)
        ],
        blocks: vec![
            Block {
                params: vec![Val(0), Val(1), Val(2)],
                insts: vec![],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 0, len: 1 },
                },
                preds: 0,
                is_loop_header: false,
            },
            Block {
                params: vec![Val(3)],
                insts: vec![
                    Inst {
                        res: Some(Val(4)),
                        op: Op::I32BinImm(IntBinOp::Add, Val(3), 1),
                    },
                    Inst {
                        res: Some(Val(5)),
                        op: Op::CmpSelect {
                            kind: CmpBranchKind::I32Imm(CmpOp::Eq, 0),
                            a: Val(3),
                            b: Val(3),
                            tv: Val(0),
                            fv: Val(3),
                        },
                    },
                    Inst {
                        res: Some(Val(6)),
                        op: Op::LoadScaled {
                            kind: LoadKind::I32,
                            addr: Val(5),
                            scale: 4,
                            offset: 0,
                        },
                    },
                    Inst {
                        res: Some(Val(7)),
                        op: Op::AddScaled {
                            is64: false,
                            base: Val(6),
                            idx: Val(5),
                            shift: 2,
                            disp: 16,
                        },
                    },
                    Inst {
                        res: None,
                        op: Op::StoreScaled {
                            kind: StoreKind::I32,
                            addr: Val(3),
                            val: Val(7),
                            scale: 4,
                            offset: 0,
                        },
                    },
                ],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: Val(4),
                    b: Val(1),
                    then_bb: BlockId(1),
                    then_args: ValRange { start: 1, len: 1 },
                    else_bb: BlockId(2),
                    else_args: ValRange::EMPTY,
                },
                preds: 2,
                is_loop_header: true,
            },
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange::EMPTY,
                },
                preds: 1,
                is_loop_header: false,
            },
        ],
        val_pool: vec![Val(0), Val(4)],
        v128_consts: vec![],
        br_tables: vec![],
        cont_handlers: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
    };
    let eff =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
    verify_ir(&ir, &module)
        .expect("peeled loop with LoadScaled/AddScaled/StoreScaled must stay valid SSA");

    // 2. AXPY loop with an unrelated trapping `BoundsCheck` (addr = limit, end_off = 999999)
    // must NOT be vectorized into `Op::F64AxpyLoop` (which would silently drop the BoundsCheck!).
    let mut axpy = IrFunc {
        func_index: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        params: vec![Val(0), Val(1), Val(2)],
        result_tys: vec![],
        val_tys: vec![
            Ty::I32, // v0: init (0)
            Ty::I32, // v1: limit
            Ty::F64, // v2: scale
            Ty::I32, // v3: iv
            Ty::I32, // v4: byte_off = iv << 3
            Ty::F64, // v5: dst_val = load(F64, byte_off, 0)
            Ty::F64, // v6: src_val = load(F64, byte_off, 256)
            Ty::F64, // v7: prod = src_val * scale
            Ty::F64, // v8: out = dst_val + prod
            Ty::I32, // v9: next = iv + 1
        ],
        blocks: vec![
            Block {
                params: vec![Val(0), Val(1), Val(2)],
                insts: vec![],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 0, len: 1 },
                },
                preds: 0,
                is_loop_header: false,
            },
            Block {
                params: vec![Val(3)],
                insts: vec![
                    Inst {
                        res: None,
                        op: Op::BoundsCheck {
                            addr: Val(1),
                            end_off: 999_999,
                            for_bulk: false,
                        },
                    },
                    Inst {
                        res: Some(Val(4)),
                        op: Op::I32BinImm(IntBinOp::Shl, Val(3), 3),
                    },
                    Inst {
                        res: Some(Val(5)),
                        op: Op::Load {
                            kind: LoadKind::F64,
                            addr: Val(4),
                            offset: 0,
                            checked: false,
                        },
                    },
                    Inst {
                        res: Some(Val(6)),
                        op: Op::Load {
                            kind: LoadKind::F64,
                            addr: Val(4),
                            offset: 256,
                            checked: false,
                        },
                    },
                    Inst {
                        res: Some(Val(7)),
                        op: Op::F64Bin(FloatBinOp::Mul, Val(6), Val(2)),
                    },
                    Inst {
                        res: Some(Val(8)),
                        op: Op::F64Bin(FloatBinOp::Add, Val(5), Val(7)),
                    },
                    Inst {
                        res: None,
                        op: Op::Store {
                            kind: StoreKind::F64,
                            addr: Val(4),
                            val: Val(8),
                            offset: 0,
                            checked: true,
                        },
                    },
                    Inst {
                        res: Some(Val(9)),
                        op: Op::I32BinImm(IntBinOp::Add, Val(3), 1),
                    },
                ],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: Val(9),
                    b: Val(1),
                    then_bb: BlockId(1),
                    then_args: ValRange { start: 1, len: 1 },
                    else_bb: BlockId(2),
                    else_args: ValRange::EMPTY,
                },
                preds: 2,
                is_loop_header: true,
            },
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange::EMPTY,
                },
                preds: 1,
                is_loop_header: false,
            },
        ],
        val_pool: vec![Val(0), Val(9)],
        v128_consts: vec![],
        br_tables: vec![],
        cont_handlers: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
    };
    let eff2 = crate::x64::opt::compute_module_effects(std::slice::from_ref(&axpy), &module, None)
        .unwrap();
    crate::x64::opt::optimize_func_stage2(&mut axpy, &module, &eff2, None).unwrap();
    verify_ir(&axpy, &module).unwrap();
    assert!(
        !axpy.blocks.iter().any(|b| b
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::F64AxpyLoop { .. }))),
        "AXPY vectorization must NOT drop an unrelated BoundsCheck"
    );
}

#[test]
fn x64_dynamic_bce_and_slp_wide_zmm_ymm_overlap_and_trap_parity() {
    use crate::x64::asm::{Asm, Gp, Mem, Xmm};
    use crate::x64::ir::Op;

    // 1. Disassemble every newly added YMM/ZMM FMA3, broadcast-128, and EVEX opmask encoder
    //    via GNU `objdump` (gated on x86-64 hosts) to guarantee zero `(bad)` encodings.
    let mut a = Asm::new();
    a.use_vex = true;
    let m0 = Mem::indexed(Gp::R14, Gp::Rbx, 1, 0);
    let m64 = Mem::indexed(Gp::R14, Gp::Rcx, 1, 64);
    a.vfmadd231ps_yyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm0);
    a.vfmadd231ps_yym(Xmm::Xmm15, Xmm::Xmm14, m0);
    a.vfnmadd231ps_yyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm0);
    a.vfnmadd231ps_yym(Xmm::Xmm15, Xmm::Xmm14, m64);
    a.vfmadd231pd_yyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm0);
    a.vfmadd231pd_yym(Xmm::Xmm15, Xmm::Xmm14, m0);
    a.vfnmadd231pd_yyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm0);
    a.vfnmadd231pd_yym(Xmm::Xmm15, Xmm::Xmm14, m64);
    a.vinsertf128_yyx(Xmm::Xmm14, Xmm::Xmm7, Xmm::Xmm7, 1);
    a.vcmpeqps_yyy(Xmm::Xmm0, Xmm::Xmm15, Xmm::Xmm15);
    a.vcmpeqpd_yyy(Xmm::Xmm0, Xmm::Xmm15, Xmm::Xmm15);
    a.vblendvps_yyyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm15, Xmm::Xmm0);
    a.vblendvpd_yyyy(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm15, Xmm::Xmm0);
    a.vblendvps_xxxx(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm15, Xmm::Xmm0);
    a.vblendvpd_xxxx(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm15, Xmm::Xmm0);
    a.vshufi32x4_zzz(Xmm::Xmm14, Xmm::Xmm20, Xmm::Xmm20, 0x00);
    a.vinsertf32x4_yyx(Xmm::Xmm14, Xmm::Xmm20, Xmm::Xmm20, 1);
    a.vfmadd231ps_zzz(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm18);
    a.vfmadd231ps_zzm(Xmm::Xmm15, Xmm::Xmm14, m64);
    a.vfnmadd231ps_zzz(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm19);
    a.vfnmadd231ps_zzm(Xmm::Xmm15, Xmm::Xmm14, m0);
    a.vfmadd231pd_zzz(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm18);
    a.vfmadd231pd_zzm(Xmm::Xmm15, Xmm::Xmm14, m64);
    a.vfnmadd231pd_zzz(Xmm::Xmm15, Xmm::Xmm14, Xmm::Xmm19);
    a.vfnmadd231pd_zzm(Xmm::Xmm15, Xmm::Xmm14, m0);
    a.vcmpps_k1_evex(2, Xmm::Xmm15, Xmm::Xmm15, 3);
    a.vmovaps_k1_evex(2, Xmm::Xmm15, Xmm::Xmm14);
    a.vcmppd_k1_evex(2, Xmm::Xmm15, Xmm::Xmm15, 3);
    a.vmovapd_k1_evex(2, Xmm::Xmm15, Xmm::Xmm14);
    a.vcmpps_k1_evex(1, Xmm::Xmm15, Xmm::Xmm15, 3);
    a.vmovaps_k1_evex(1, Xmm::Xmm15, Xmm::Xmm14);
    a.vcmpps_k1_evex(0, Xmm::Xmm15, Xmm::Xmm15, 3);
    a.vmovaps_k1_evex(0, Xmm::Xmm15, Xmm::Xmm14);
    // Also verify EVEX memory-lane insert/extract & RIP-relative vpshufb on Xmm20 (`disp8*N` scaling!).
    let m8 = Mem::indexed(Gp::R14, Gp::Rcx, 1, 8);
    a.pinsrb_xm(Xmm::Xmm20, m8, 3);
    a.pinsrw_xm(Xmm::Xmm20, m8, 2);
    a.pinsrd_xm(Xmm::Xmm20, m8, 1);
    a.pinsrq_xm(Xmm::Xmm20, m8, 1);
    a.pextrb_mx(m8, Xmm::Xmm20, 3);
    a.pextrw_mx(m8, Xmm::Xmm20, 2);
    a.pextrd_mx(m8, Xmm::Xmm20, 1);
    a.pextrq_mx(m8, Xmm::Xmm20, 1);
    a.pshufb_rip(Xmm::Xmm20, crate::x64::asm::RelocTarget::LocalRodata(0));
    a.finish_labels().unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-wide-zmm-disasm");
        let bin_path = root.0.join("wide.bin");
        std::fs::write(&bin_path, &a.code).unwrap();
        let out = std::process::Command::new("objdump")
            .args(["-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel"])
            .arg(&bin_path)
            .output()
            .expect("objdump must succeed");
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("(bad)"), "bad wide encoding:\n{text}");
        for expect in [
            "vfmadd231ps ymm15,ymm14,YMMWORD PTR [r14+rbx*1]",
            "vfnmadd231pd ymm15,ymm14,YMMWORD PTR [r14+rcx*1+0x40]",
            "vshufi32x4 zmm14,zmm20,zmm20,0x0",
            "vinsertf32x4 ymm14,ymm20,xmm20,0x1",
            "vfmadd231ps zmm15,zmm14,ZMMWORD PTR [r14+rcx*1+0x40]",
            "vcmpunordps k1,zmm15,zmm15",
            "vmovaps zmm15{k1},zmm14",
            "vcmpunordpd k1,zmm15,zmm15",
            "vmovapd zmm15{k1},zmm14",
            "vpinsrb xmm20,xmm20,BYTE PTR [r14+rcx*1+0x8],0x3",
            "vpinsrw xmm20,xmm20,WORD PTR [r14+rcx*1+0x8],0x2",
            "vpinsrd xmm20,xmm20,DWORD PTR [r14+rcx*1+0x8],0x1",
            "vpinsrq xmm20,xmm20,QWORD PTR [r14+rcx*1+0x8],0x1",
            "vpextrb BYTE PTR [r14+rcx*1+0x8],xmm20,0x3",
            "vpextrw WORD PTR [r14+rcx*1+0x8],xmm20,0x2",
            "vpextrd DWORD PTR [r14+rcx*1+0x8],xmm20,0x1",
            "vpextrq QWORD PTR [r14+rcx*1+0x8],xmm20,0x1",
            "vpshufb xmm20,xmm20,XMMWORD PTR [rip+",
        ] {
            assert!(text.contains(expect), "missing `{expect}` in:\n{text}");
        }
    }

    // 2. Wasm module with a bottom-tested 4× unrolled descending f32x4 FMA + NaN-canon loop
    //    (exact shape of `particle_spark_simd` / `ink_ecs`):
    //    `run(dst: i32, px: i32, vx: i32, n_elems: i32) -> i32`
    //    For `i = 0, 16, 32, ... < n_elems` (`off += 64`):
    //      for k in [48, 32, 16, 0]:
    //        t = f32x4.relaxed_madd(load(vx + off + k), splat(0.5), load(px + off + k))
    //        t = v128.bitselect(t, splat(qNaN 0x7fc00000), f32x4.eq(t, t))
    //        store(dst + off + k, t)
    //    Then returns XOR of first 16 words at `dst` (with bit-exact NaN payloads!).
    //    Also tests:
    //      - Disjoint buffers (hits fast ZMM / YMM path)
    //      - Exact in-place `dst == px` (hits fast ZMM / YMM path)
    //      - Forward partial overlap `dst == px + 16` (MUST hit slow exact-order fallback!)
    //      - Backward partial overlap `dst == px - 16` (MUST hit slow exact-order fallback!)
    //      - OOB boundary (`dst = 65536 - 48`) MUST trap with `TRAP_OOB` (code 1)!
    let mut run_body = Vec::new();
    // Locals: 0=dst, 1=px, 2=vx, 3=n_elems, 4=i, 5=off, 6=dt(v128), 7=qnan(v128), 8=tmp(v128)
    // dt = f32x4.splat(0.5)
    run_body.push(0x43);
    run_body.extend_from_slice(&0.5f32.to_bits().to_le_bytes());
    run_body.extend_from_slice(&[0xfd, 0x13, 0x21, 6]); // f32x4.splat; local.set 6
    // qnan = v128.const [0x7fc00000; 4]
    run_body.extend_from_slice(&[0xfd, 0x0c]);
    for _ in 0..4 {
        run_body.extend_from_slice(&0x7fc0_0000u32.to_le_bytes());
    }
    run_body.extend_from_slice(&[0x21, 7]); // local.set 7
    // if (0 <u n_elems) { i = 0; off = 0; loop { ... i += 16; off += 64; br_if 0 (i <u n_elems) } }
    run_body.extend_from_slice(&[
        0x41, 0, 0x20, 3, 0x49, // 0 <u n_elems
        0x04, 0x40, // if
        0x41, 0, 0x21, 4, // i = 0
        0x41, 0, 0x21, 5, // off = 0
        0x03, 0x40, // loop
    ]);
    for &k in &[48u32, 32, 16, 0] {
        // dst + off
        run_body.extend_from_slice(&[0x20, 0, 0x20, 5, 0x6a]);
        // vx + off -> load k
        run_body.extend_from_slice(&[0x20, 2, 0x20, 5, 0x6a, 0xfd, 0x00, 0x02]);
        leb_u32(&mut run_body, k);
        // dt
        run_body.extend_from_slice(&[0x20, 6]);
        // px + off -> load k
        run_body.extend_from_slice(&[0x20, 1, 0x20, 5, 0x6a, 0xfd, 0x00, 0x02]);
        leb_u32(&mut run_body, k);
        // f32x4.relaxed_madd -> local.tee 8
        run_body.extend_from_slice(&[0xfd, 0x85, 0x02, 0x22, 8]);
        // qnan
        run_body.extend_from_slice(&[0x20, 7]);
        // f32x4.eq(tmp, tmp)
        run_body.extend_from_slice(&[0x20, 8, 0x20, 8, 0xfd, 0x41]);
        // v128.bitselect
        run_body.extend_from_slice(&[0xfd, 0x52]);
        // v128.store offset=k
        run_body.extend_from_slice(&[0xfd, 0x0b, 0x02]);
        leb_u32(&mut run_body, k);
    }
    run_body.extend_from_slice(&[
        0x20, 5, 0x41, 0xc0, 0x00, 0x6a, 0x21, 5, // off += 64
        0x20, 4, 0x41, 16, 0x6a, 0x22, 4, // i = i + 16
        0x20, 3, 0x49, 0x0d, 0, // br_if 0 (i <u n_elems)
        0x0b, 0x0b, // end loop, end if
    ]);
    // Hash first 32 floats starting at `dst` (for n_elems >= 32) using rotating XOR of raw bits.
    run_body.extend_from_slice(&[0x41, 0, 0x21, 4]); // acc = 0 in local 4
    run_body.extend_from_slice(&[0x41, 0, 0x21, 5]); // j = 0 in local 5
    run_body.extend_from_slice(&[
        0x03, 0x40, // loop
        0x20, 4, 0x41, 1, 0x77, // rotl(acc, 1)
        0x20, 0, 0x20, 5, 0x41, 2, 0x74, 0x6a, // dst + (j << 2)
        0x28, 0x02, 0x00, // i32.load
        0x73, 0x21, 4, // xor -> acc
        0x20, 5, 0x41, 1, 0x6a, 0x22, 5, 0x20, 3, 0x49, 0x0d, 0, // j += 1; br_if (j <u n)
        0x0b, 0x20, 4, // end loop; return acc
    ]);

    // Helper `init(base: i32, n: i32, kind: i32)`: fills `n` f32 elements (including a signaling/payload NaN at lane 7!).
    let mut init_body = Vec::new();
    // Locals: 0=base, 1=n, 2=kind, 3=i
    init_body.extend_from_slice(&[
        0x41, 0, 0x21, 3, // i = 0
        0x03, 0x40, // loop
        0x20, 0, 0x20, 3, 0x41, 2, 0x74, 0x6a, // base + (i << 2)
        // if kind == 1 && i == 7: store custom NaN payload 0x7fc01234, else f32(i + kind*10) * 0.25
        0x20, 2, 0x41, 1, 0x46, 0x20, 3, 0x41, 7, 0x46, 0x71, // (kind == 1) & (i == 7)
        0x04, 0x7f, // if -> i32
        0x41,
    ]);
    leb_i32(&mut init_body, 0x7fc0_1234i32);
    init_body.extend_from_slice(&[
        0x05, // else
        0x20, 3, 0x20, 2, 0x41, 10, 0x6c, 0x6a, // i + kind * 10
        0xb3, // f32.convert_i32_u
        0x43,
    ]);
    init_body.extend_from_slice(&0.25f32.to_bits().to_le_bytes());
    init_body.extend_from_slice(&[
        0x94, 0xbc, // f32.mul; i32.reinterpret_f32
        0x0b, // end if
        0x36, 0x02, 0x00, // i32.store
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x20, 1, 0x49, 0x0d, 0, // i += 1; br_if (i <u n)
        0x0b,
    ]);

    // Wrapper `run(case_id: i32) -> i32` (1-arg wtime-aot cdylib ABI export) calling `init` + `kernel` across
    // 5 distinct call sites (preventing single-caller inlining so `dst`/`px`/`vx`/`n` stay dynamic!):
    //   0: Disjoint: dst=0x3000, px=0x1000, vx=0x2000, n=32
    //   1: Exact in-place: dst=0x1000, px=0x1000, vx=0x2000, n=32
    //   2: Forward partial overlap (+16B): dst=0x1010, px=0x1000, vx=0x2000, n=32
    //   3: Backward partial overlap (-16B): dst=0x0ff0, px=0x1000, vx=0x2000, n=32
    //   4: OOB boundary (1 page = 65536 = 0x10000): dst=0xffd0 (+48..+64 exceeds 65536!), n=16 -> TRAP_OOB!
    let cases: [(i32, i32, i32, i32); 5] = [
        (0x3000, 0x1000, 0x2000, 32),
        (0x1000, 0x1000, 0x2000, 32),
        (0x1010, 0x1000, 0x2000, 32),
        (0x0ff0, 0x1000, 0x2000, 32),
        (0xffd0, 0x1000, 0x2000, 16),
    ];
    let mut dispatch_body = Vec::new();
    // init(0x1000, 128, 1); init(0x2000, 128, 2);
    dispatch_body.push(0x41);
    leb_i32(&mut dispatch_body, 0x1000);
    dispatch_body.push(0x41);
    leb_i32(&mut dispatch_body, 128);
    dispatch_body.extend_from_slice(&[0x41, 1, 0x10, 1]);
    dispatch_body.push(0x41);
    leb_i32(&mut dispatch_body, 0x2000);
    dispatch_body.push(0x41);
    leb_i32(&mut dispatch_body, 128);
    dispatch_body.extend_from_slice(&[0x41, 2, 0x10, 1]);
    for (idx, &(d, p, v, n)) in cases.iter().enumerate() {
        dispatch_body.extend_from_slice(&[0x20, 0, 0x41, idx as u8, 0x46, 0x04, 0x40]);
        dispatch_body.push(0x41);
        leb_i32(&mut dispatch_body, d);
        dispatch_body.push(0x41);
        leb_i32(&mut dispatch_body, p);
        dispatch_body.push(0x41);
        leb_i32(&mut dispatch_body, v);
        dispatch_body.push(0x41);
        leb_i32(&mut dispatch_body, n);
        dispatch_body.extend_from_slice(&[0x10, 0, 0x0f, 0x0b]); // call kernel; return; end
    }
    dispatch_body.extend_from_slice(&[0x41, 0]);

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f, 0x7f, 0x7f], &[0x7f]),
            (&[0x7f, 0x7f, 0x7f], &[]),
            (&[0x7f], &[0x7f]),
        ]),
        func_sec(&[0, 1, 2]),
        section(5, &[1, 0x01, 1, 2]),
        export_sec(&[("run", 0, 2)]),
        code_sec(&[
            enc_body(&[(2, 0x7f), (3, 0x7b)], &run_body),
            enc_body(&[(1, 0x7f)], &init_body),
            enc_body(&[], &dispatch_body),
        ]),
    ]);

    // Verify Stage 2 emits `Op::SlpWideChain` on `kernel` in default mode, and does NOT emit it under `--spectre-mitigations`!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let ir_raw = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir_raw), &module, None)
            .unwrap();

    let mut ir_fast = ir_raw.clone();
    crate::x64::opt::optimize_func_stage2(&mut ir_fast, &module, &effects, None).unwrap();
    verify_ir(&ir_fast, &module).unwrap();
    assert!(
        ir_fast.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::SlpWideChain { .. }))),
        "expected Stage 2 dynamic BCE + slp_fuse_v128_wide to emit Op::SlpWideChain"
    );

    let mut ir_spec = ir_raw;
    let mut sc = crate::x64::opt::Stage2Scratch::default();
    crate::x64::opt::optimize_func_stage2_with_options(
        &mut ir_spec,
        &module,
        &effects,
        true,
        None,
        &mut sc,
    )
    .unwrap();
    verify_ir(&ir_spec, &module).unwrap();
    assert!(
        !ir_spec.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::SlpWideChain { .. }))),
        "Spectre-mitigated build must NOT emit Op::SlpWideChain"
    );

    // Compile for x64-v2, x64-v3, x64-v4 AND AArch64, and verify live native execution parity
    // against `wtime-runtime` across disjoint, in-place, forward/backward partial overlap, and OOB trap!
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
    let so_v2 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v2,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v3 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v3,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v4 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v4,
            ..Default::default()
        },
    )
    .unwrap();
    let a64_so = crate::aarch64::compile_wasm_to_aarch64(
        &wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();
    assert!(!a64_so.is_empty());

    // Execute reference oracle in `wtime-runtime`!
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
    for case_id in 0..cases.len() {
        match store.invoke(run_fn, &[wtime_runtime::Value::I32(case_id as i32)]) {
            Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                wtime_runtime::Value::I32(x) => expected.push(Ok(x as u32)),
                other => panic!("unexpected return value: {other:?}"),
            },
            Err(e) if e.trap_code == Some(wtime_types::TrapCode::MemoryOutOfBounds) => {
                expected.push(Err(2));
            }
            other => panic!("unexpected oracle outcome for case {case_id}: {other:?}"),
        }
    }
    assert_eq!(expected[4], Err(2), "case 4 must trap OOB in oracle");
    // Sanity check: backward partial overlap (-16B) reads what k=48 just overwrote at px+32,
    // so its hash must genuinely differ from exact in-place / disjoint!
    assert_ne!(
        expected[3], expected[0],
        "backward partial overlap must produce a distinct bit-exact result"
    );

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-wide-zmm-parity");
        let mut script = String::new();
        for case_id in 0..cases.len() {
            script.push_str(&format!("call run {case_id:x}\n"));
        }

        for (name, bytes, req_avx2, req_avx512) in [
            ("v2.so", &so_v2, false, false),
            ("v3.so", &so_v3, true, false),
            ("v4.so", &so_v4, true, true),
        ] {
            if req_avx512
                && !(std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx512vl")
                    && std::arch::is_x86_feature_detected!("avx512bw")
                    && std::arch::is_x86_feature_detected!("avx512dq"))
            {
                continue;
            }
            if req_avx2
                && !(std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma"))
            {
                continue;
            }
            let p = root.0.join(name);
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
            assert!(out.status.success(), "{name} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"), "{name}: {stdout}");
            for (case_id, &exp) in expected.iter().enumerate() {
                let line = lines.next().expect("missing CALL line");
                let parts: Vec<&str> = line.split_whitespace().collect();
                assert_eq!(parts[0], "CALL", "{name} case {case_id}: {line}");
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(val) => {
                        assert_eq!(
                            (rc, trap, res),
                            (0, 0, u64::from(val)),
                            "wide parity mismatch on {name} case {case_id}"
                        );
                    }
                    Err(exp_trap) => {
                        assert_ne!(rc, 0, "{name} case {case_id} should trap");
                        assert_eq!(
                            trap, exp_trap,
                            "wide trap code mismatch on {name} case {case_id}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn x64_audit_dyn_bce_and_wrap_select_zero_flags_and_slp_bcast_xmm0() {
    // Regression tests for the 3 concrete bugs caught by the independent AOT soundness audit:
    //  1) `DynBound::Const` / `LoopBound::Const` wrapping overflow on `(x & mask) + k` and `(x & mask) * 3`
    //     MUST NOT bypass bounds checks!
    //  2) `Op::Select` zero-specialized `cmovcc` reusing live cond flags MUST NOT clobber RFLAGS via `xor`!
    //  3) `Op::SlpWideChain` `bcast` operand dying at the chain (ABI-hinted to Xmm0 / V0) MUST NOT be
    //     allocated to Xmm0 on x64-v2/v3 (verified by `verify_alloc` + native parity) or V0 on AArch64!

    // Func 0: `bce_and_add(x: i32) -> i32`:
    //   loop i = 0..4: acc += i32.load((x & 0xffff_fff0) + 16)
    let mut bce_add = Vec::new();
    // locals: 0=x, 1=i, 2=acc
    bce_add.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, // i=0; acc=0
        0x03, 0x40, // loop
        0x20, 2, // acc
        0x20, 0, 0x41, // x, i32.const 0xffff_fff0
    ]);
    leb_i32(&mut bce_add, -16i32);
    bce_add.extend_from_slice(&[
        0x71, 0x41, 16, 0x6a, // (x & 0xffff_fff0) + 16
        0x28, 0x02, 0x00, 0x6a, 0x21, 2, // i32.load; add -> acc
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 4, 0x49, 0x0d, 0, // i+=1; br_if (i <u 4)
        0x0b, 0x20, 2,
    ]);

    // Func 1: `bce_and_mul(x: i32) -> i32`:
    //   loop i = 0..4: acc += i32.load((x & 0x5555_5556) * 3)
    let mut bce_mul = Vec::new();
    bce_mul.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x03, 0x40, 0x20, 2, 0x20, 0, 0x41,
    ]);
    leb_i32(&mut bce_mul, 0x5555_5556i32);
    bce_mul.extend_from_slice(&[
        0x71, 0x41, 3, 0x6c, // (x & 0x5555_5556) * 3
        0x28, 0x02, 0x00, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 4, 0x49, 0x0d, 0,
        0x0b, 0x20, 2,
    ]);

    // Func 2: `select_zero_flags(cond: i32) -> i32`:
    //   a = cond + 100; b = cond + 200;
    //   s1 = select(a, b, cond);        // sets live_flags = IntRI(cond, 0)
    //   s2 = select(a, 0, cond);        // MUST preserve cond != 0!
    //   s3 = select(0, b, cond);        // MUST preserve cond != 0!
    //   return s1 + s2 * 10 + s3 * 100
    let mut sel_body = Vec::new();
    // locals: 0=cond, 1=a, 2=b, 3=s1, 4=s2, 5=s3
    sel_body.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut sel_body, 100);
    sel_body.extend_from_slice(&[0x6a, 0x21, 1, 0x20, 0, 0x41]);
    leb_i32(&mut sel_body, 200);
    sel_body.extend_from_slice(&[
        0x6a, 0x21, 2, // b = cond + 200
        0x20, 1, 0x20, 2, 0x20, 0, 0x1b, 0x21, 3, // s1 = select(a, b, cond)
        0x20, 1, 0x41, 0, 0x20, 0, 0x1b, 0x21, 4, // s2 = select(a, 0, cond)
        0x41, 0, 0x20, 2, 0x20, 0, 0x1b, 0x21, 5, // s3 = select(0, b, cond)
        0x20, 3, 0x20, 4, 0x41, 10, 0x6c, 0x6a, 0x20, 5, 0x41,
    ]);
    leb_i32(&mut sel_body, 100);
    sel_body.extend_from_slice(&[0x6c, 0x6a]);

    // Func 3: `slp_bcast_fixed(dst: i32, a: i32, b: i32, scale: v128) -> i32`:
    //   `scale` is the FIRST v128 param (ABI-hinted to Xmm0 / V0) and dies at the 4x SlpWideChain!
    //   Masking `dst`/`a`/`b` with `0x3ff` sets `non_wrap_bound = 1023`, making all 4 chunks
    //   `checked: true` straight in `bb0` while keeping `dst`/`a`/`b` distinct and `scale` dying!
    let mut slp_bcast_fixed = Vec::new();
    // dst &= 0x3ff; a &= 0x3ff; b &= 0x3ff
    for local_i in 0..3u8 {
        slp_bcast_fixed.extend_from_slice(&[0x20, local_i, 0x41]);
        leb_i32(&mut slp_bcast_fixed, 0x3ff);
        slp_bcast_fixed.extend_from_slice(&[0x71, 0x21, local_i]);
    }
    for &k in &[0u32, 16, 32, 48] {
        slp_bcast_fixed.extend_from_slice(&[0x20, 0]);
        slp_bcast_fixed.extend_from_slice(&[0x20, 1, 0xfd, 0x00, 0x02]);
        leb_u32(&mut slp_bcast_fixed, k);
        slp_bcast_fixed.extend_from_slice(&[0x20, 2, 0xfd, 0x00, 0x02]);
        leb_u32(&mut slp_bcast_fixed, k);
        slp_bcast_fixed.extend_from_slice(&[0xfd, 0xe4, 0x01]); // f32x4.add
        slp_bcast_fixed.extend_from_slice(&[0x20, 3, 0xfd, 0xe4, 0x01]); // + scale (v128 param 0!)
        slp_bcast_fixed.extend_from_slice(&[0xfd, 0x0b, 0x02]);
        leb_u32(&mut slp_bcast_fixed, k);
    }
    slp_bcast_fixed.extend_from_slice(&[0x41, 0]);
    for k in (0..64u32).step_by(4) {
        slp_bcast_fixed.extend_from_slice(&[0x20, 0, 0x28, 0x02]);
        leb_u32(&mut slp_bcast_fixed, k);
        slp_bcast_fixed.push(0x73);
    }

    let mut run_slp_bcast = Vec::new();
    // Initialize a[0..16] = 1.0 + i, b[0..16] = 10.0 + i
    for i in 0..16u32 {
        run_slp_bcast.push(0x41);
        leb_i32(&mut run_slp_bcast, (0x100 + i * 4) as i32);
        run_slp_bcast.push(0x43);
        run_slp_bcast.extend_from_slice(&(1.0f32 + i as f32).to_bits().to_le_bytes());
        run_slp_bcast.extend_from_slice(&[0x38, 0x02, 0x00]);
        run_slp_bcast.push(0x41);
        leb_i32(&mut run_slp_bcast, (0x200 + i * 4) as i32);
        run_slp_bcast.push(0x43);
        run_slp_bcast.extend_from_slice(&(10.0f32 + i as f32).to_bits().to_le_bytes());
        run_slp_bcast.extend_from_slice(&[0x38, 0x02, 0x00]);
    }
    // Two distinct call sites so `slp_bcast_fixed` is NOT single-caller inlined!
    run_slp_bcast.extend_from_slice(&[0x20, 0, 0x04, 0x7f]);
    for &p in &[0x300i32, 0x100, 0x200] {
        run_slp_bcast.push(0x41);
        leb_i32(&mut run_slp_bcast, p);
    }
    run_slp_bcast.push(0x43);
    run_slp_bcast.extend_from_slice(&100.5f32.to_bits().to_le_bytes());
    run_slp_bcast.extend_from_slice(&[0xfd, 0x13, 0x10, 3, 0x05]);
    for &p in &[0x300i32, 0x100, 0x200] {
        run_slp_bcast.push(0x41);
        leb_i32(&mut run_slp_bcast, p);
    }
    run_slp_bcast.push(0x43);
    run_slp_bcast.extend_from_slice(&200.25f32.to_bits().to_le_bytes());
    run_slp_bcast.extend_from_slice(&[0xfd, 0x13, 0x10, 3, 0x0b]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f, 0x7f, 0x7f, 0x7b], &[0x7f])]),
        func_sec(&[0, 0, 0, 1, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("bce_add", 0, 0),
            ("bce_mul", 0, 1),
            ("sel", 0, 2),
            ("bcast", 0, 4),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &bce_add),
            enc_body(&[(2, 0x7f)], &bce_mul),
            enc_body(&[(5, 0x7f)], &sel_body),
            enc_body(&[], &slp_bcast_fixed),
            enc_body(&[], &run_slp_bcast),
        ]),
    ]);

    // Confirm func 3 (`slp_bcast_fixed`) actually lowered to `Op::SlpWideChain`!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let ir_raw = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 3).unwrap();
    let effects = crate::x64::opt::compute_module_effects(
        &(0..5)
            .map(|i| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, i).unwrap())
            .collect::<Vec<_>>(),
        &module,
        None,
    )
    .unwrap();
    let mut ir_opt = ir_raw;
    crate::x64::opt::optimize_func_stage2(&mut ir_opt, &module, &effects, None).unwrap();
    verify_ir(&ir_opt, &module).unwrap();
    assert!(
        ir_opt.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, crate::x64::ir::Op::SlpWideChain { .. }))),
        "expected slp_bcast_fixed to emit Op::SlpWideChain"
    );

    // Compile with `verify: true` on x64-v2, x64-v3, x64-v4 AND AArch64!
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
    let so_v2 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v2,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v3 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v3,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v4 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            isa: isa_v4,
            ..Default::default()
        },
    )
    .unwrap();
    let a64_so = crate::aarch64::compile_wasm_to_aarch64(
        &wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();
    assert!(!a64_so.is_empty());

    // Reference oracle via `wtime-runtime`.
    let cfg = wtime_runtime::Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = wtime_runtime::Engine::new(cfg).unwrap();
    let rt_mod = engine.compile(&wasm).unwrap();
    let mut store = wtime_runtime::Store::new(&engine);
    let inst = wtime_runtime::Linker::new(&engine)
        .instantiate(&mut store, &rt_mod)
        .unwrap();
    let calls: [(&str, u32); 6] = [
        ("bce_add", 0x1000_0000),
        ("bce_mul", 0x0001_0000),
        ("sel", 0),
        ("sel", 7),
        ("bcast", 0),
        ("bcast", 1),
    ];
    let mut expected: Vec<Result<u32, u8>> = Vec::new();
    for &(name, arg) in &calls {
        let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
            panic!()
        };
        match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
            Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                wtime_runtime::Value::I32(v) => expected.push(Ok(v as u32)),
                other => panic!("{other:?}"),
            },
            Err(e) if e.trap_code == Some(wtime_types::TrapCode::MemoryOutOfBounds) => {
                expected.push(Err(2));
            }
            other => panic!("{name}({arg:#x}) -> {other:?}"),
        }
    }
    assert_eq!(expected[0], Err(2), "bce_add(0x1000_0000) must trap OOB");
    assert_eq!(expected[1], Err(2), "bce_mul(0x0001_0000) must trap OOB");
    assert_eq!(expected[2], Ok(200 + 200 * 100));
    assert_eq!(expected[3], Ok(107 + 107 * 10));

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-audit-regressions");
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
        }
        for (name, bytes, req_avx2, req_avx512) in [
            ("v2.so", &so_v2, false, false),
            ("v3.so", &so_v3, true, false),
            ("v4.so", &so_v4, true, true),
        ] {
            if req_avx512
                && !(std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx512vl")
                    && std::arch::is_x86_feature_detected!("avx512bw")
                    && std::arch::is_x86_feature_detected!("avx512dq"))
            {
                continue;
            }
            if req_avx2
                && !(std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma"))
            {
                continue;
            }
            let p = root.0.join(name);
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
            assert!(out.status.success(), "{name} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"), "{name}: {stdout}");
            for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                let line = lines.next().expect("missing CALL line");
                let parts: Vec<&str> = line.split_whitespace().collect();
                assert_eq!(parts[0], "CALL", "{name} #{idx}: {line}");
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{name} {cname}({arg:#x}) mismatch"
                    ),
                    Err(et) => {
                        assert_ne!(rc, 0, "{name} {cname}({arg:#x}) must trap");
                        assert_eq!(trap, et, "{name} {cname}({arg:#x}) wrong trap");
                    }
                }
            }
        }
    }
}

#[test]
fn x64_hill2_relational_bce_inclusive_dyn_bce_and_unroll_4x() {
    // Exercises all three Hill 2 Stage 2 optimizer passes:
    //  1) Dominating relational LtU/LeU predicate propagation & comparison folding (`rel_fold`)
    //  2) Inclusive `<=u` dynamic counted-loop BCE (`inc_dyn_bce`) with `u32::MAX` wrap safety
    //  3) 4x counted loop unrolling (`unroll_const_inc`, `unroll_const_dec`, `unroll_dyn`, `unroll_dyn_signed`)
    // plus `--spectre-mitigations` gating and AArch64 cross-compile cleanly.

    // 0: rel_fold(arg: i32) -> i32
    //    i = arg & 0xffff, lim = arg >>u 16.
    //    if i <u lim { if (i <=u lim) && !(lim <=u i) { load(i*4) + 1 } else { 999 } } else { -1 }
    let f_rel_fold: Vec<u8> = vec![
        0x20, 0, 0x41, 0xff, 0xff, 0x03, 0x71, 0x21, 1, // local 1 = i = arg & 0xffff
        0x20, 0, 0x41, 16, 0x76, 0x21, 2, // local 2 = lim = arg >>u 16
        0x20, 1, 0x20, 2, 0x49, // i <u lim
        0x04, 0x7f, // if (result i32)
        0x20, 1, 0x20, 2, 0x4d, // i <=u lim (dominated -> folds to 1!)
        0x04, 0x7f, // if (result i32)
        0x20, 2, 0x20, 1, 0x4d, // lim <=u i (dominated -> folds to 0!)
        0x04, 0x7f, // if (result i32)
        0x41, 0xe7, 0x07, // 999
        0x05, // else
        0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x41, 1, 0x6a, // load(i*4) + 1
        0x0b, // end
        0x05, // else
        0x41, 0xe7, 0x07, // 999
        0x0b, // end
        0x05, // else
        0x41, 0x7f, // -1
        0x0b, // end
    ];

    // 1: inc_dyn_bce(n: i32) -> i32
    //    i = 0; sum = 0; loop { sum += load(i*4); if i == n { break }; i += 1; br_if(i <=u n) }
    //    Simpler canonical inclusive header:
    //    block { loop { br_if 1 (i >u n); sum += load(i*4); i += 1; br 0 } }
    let f_inc_dyn_bce: Vec<u8> = vec![
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 1, 0x20, 0, 0x4b, // i >u n  (negated i <=u n!)
        0x0d, 1, // br_if 1
        0x20, 2, // sum
        0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x6a, 0x21, 2, // sum += ...
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0,    // br 0
        0x0b, // end loop
        0x0b, // end block
        0x20, 2, // return sum
    ];

    // 2: unroll_const_inc(seed: i32) -> i32  (exact 16 iters, 16 % 4 == 0, inc by 1)
    let f_unroll_const_inc: Vec<u8> = vec![
        0x20, 0, 0x21, 2, // acc = seed
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 1, 0x41, 16, 0x4f, // i >=u 16
        0x0d, 1, // br_if 1
        0x20, 2, 0x41, 3, 0x6c, // acc * 3
        0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x6a, // +
        0x20, 1, 0x6a, // + i
        0x21, 2, // acc = ...
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0,    // br 0
        0x0b, // end loop
        0x0b, // end block
        0x20, 2, 0x20, 1, 0x6a, // return acc + i (tests escaping IV!)
    ];

    // 3: unroll_const_dec(seed: i32) -> i32  (exact 12 iters, 12 % 4 == 0, dec by 1)
    let f_unroll_const_dec: Vec<u8> = vec![
        0x41, 12, 0x21, 1, // i = 12
        0x20, 0, 0x21, 2, // acc = seed
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 1, 0x45, // i == 0
        0x0d, 1, // br_if 1
        0x20, 1, 0x41, 1, 0x6b, 0x22, 1, // i = i - 1 (tee)
        0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x20, 2, 0x41, 5, 0x6c, 0x6a, 0x21, 2, // acc = acc * 5 + load(i*4)
        0x0c, 0,    // br 0
        0x0b, // end loop
        0x0b, // end block
        0x20, 2, 0x20, 1, 0x6a, // return acc + i
    ];

    // 4: unroll_dyn(n: i32) -> i32  (dynamic unsigned limit `i <u n`, Sub-case 2 4x + rem!)
    let f_unroll_dyn: Vec<u8> = vec![
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 1, 0x20, 0, 0x4f, // i >=u n
        0x0d, 1, // br_if 1
        0x20, 2, 0x41, 5, 0x6c, // acc * 5
        0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x6a, 0x20, 1, 0x6a, 0x21, 2, // acc = acc*5 + load(i*4) + i
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0,    // br 0
        0x0b, // end loop
        0x0b, // end block
        0x20, 2, 0x20, 1, 0x73, // return acc ^ i
    ];

    // 5: unroll_dyn_signed(n: i32) -> i32  (dynamic signed limit `i <s n`)
    let f_unroll_dyn_signed: Vec<u8> = vec![
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 1, 0x20, 0, 0x4e, // i >=s n
        0x0d, 1, // br_if 1
        0x20, 2, 0x41, 7, 0x6c, // acc * 7
        0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x6a, 0x21, 2, // acc = acc*7 + load(i*4)
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0,    // br 0
        0x0b, // end loop
        0x0b, // end block
        0x20, 2,
    ];

    // 6: unroll_const_swap(x: i32) -> i32 (T=8 cyclic swap [a, b] -> [b, a] escaping to exit!)
    // Locals: 0=x, 1=a, 2=b, 3=i, 4=acc, 5=tmp
    let f_unroll_const_swap: Vec<u8> = vec![
        0x20, 0, 0x21, 1, // a = x
        0x20, 0, 0x41, 37, 0x73, 0x21, 2, // b = x ^ 37
        0x03, 0x40, // loop
        0x20, 4, 0x41, 3, 0x6c, // acc * 3
        0x20, 1, 0x6a, // + a
        0x20, 3, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x6a, // + load(i*4)
        0x21, 4, // acc = ...
        0x20, 1, 0x21, 5, // tmp = a
        0x20, 2, 0x21, 1, // a = b
        0x20, 5, 0x21, 2, // b = tmp
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, // i += 1
        0x41, 8, 0x49, // i <u 8
        0x0d, 0,    // br_if 0
        0x0b, // end loop
        0x20, 1, 0x41, 7, 0x6c, // a * 7
        0x20, 2, 0x41, 13, 0x6c, 0x73, // ^ (b * 13)
        0x20, 4, 0x73, // ^ acc
    ];

    // 7: unroll_const_shift(x: i32) -> i32 (T=8 4-stage shift register [a,b,c,d] -> [new,a,b,c]
    // with `tmp = d` escaping directly to exit; regresses parallel vs transitive subst!)
    // Locals: 0=x, 1=a, 2=b, 3=c, 4=d, 5=i, 6=tmp
    let f_unroll_const_shift: Vec<u8> = vec![
        0x20, 0, 0x21, 1, // a = x
        0x20, 0, 0x41, 1, 0x6a, 0x21, 2, // b = x + 1
        0x20, 0, 0x41, 2, 0x6a, 0x21, 3, // c = x + 2
        0x20, 0, 0x41, 3, 0x6a, 0x21, 4, // d = x + 3
        0x03, 0x40, // loop
        0x20, 4, 0x21, 6, // tmp = d (captures hdr.param[d] for exit!)
        0x20, 3, 0x21, 4, // d = c
        0x20, 2, 0x21, 3, // c = b
        0x20, 1, 0x21, 2, // b = a
        0x20, 5, 0x41, 2, 0x74, 0x28, 0x02, 0x00, // load(i*4)
        0x20, 6, 0x41, 3, 0x6c, 0x73, // ^ (tmp * 3)
        0x21, 1, // a = ...
        0x20, 5, 0x41, 1, 0x6a, 0x22, 5, // i += 1
        0x41, 8, 0x49, // i <u 8
        0x0d, 0,    // br_if 0
        0x0b, // end loop
        0x20, 1, 0x41, 3, 0x6c, // a * 3
        0x20, 2, 0x41, 5, 0x6c, 0x73, // ^ (b * 5)
        0x20, 3, 0x41, 7, 0x6c, 0x73, // ^ (c * 7)
        0x20, 4, 0x41, 11, 0x6c, 0x73, // ^ (d * 11)
        0x20, 6, 0x41, 17, 0x6c, 0x73, // ^ (tmp * 17)
    ];

    // Seed first 256 i32 words (1024 bytes) with non-trivial values via active data segment.
    let mut seed_bytes = Vec::with_capacity(1024);
    for k in 0u32..256 {
        seed_bytes.extend_from_slice(&(k.wrapping_mul(2654435761) ^ 0x1357_9bdf).to_le_bytes());
    }
    let mut data_sec = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed_bytes.len() as u32);
    data_sec.extend_from_slice(&seed_bytes);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0, 0]),
        section(5, &[1, 0x00, 1]), // 1 page (65,536 B = 16,384 i32s)
        export_sec(&[
            ("rel_fold", 0, 0),
            ("inc_dyn_bce", 0, 1),
            ("unroll_const_inc", 0, 2),
            ("unroll_const_dec", 0, 3),
            ("unroll_dyn", 0, 4),
            ("unroll_dyn_signed", 0, 5),
            ("unroll_const_swap", 0, 6),
            ("unroll_const_shift", 0, 7),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &f_rel_fold),
            enc_body(&[(2, 0x7f)], &f_inc_dyn_bce),
            enc_body(&[(2, 0x7f)], &f_unroll_const_inc),
            enc_body(&[(2, 0x7f)], &f_unroll_const_dec),
            enc_body(&[(2, 0x7f)], &f_unroll_dyn),
            enc_body(&[(2, 0x7f)], &f_unroll_dyn_signed),
            enc_body(&[(5, 0x7f)], &f_unroll_const_swap),
            enc_body(&[(6, 0x7f)], &f_unroll_const_shift),
        ]),
        section(11, &data_sec),
    ]);

    // Check IR-level optimization properties directly:
    //  - `rel_fold` folds both dominated comparisons (leaving zero I32Cmp/CmpBranch for `999`!).
    //  - `unroll_const_inc`, `unroll_const_dec`, `unroll_const_swap`, and `unroll_const_shift` unroll 4x.
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .expect("valid");
    let xmod = admit_x64_module(validated.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..8)
        .map(|bi| lower_wasm_to_ir(validated.decoded(), &xmod, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &xmod, None).unwrap();
    let mut scratch = crate::x64::opt::Stage2Scratch::default();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2_with_options(
            ir,
            &xmod,
            &eff,
            false,
            None,
            &mut scratch,
        )
        .unwrap();
        verify_ir(ir, &xmod).unwrap();
    }
    let has_999 = irs[0].blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|ins| matches!(ins.op, Op::ConstI32(999)))
    });
    assert!(
        !has_999,
        "dominating LtU must fold both dominated LeU branches in rel_fold (eliminating 999)"
    );
    let const_inc_loads: usize = irs[2]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|ins| matches!(ins.op, Op::Load { .. } | Op::LoadScaled { .. }))
        .count();
    assert!(
        const_inc_loads >= 4,
        "unroll_const_inc (T=16) must unroll 4x (got {const_inc_loads} loads)"
    );
    let const_dec_loads: usize = irs[3]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|ins| matches!(ins.op, Op::Load { .. } | Op::LoadScaled { .. }))
        .count();
    assert!(
        const_dec_loads >= 4,
        "unroll_const_dec (T=12) must unroll 4x (got {const_dec_loads} loads)"
    );
    let const_swap_loads: usize = irs[6]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|ins| matches!(ins.op, Op::Load { .. } | Op::LoadScaled { .. }))
        .count();
    assert!(
        const_swap_loads >= 4,
        "unroll_const_swap (T=8) must unroll 4x (got {const_swap_loads} loads)"
    );
    let const_shift_loads: usize = irs[7]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|ins| matches!(ins.op, Op::Load { .. } | Op::LoadScaled { .. }))
        .count();
    assert!(
        const_shift_loads >= 4,
        "unroll_const_shift (T=8) must unroll 4x (got {const_shift_loads} loads)"
    );

    // Compile for x64-v2, x64-v3, x64-v4, Spectre-mitigated x64, and AArch64!
    let so_v2 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v3 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_v4 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: true,
            },
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_spectre = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            spectre_mitigations: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _a64 = crate::aarch64::compile_wasm_to_aarch64(&wasm, &Default::default()).unwrap();

    let calls: Vec<(&str, u32)> = vec![
        ("rel_fold", (10u32 << 16) | 3),
        ("rel_fold", (3u32 << 16) | 3),
        ("rel_fold", (3u32 << 16) | 10),
        ("inc_dyn_bce", 0),
        ("inc_dyn_bce", 1),
        ("inc_dyn_bce", 7),
        ("inc_dyn_bce", 15),
        ("inc_dyn_bce", 16383),       // exact last valid word in 64 KiB
        ("inc_dyn_bce", 16384),       // MUST trap OOB!
        ("inc_dyn_bce", 0xffff_ffff), // u32::MAX wrap boundary -> MUST trap OOB!
        ("unroll_const_inc", 0),
        ("unroll_const_inc", 42),
        ("unroll_const_dec", 0),
        ("unroll_const_dec", 17),
        ("unroll_dyn", 0),
        ("unroll_dyn", 1),
        ("unroll_dyn", 2),
        ("unroll_dyn", 3),
        ("unroll_dyn", 4),
        ("unroll_dyn", 5),
        ("unroll_dyn", 7),
        ("unroll_dyn", 8),
        ("unroll_dyn", 9),
        ("unroll_dyn", 15),
        ("unroll_dyn", 16),
        ("unroll_dyn", 17),
        ("unroll_dyn", 100),
        ("unroll_dyn", 16384),       // exact full page
        ("unroll_dyn", 16385),       // OOB on remainder iter 16384!
        ("unroll_dyn", 0xffff_ffff), // u32::MAX wrap cap -> OOB!
        ("unroll_dyn_signed", (-1i32) as u32),
        ("unroll_dyn_signed", 0),
        ("unroll_dyn_signed", 1),
        ("unroll_dyn_signed", 3),
        ("unroll_dyn_signed", 4),
        ("unroll_dyn_signed", 5),
        ("unroll_dyn_signed", 8),
        ("unroll_dyn_signed", 9),
        ("unroll_dyn_signed", i32::MIN as u32),
        ("unroll_dyn_signed", i32::MAX as u32), // OOB!
        ("unroll_const_swap", 0),
        ("unroll_const_swap", 0x1234_5678),
        ("unroll_const_swap", 0xffff_fffe),
        ("unroll_const_shift", 0),
        ("unroll_const_shift", 19),
        ("unroll_const_shift", 0xdead_beef),
    ];

    let cfg = wtime_runtime::Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = wtime_runtime::Engine::new(cfg).unwrap();
    let rt_mod = engine.compile(&wasm).unwrap();
    let mut store = wtime_runtime::Store::new(&engine);
    let inst = wtime_runtime::Linker::new(&engine)
        .instantiate(&mut store, &rt_mod)
        .unwrap();
    let mut expected: Vec<Result<u32, u8>> = Vec::with_capacity(calls.len());
    for &(name, arg) in &calls {
        let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
            panic!()
        };
        match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
            Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                wtime_runtime::Value::I32(v) => expected.push(Ok(v as u32)),
                other => panic!("{other:?}"),
            },
            Err(e) if e.trap_code == Some(wtime_types::TrapCode::MemoryOutOfBounds) => {
                expected.push(Err(2));
            }
            other => panic!("{name}({arg:#x}) -> {other:?}"),
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, so_spectre, expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-hill2-opt");
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
        }
        for (name, bytes, req_avx2, req_avx512) in [
            ("v2.so", &so_v2, false, false),
            ("v3.so", &so_v3, true, false),
            ("v4.so", &so_v4, true, true),
            ("spectre.so", &so_spectre, false, false),
        ] {
            if req_avx512
                && !(std::arch::is_x86_feature_detected!("avx512f")
                    && std::arch::is_x86_feature_detected!("avx512vl")
                    && std::arch::is_x86_feature_detected!("avx512bw")
                    && std::arch::is_x86_feature_detected!("avx512dq"))
            {
                continue;
            }
            if req_avx2
                && !(std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma"))
            {
                continue;
            }
            let p = root.0.join(name);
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
            assert!(out.status.success(), "{name} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"), "{name}: {stdout}");
            for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                let line = lines.next().expect("missing CALL line");
                let parts: Vec<&str> = line.split_whitespace().collect();
                assert_eq!(parts[0], "CALL", "{name} #{idx}: {line}");
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{name} {cname}({arg:#x}) mismatch"
                    ),
                    Err(et) => {
                        assert_ne!(rc, 0, "{name} {cname}({arg:#x}) must trap");
                        assert_eq!(trap, et, "{name} {cname}({arg:#x}) wrong trap");
                    }
                }
            }
        }
    }
}

use super::*;

#[test]
fn x64_regalloc_live_range_splitting_and_address_remat() {
    // 1. Live-range splitting around a call-free inner loop whose live-in parameters cross calls
    //    both before and after the loop.
    // f0(k): recursive sum 1..=k (never inlined).
    let f0_body = vec![
        0x20, 0, 0x41, 0, 0x4c, // local 0 <= 0
        0x04, 0x7f, 0x41, 0,    // if -> 0
        0x05, // else -> k + f0(k - 1)
        0x20, 0, 0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x6a, 0x0b,
    ];
    // f1(n: i32) -> i32:
    //   a = n + 1; b = n + 2; c = n ^ 3; d = n + 4; e = n * 3; f = n + 6;
    //   acc = f0(3)
    //   for i in 0..n { acc = acc ^ ((a + i) * b + c * d + e - f) }
    //   acc + f0(a) + a + b + c + d + e + f
    let f1_body = vec![
        // locals 1..=6 = a..=f derived from n (local 0)
        0x20, 0, 0x41, 1, 0x6a, 0x21, 1, // a = n + 1
        0x20, 0, 0x41, 2, 0x6a, 0x21, 2, // b = n + 2
        0x20, 0, 0x41, 3, 0x73, 0x21, 3, // c = n ^ 3
        0x20, 0, 0x41, 4, 0x6a, 0x21, 4, // d = n + 4
        0x20, 0, 0x41, 3, 0x6c, 0x21, 5, // e = n * 3
        0x20, 0, 0x41, 6, 0x6a, 0x21, 6, // f = n + 6
        // local 7 = acc = f0(3)
        0x41, 3, 0x10, 0, 0x21, 7, // local 8 = i = 0
        0x41, 0, 0x21, 8, // loop
        0x03, 0x40, // acc ^= (a + i) * b + c * d + e - f
        0x20, 7, 0x20, 1, 0x20, 8, 0x6a, 0x20, 2, 0x6c, 0x20, 3, 0x20, 4, 0x6c, 0x6a, 0x20, 5,
        0x6a, 0x20, 6, 0x6b, 0x73, 0x21, 7, // i += 1; br_if 0 (i < n)
        0x20, 8, 0x41, 1, 0x6a, 0x22, 8, 0x20, 0, 0x49, 0x0d, 0, 0x0b,
        // return acc + f0(a) + a + b + c + d + e + f
        0x20, 7, 0x20, 1, 0x10, 0, 0x6a, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a,
        0x20, 5, 0x6a, 0x20, 6, 0x6a,
    ];
    let split_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[enc_body(&[], &f0_body), enc_body(&[(8, 0x7f)], &f1_body)]),
    ]);
    let val_split = wtime_validate::validate(
        &split_wasm,
        &x64_validate_features(),
        &x64_validate_limits(),
    )
    .unwrap();
    let mod_split = admit_x64_module(val_split.decoded()).unwrap();
    let ir0_split = crate::x64::ir::lower_wasm_to_ir(val_split.decoded(), &mod_split, 0).unwrap();
    let mut ir_split =
        crate::x64::ir::lower_wasm_to_ir(val_split.decoded(), &mod_split, 1).unwrap();
    let eff_split =
        crate::x64::opt::compute_module_effects(&[ir0_split, ir_split.clone()], &mod_split, None)
            .unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir_split, &mod_split, &eff_split, None).unwrap();
    verify_ir(&ir_split, &mod_split).unwrap();
    let loop_copies: Vec<_> = ir_split
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::Copy(_)))
        .filter_map(|i| i.res)
        .collect();
    let feeds_exit_call = ir_split.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(i.op, Op::Call { args, .. } if ir_split.pool_slice(args).iter().any(|arg| loop_copies.contains(arg)))
    });
    assert!(feeds_exit_call, "expected the loop copy to feed f0(a)");
    let alloc_split = crate::x64::regalloc::allocate(&ir_split).unwrap();
    verify_alloc(&ir_split, &alloc_split).unwrap();

    // 2. Address rematerialization (`Loc::RematAddr` / `A64Loc::RematAddr`) under GP pressure:
    //    compute 24 distinct `base + k*4` values, mix them via non-foldable shifts/xors so Stage 2
    //    keeps all 24 `I32BinImm(Add, base, k*4)` live simultaneously, and keep `base` live to the
    //    very end so `base` covers every `p_k` live range!
    let mut remat_body = Vec::new();
    // locals 1..=24 = base + k*2 (2..=48 fits in 1-byte signed LEB128)
    for k in 1u8..=24 {
        remat_body.extend_from_slice(&[0x20, 0, 0x41, k * 2, 0x6a, 0x21, k]);
    }
    // Use all 24 in reverse order (so all 24 overlap simultaneously!), then again in forward order,
    // and finally add `base` at the very end so `base`'s live range covers all 24 intervals.
    remat_body.extend_from_slice(&[0x41, 0]); // acc = 0
    for k in (1u8..=24).rev() {
        remat_body.extend_from_slice(&[0x20, k, 0x41, 1, 0x76, 0x73]); // acc ^= (p_k >>u 1)
    }
    for k in 1u8..=24 {
        remat_body.extend_from_slice(&[0x20, k, 0x6a]); // acc += p_k
    }
    remat_body.extend_from_slice(&[0x20, 0, 0x6a]); // acc += base (keeps base live to the end!)
    let remat_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[(24, 0x7f)], &remat_body)]),
    ]);
    let val_remat = wtime_validate::validate(
        &remat_wasm,
        &x64_validate_features(),
        &x64_validate_limits(),
    )
    .unwrap();
    let mod_remat = admit_x64_module(val_remat.decoded()).unwrap();
    let mut ir_remat =
        crate::x64::ir::lower_wasm_to_ir(val_remat.decoded(), &mod_remat, 0).unwrap();
    let eff_remat =
        crate::x64::opt::compute_module_effects(&[ir_remat.clone()], &mod_remat, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir_remat, &mod_remat, &eff_remat, None).unwrap();
    verify_ir(&ir_remat, &mod_remat).unwrap();
    let alloc_x64 = crate::x64::regalloc::allocate(&ir_remat).unwrap();
    verify_alloc(&ir_remat, &alloc_x64).unwrap();
    let x64_remat_addrs = alloc_x64
        .locs
        .iter()
        .filter(|l| matches!(l, crate::x64::regalloc::Loc::RematAddr { .. }))
        .count();
    assert!(
        x64_remat_addrs >= 1,
        "expected x64 regalloc to assign Loc::RematAddr under high GP pressure"
    );
    let alloc_a64 = crate::aarch64::regalloc::allocate(&ir_remat, None).unwrap();
    let a64_remat_addrs = alloc_a64
        .locs
        .iter()
        .filter(|l| matches!(l, crate::aarch64::regalloc::A64Loc::RematAddr { .. }))
        .count();
    assert!(
        a64_remat_addrs >= 1,
        "expected aarch64 regalloc to assign A64Loc::RematAddr under high GP pressure"
    );

    // Compile both modules with verify=true for x64 and AArch64, and execute natively on x86_64!
    let split_so = compile_wasm_to_x64_so(
        &split_wasm,
        &X64CompileOptions {
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let remat_so = compile_wasm_to_x64_so(
        &remat_wasm,
        &X64CompileOptions {
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _a64_split = crate::aarch64::compile_wasm_to_aarch64(
        &split_wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();
    let _a64_remat = crate::aarch64::compile_wasm_to_aarch64(
        &remat_wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (&split_so, &remat_so);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-regalloc-m3");
        // Expected split_wasm result for n = 0xa (10):
        let n = 10i32;
        let (a, b, c, d, e, f) = (n + 1, n + 2, n ^ 3, n + 4, n * 3, n + 6);
        let mut expected_split: i32 = 6; // f0(3) = 6
        for i in 0..n {
            let term = (a + i) * b + c * d + e - f;
            expected_split ^= term;
        }
        expected_split += a * (a + 1) / 2 + a + b + c + d + e + f;
        let sp_path = root.0.join("split.so");
        std::fs::write(&sp_path, split_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&sp_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run a\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!("NEW_OK\nCALL 0 {:016x} 0 0\n", expected_split as u32)
        );

        // Expected remat_wasm result for base = 0x100 (256):
        let base: u32 = 256;
        let mut expected_remat: u32 = 0;
        for k in (1u32..=24).rev() {
            expected_remat ^= base.wrapping_add(k * 2) >> 1;
        }
        for k in 1u32..=24 {
            expected_remat = expected_remat.wrapping_add(base.wrapping_add(k * 2));
        }
        expected_remat = expected_remat.wrapping_add(base);
        let rm_path = root.0.join("remat.so");
        std::fs::write(&rm_path, remat_so).unwrap();
        let mut child2 = Command::new(driver)
            .arg(&rm_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child2
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 100\n")
            .unwrap();
        let out2 = child2.wait_with_output().unwrap();
        assert!(out2.status.success());
        assert_eq!(
            std::str::from_utf8(&out2.stdout).unwrap(),
            format!("NEW_OK\nCALL 0 {expected_remat:016x} 0 0\n")
        );
    }
}

#[test]
fn x64_xmm16_31_evex_zero_spill_disasm_and_native_parity() {
    use crate::x64::asm::{Asm, Gp, Mem, RelocTarget, Xmm};
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // 1. Exhaustive EVEX 5-bit `Xmm16..Xmm31` encoding verification via GNU `objdump` (x86-64 only).
    {
        let mut a = Asm::new();
        a.use_vex = true;
        let loff = a.add_local_rodata(16, &[0u8; 16]);
        let rip = RelocTarget::LocalRodata(loff);
        a.vmovaps_rr(Xmm::Xmm16, Xmm::Xmm31);
        a.vmovdqu_xm(Xmm::Xmm17, Mem::base_disp(Gp::Rsp, 32));
        a.vmovdqu_mx(Mem::base_disp(Gp::Rsp, 48), Xmm::Xmm18);
        a.vmovss_xm(Xmm::Xmm19, Mem::base_disp(Gp::Rsp, 8));
        a.vmovsd_xm(Xmm::Xmm20, Mem::base_disp(Gp::Rsp, 16));
        a.vmovdqu_rip(Xmm::Xmm21, rip);
        a.vaddps_xxx(Xmm::Xmm22, Xmm::Xmm23, Xmm::Xmm24);
        a.vmulpd_xxx(Xmm::Xmm25, Xmm::Xmm26, Xmm::Xmm27);
        a.vfmadd231ps(Xmm::Xmm28, Xmm::Xmm29, Xmm::Xmm30);
        a.vfnmadd213pd(Xmm::Xmm31, Xmm::Xmm16, Xmm::Xmm17);
        a.vfmadd213ps_xxm(Xmm::Xmm18, Xmm::Xmm19, Mem::base_disp(Gp::Rsp, 64));
        a.vpaddb_xxx(Xmm::Xmm20, Xmm::Xmm21, Xmm::Xmm22);
        a.vpaddd_xxx(Xmm::Xmm23, Xmm::Xmm24, Xmm::Xmm25);
        a.vpaddq_xxx(Xmm::Xmm26, Xmm::Xmm27, Xmm::Xmm28);
        a.vpand_xxx(Xmm::Xmm29, Xmm::Xmm30, Xmm::Xmm31);
        a.vpor_xxx(Xmm::Xmm16, Xmm::Xmm17, Xmm::Xmm18);
        a.vpxor_xxx(Xmm::Xmm19, Xmm::Xmm20, Xmm::Xmm21);
        a.vpshufd(Xmm::Xmm22, Xmm::Xmm23, 0xe4);
        a.vpshufb_xxx(Xmm::Xmm24, Xmm::Xmm25, Xmm::Xmm26);
        a.vunpcklps_xxx(Xmm::Xmm27, Xmm::Xmm28, Xmm::Xmm29);
        a.vunpckhpd_xxx(Xmm::Xmm30, Xmm::Xmm31, Xmm::Xmm16);
        a.vpalignr_xxxi(Xmm::Xmm17, Xmm::Xmm18, Xmm::Xmm19, 4);
        a.vbroadcastss_xm(Xmm::Xmm20, Mem::base_disp(Gp::Rax, 12));
        a.vpbroadcastb_xm(Xmm::Xmm21, Mem::base_disp(Gp::Rax, 3));
        a.vpbroadcastw_xm(Xmm::Xmm22, Mem::base_disp(Gp::Rax, 6));
        a.vpbroadcastd_xm(Xmm::Xmm23, Mem::base_disp(Gp::Rax, 12));
        a.vpbroadcastq_xx(Xmm::Xmm24, Xmm::Xmm25);
        a.vmovddup_xm(Xmm::Xmm26, Mem::base_disp(Gp::Rax, 24));
        a.vpmovsxbw_xm(Xmm::Xmm27, Mem::base_disp(Gp::Rax, 16));
        a.vpsllw_xxi(Xmm::Xmm28, Xmm::Xmm29, 3);
        a.vpslld_xxi(Xmm::Xmm30, Xmm::Xmm31, 5);
        a.vpsrlq_xxi(Xmm::Xmm16, Xmm::Xmm17, 7);
        a.vpsrldq_xxi(Xmm::Xmm18, Xmm::Xmm19, 8);
        a.vmovd_xr(Xmm::Xmm20, Gp::Rax);
        a.vmovq_rx(Gp::Rcx, Xmm::Xmm21);
        a.vpinsrb(Xmm::Xmm22, Xmm::Xmm23, Gp::Rdx, 3);
        a.vpinsrw(Xmm::Xmm24, Xmm::Xmm25, Gp::Rdx, 2);
        a.vpinsrd(Xmm::Xmm26, Xmm::Xmm27, Gp::Rdx, 1);
        a.vpinsrq(Xmm::Xmm28, Xmm::Xmm29, Gp::Rdx, 1);
        a.vpextrb(Gp::Rax, Xmm::Xmm30, 5);
        a.vpextrw(Gp::Rax, Xmm::Xmm31, 4);
        a.vpextrd(Gp::Rax, Xmm::Xmm16, 2);
        a.vpextrq(Gp::Rax, Xmm::Xmm17, 1);
        a.ucomiss(Xmm::Xmm18, Xmm::Xmm19);
        a.ucomisd(Xmm::Xmm20, Xmm::Xmm21);
        a.addss(Xmm::Xmm22, Xmm::Xmm23);
        a.mulsd(Xmm::Xmm24, Xmm::Xmm25);
        a.cvtss2sd(Xmm::Xmm26, Xmm::Xmm27);
        a.cvtsd2ss(Xmm::Xmm28, Xmm::Xmm29);
        a.cvtsi2ss(true, Xmm::Xmm30, Gp::Rax);
        a.cvtsi2sd(false, Xmm::Xmm31, Gp::Rcx);
        a.cvttss2si(true, Gp::Rax, Xmm::Xmm16);
        a.cvttsd2si(false, Gp::Rcx, Xmm::Xmm17);
        a.vpternlogd_xxx(Xmm::Xmm18, Xmm::Xmm19, Xmm::Xmm20, 0xe4);
        a.vcvtudq2ps_xx(Xmm::Xmm21, Xmm::Xmm22);
        a.xmm_rip_op(None, 0x54, Xmm::Xmm23, rip);
        a.xmm_rip_op(Some(0x66), 0x57, Xmm::Xmm24, rip);

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Ok(status) = std::process::Command::new("objdump")
            .arg("--version")
            .output()
            && status.status.success()
        {
            let root = crate::build::create_fresh_test_root("wtime-aot-xmm16-31-disasm");
            let bin = root.0.join("evex_high.bin");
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
            assert!(
                !text.contains("(bad)") && !text.contains(".byte"),
                "EVEX Xmm16..31 disassembly had undecoded bytes:\n{text}"
            );
            for needle in [
                "vmovaps xmm16,xmm31",
                "vmovdqu32 xmm17,XMMWORD PTR [rsp+0x20]",
                "vmovdqu32 XMMWORD PTR [rsp+0x30],xmm18",
                "vmovss xmm19,DWORD PTR [rsp+0x8]",
                "vmovsd xmm20,QWORD PTR [rsp+0x10]",
                "vaddps xmm22,xmm23,xmm24",
                "vmulpd xmm25,xmm26,xmm27",
                "vfmadd231ps xmm28,xmm29,xmm30",
                "vfnmadd213pd xmm31,xmm16,xmm17",
                "vfmadd213ps xmm18,xmm19,XMMWORD PTR [rsp+0x40]",
                "vpaddb xmm20,xmm21,xmm22",
                "vpaddd xmm23,xmm24,xmm25",
                "vpaddq xmm26,xmm27,xmm28",
                "vpandd xmm29,xmm30,xmm31",
                "vpshufd xmm22,xmm23,0xe4",
                "vpshufb xmm24,xmm25,xmm26",
                "vunpcklps xmm27,xmm28,xmm29",
                "vunpckhpd xmm30,xmm31,xmm16",
                "vpalignr xmm17,xmm18,xmm19,0x4",
                "vbroadcastss xmm20,DWORD PTR [rax+0xc]",
                "vpbroadcastb xmm21,BYTE PTR [rax+0x3]",
                "vpbroadcastw xmm22,WORD PTR [rax+0x6]",
                "vpbroadcastd xmm23,DWORD PTR [rax+0xc]",
                "vpbroadcastq xmm24,xmm25",
                "vmovddup xmm26,QWORD PTR [rax+0x18]",
                "vpmovsxbw xmm27,QWORD PTR [rax+0x10]",
                "vpsllw xmm28,xmm29,0x3",
                "vpslld xmm30,xmm31,0x5",
                "vpsrlq xmm16,xmm17,0x7",
                "vpsrldq xmm18,xmm19,0x8",
                "vpinsrb xmm22,xmm23,edx,0x3",
                "vpextrw eax,xmm31,0x4",
                "vucomiss xmm18,xmm19",
                "vucomisd xmm20,xmm21",
                "vpternlogd xmm18,xmm19,xmm20,0xe4",
                "vcvtudq2ps xmm21,xmm22",
                "vandps xmm23,xmm23",
                "vxorpd xmm24,xmm24",
            ] {
                assert!(
                    text.contains(needle),
                    "expected `{needle}` in EVEX Xmm16..31 disassembly:\n{text}"
                );
            }
        }
    }

    // 2. Wasm function keeping 20 live `v128` accumulators in a counted loop (mixing EVEX-native
    //    `f32x4.add`/`mul`/`relaxed_madd`/`v128.not`/`bitselect`/`i8x16.shuffle` AND non-EVEX
    //    `f32x4.le`/`f32x4.ceil`/`i32x4.bitmask`): must allocate `Xmm16..Xmm31` with ZERO vector spills
    //    on `x64-v4` and match `x64-v2`, `x64-v3`, and exact Rust semantics!
    // Locals: 0=n(i32), 1=i(i32), 2..22=v0..v19(v128), 22=step(v128)
    let mut body = Vec::new();
    // Initialize v[k] = f32x4.splat(f32(k + 1) * 0.25) and step = f32x4.splat(0.125)
    for k in 0u32..20 {
        let f = ((k + 1) as f32) * 0.25;
        body.push(0x43);
        body.extend_from_slice(&f.to_bits().to_le_bytes());
        body.extend_from_slice(&[0xfd, 0x13]); // f32x4.splat
        body.push(0x21);
        leb_u32(&mut body, 2 + k);
    }
    body.push(0x43);
    body.extend_from_slice(&0.125f32.to_bits().to_le_bytes());
    body.extend_from_slice(&[0xfd, 0x13]); // f32x4.splat
    body.push(0x21);
    leb_u32(&mut body, 22);

    // Loop i in 0..n:
    //   for k in 0..20: v[k] = v[k] + step * v[(k+1)%20] (relaxed_madd for even, add+mul for odd)
    //   plus one non-EVEX `f32x4.le` + `v128.bitselect` + `f32x4.ceil` + `v128.not` on v[18], v[19]
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if 1 (i >=u n)
    ]);
    for k in 0u32..18 {
        body.push(0x20);
        leb_u32(&mut body, 22); // step
        body.push(0x20);
        leb_u32(&mut body, 2 + ((k + 1) % 20));
        if k % 2 == 0 {
            body.push(0x20);
            leb_u32(&mut body, 2 + k);
            body.extend_from_slice(&[0xfd, 0x85, 0x02]); // f32x4.relaxed_madd (0x105)
        } else {
            body.extend_from_slice(&[0xfd, 0xe6, 0x01]); // f32x4.mul
            body.push(0x20);
            leb_u32(&mut body, 2 + k);
            body.extend_from_slice(&[0xfd, 0xe4, 0x01]); // f32x4.add
        }
        body.push(0x21);
        leb_u32(&mut body, 2 + k);
    }
    // Non-EVEX op exercise on high XMMs: v18 = bitselect(v18, ceil(v19), f32x4.le(v18, v19)), v19 = v19 + step
    body.extend_from_slice(&[0x20, 20, 0x20, 21, 0xfd, 0x67]); // v18, f32x4.ceil(v19)
    body.extend_from_slice(&[0x20, 20, 0x20, 21, 0xfd, 0x45]); // f32x4.le(v18, v19)
    body.extend_from_slice(&[0xfd, 0x52, 0x21, 20]); // v128.bitselect -> v18
    body.extend_from_slice(&[0x20, 21, 0x20, 22, 0xfd, 0xe4, 0x01, 0x21, 21]); // v19 += step
    body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);

    // Reduce all 20 accumulators with `f32x4.add`, then `v128.not` + `i32x4.bitmask` ^ `f32.reinterpret_i32(extract_lane 0)`.
    body.extend_from_slice(&[0x20, 2]);
    for k in 1u32..20 {
        body.push(0x20);
        leb_u32(&mut body, 2 + k);
        body.extend_from_slice(&[0xfd, 0xe4, 0x01]); // f32x4.add
    }
    body.push(0x22);
    leb_u32(&mut body, 2); // local.tee v0
    body.extend_from_slice(&[0xfd, 0x1f, 0, 0xbc]); // f32x4.extract_lane 0; i32.reinterpret_f32
    body.extend_from_slice(&[0x20, 2, 0xfd, 0x4d, 0xfd, 0xa4, 0x01, 0x73]); // v128.not; i32x4.bitmask; xor

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[(1, 0x7f), (21, 0x7b)], &body)]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects = crate::x64::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let cfg_v4 = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        has_bmi2: true,
        allow_xmm16_31: true,
        ..Default::default()
    };
    let alloc_v4 = allocate_with_config(&ir, cfg_v4, None).unwrap();
    verify_alloc_with_config(&ir, &alloc_v4, cfg_v4).unwrap();
    let mut live_vals = vec![false; ir.val_tys.len()];
    for bb in &ir.blocks {
        for &p in &bb.params {
            live_vals[p.0 as usize] = true;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                live_vals[r.0 as usize] = true;
            }
        }
    }
    let high_xmm_count = alloc_v4
        .locs
        .iter()
        .enumerate()
        .filter(|&(vi, l)| live_vals[vi] && matches!(l, Loc::Xmm(x) if x.id() >= 16))
        .count();
    let v128_spills = alloc_v4
        .locs
        .iter()
        .enumerate()
        .filter(|&(vi, l)| {
            live_vals[vi] && ir.val_tys[vi] == Ty::V128 && matches!(l, Loc::Spill(_))
        })
        .count();
    assert!(
        high_xmm_count >= 6,
        "expected x64-v4 regalloc to allocate Xmm16..Xmm31, got {high_xmm_count}"
    );
    assert_eq!(
        v128_spills, 0,
        "expected ZERO live v128 spills with 30 allocatable XMM registers on x64-v4, got {v128_spills}"
    );
    assert_eq!(
        alloc_v4.frame_size, 0,
        "expected zero spill frame on x64-v4, got {}",
        alloc_v4.frame_size
    );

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

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let expected = |n: u32, fused: bool| -> u32 {
            let mut v = [0.0f32; 20];
            for (k, slot) in v.iter_mut().enumerate() {
                *slot = ((k + 1) as f32) * 0.25;
            }
            let step = 0.125f32;
            for _ in 0..n {
                for k in 0..18 {
                    let next = v[(k + 1) % 20];
                    if k % 2 == 0 {
                        v[k] = if fused {
                            step.mul_add(next, v[k])
                        } else {
                            step * next + v[k]
                        };
                    } else {
                        v[k] += step * next;
                    }
                }
                v[18] = if v[18] <= v[19] { v[18] } else { v[19].ceil() };
                v[19] += step;
            }
            let mut sum = v[0];
            for &x in &v[1..] {
                sum += x;
            }
            let bits = sum.to_bits();
            let not_mask = if ((!bits) & 0x8000_0000) != 0 { 0xf } else { 0 };
            bits ^ not_mask
        };

        let root = crate::build::create_fresh_test_root("wtime-aot-xmm16-31-parity");
        for (name, bytes, fused, req_avx512) in [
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
            if !req_avx512
                && fused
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
                .write_all(b"call run 0\ncall run 5\ncall run c\n")
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{name} failed: {out:?}");
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                format!(
                    "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\n",
                    u64::from(expected(0, fused)),
                    u64::from(expected(5, fused)),
                    u64::from(expected(12, fused)),
                ),
                "mismatch on {name}"
            );
        }
    }
}

#[test]
fn regalloc_loop_depth_tier_and_isqrt_protects_loop_accumulators() {
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    // Build a function with 6 loop-carried depth-1 accumulators spanning a long (~140-inst)
    // loop body, plus a depth-0 preamble with 12 overlapping short 2-inst temporaries that
    // cross into the loop header or compete for GP registers. Depth-1 multi-use accumulators
    // MUST stay in GP registers (zero spills) rather than getting evicted by short temps!
    let mut body: Vec<u8> = Vec::new();
    // Params: l0..l5 = 6 loop accumulators + l6 = count. Locals: l7..l18 = 12 temps.
    // Long loop (l6 iterations):
    //   for each iter: do 16 short temp ops mixing l7..l18, and update all 6 accumulators.
    body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block; loop
    body.extend_from_slice(&[0x20, 6, 0x45, 0x0d, 1]); // if count == 0 br 1
    // 40-inst chain of short 1-use temps inside the loop to inflate loop span (~120 ticks)
    for k in 0..20u8 {
        let a = k % 6;
        let b = (k + 1) % 6;
        body.extend_from_slice(&[0x20, a, 0x20, b, 0x73, 0x41, (k + 3) & 63, 0x6a, 0x21, 7]);
        body.extend_from_slice(&[0x20, 7, 0x20, (k + 2) % 6, 0x6a, 0x21, a]);
    }
    // count -= 1; br 0
    body.extend_from_slice(&[0x20, 6, 0x41, 1, 0x6b, 0x21, 6, 0x0c, 0, 0x0b, 0x0b]);
    // Sum all 6 accumulators and return.
    body.extend_from_slice(&[
        0x20, 0, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a,
    ]);

    let ty_body = vec![
        1u8, 0x60, 7, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f,
    ];
    let mut code = vec![1u8];
    code.extend_from_slice(&enc_body(&[(12, 0x7f)], &body));
    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0]),
        export_sec(&[("run", 0, 0)]),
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

    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        allow_r14: true,
        has_bmi2: true,
        allow_xmm16_31: false,
        is_store: false,
        n_imports: 0,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    };
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    let loop_bb = ir
        .blocks
        .iter()
        .find(|b| b.is_loop_header)
        .expect("expected natural loop header");
    assert!(
        loop_bb.params.len() >= 6,
        "expected >= 6 loop-carried params, got {}",
        loop_bb.params.len()
    );
    let spilled_params = loop_bb
        .params
        .iter()
        .filter(|&&p| matches!(alloc.locs[p.0 as usize], Loc::Spill(_)))
        .count();
    assert_eq!(
        spilled_params,
        0,
        "loop-depth-tiered isqrt regalloc must keep all {} loop-carried params in GP registers",
        loop_bb.params.len()
    );
}

#[test]
fn regalloc_fp_linear_density_avoids_spilling_short_fp_chains() {
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    // 16 live F32 values spanning an affine transform chain (mirrors `scene.sq` `compose`),
    // competing for 14 allocatable XMM registers. With linear FP density, short-lived
    // mul/add temporaries stay in XMM registers instead of spilling every partial sum while
    // long-lived single-use inputs wait in memory.
    let mut body: Vec<u8> = Vec::new();
    // Params: l0..l15 = 16 f32 values. Compute 3 dot-product sums using l0..l11 against l12..l15,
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
            16 + (base / 4), // local.set sum_k
        ]);
    }
    // Keep all 16 params live past the chains by folding them into the return value.
    body.extend_from_slice(&[0x20, 16, 0x20, 17, 0x92, 0x20, 18, 0x92]);
    for p in 0..16u8 {
        body.extend_from_slice(&[0x20, p, 0x92]);
    }

    let mut ty_body = vec![1u8, 0x60, 16];
    ty_body.extend(std::iter::repeat_n(0x7du8, 16));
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

    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        allow_r14: true,
        has_bmi2: true,
        allow_xmm16_31: false,
        is_store: false,
        n_imports: 0,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
        consume_fuel: false,
    };
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    // Every short-lived F32 mul/add intermediate (defined inside the body, not a block param)
    // should stay in an XMM register rather than spilling to the stack.
    let body_fp_spills: usize = ir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|inst| inst.res)
        .filter(|&v| ir.val_tys[v.0 as usize].is_fp())
        .filter(|&v| matches!(alloc.locs[v.0 as usize], Loc::Spill(_)))
        .count();
    assert_eq!(
        body_fp_spills, 0,
        "linear FP scoring must keep short F32 mul/add intermediates in XMM registers (got {body_fp_spills} spills)"
    );
}

fn spill_test_alloc(wasm: &[u8], func: usize) -> (IrFunc, crate::x64::regalloc::AllocResult) {
    use crate::x64::regalloc::{AllocConfig, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    let val =
        wtime_validate::validate(wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let ir = lower_wasm_to_ir_unopt(val.decoded(), &module, func).unwrap();
    let cfg = AllocConfig {
        allow_r12: true,
        ..AllocConfig::default()
    }
    .for_function(&ir);
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    verify_alloc_with_config(&ir, &alloc, cfg).unwrap();
    (ir, alloc)
}

fn spill_test_run(wasm: &[u8], calls: &[(u64, u64)], gc_heap: u64) -> usize {
    let opts = X64CompileOptions {
        opt: false,
        verify: true,
        gc_initial_heap_bytes: gc_heap,
        ..X64CompileOptions::default()
    };
    let image = compile_wasm_to_x64_so(wasm, &opts).unwrap();
    let text_len = x64_elf_text(&image).len();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-spill-color");
        let so_path = root.0.join("spill.so");
        std::fs::write(&so_path, &image).unwrap();
        let mut child = Command::new(driver)
            .arg(so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut expected = String::from("NEW_OK\n");
        for &(arg, result) in calls {
            use std::fmt::Write as _;
            writeln!(input, "call run {arg:x}").unwrap();
            writeln!(expected, "CALL 0 {result:016x} 0 0").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = calls;
    text_len
}

fn spill_test_define(body: &mut Vec<u8>, locals: std::ops::Range<u8>) {
    for local in locals {
        body.extend_from_slice(&[0x20, 0, 0x42]); // local.get 0; i64.const
        leb_i64(body, i64::from(local));
        body.extend_from_slice(&[0x85, 0x21, local]); // i64.xor; local.set
    }
}

fn spill_test_sum(body: &mut Vec<u8>, locals: std::ops::Range<u8>) {
    for local in locals {
        body.extend_from_slice(&[0x20, local, 0x7c]); // local.get; i64.add
    }
}

fn spill_test_wasm(body: &[u8], n_locals: u32) -> Vec<u8> {
    wasm_module(&[
        type_sec(&[(&[], &[]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[enc_body(&[], &[]), enc_body(&[(n_locals, 0x7e)], body)]),
    ])
}

#[test]
fn x64_regalloc_honors_small_liveness_budgets() {
    use crate::x64::module::{CompileBudget, X64FunctionLimits};
    use crate::x64::regalloc::allocate_with_budget;

    // Keep x live across both a short branch and a chain long enough for tiled
    // liveness. The normal allocation must verify before testing a tight limit.
    for branches in [1, 40] {
        let mut body = Vec::new();
        for _ in 0..branches {
            body.extend_from_slice(&[0x20, 0, 0xa7, 0x04, 0x40, 0x10, 0, 0x0b]);
        }
        body.extend_from_slice(&[0x20, 0]);
        let (ir, _) = spill_test_alloc(&spill_test_wasm(&body, 0), 1);
        let budget = CompileBudget::with_limits(
            None,
            X64FunctionLimits {
                max_liveness_work_units: 1,
                ..Default::default()
            },
        );
        let err = allocate_with_budget(&ir, Some(&budget))
            .err()
            .expect("tight liveness limit");
        assert!(
            err.contains("liveness work") && err.contains("exceeds cap 1"),
            "{err}"
        );
    }
}

#[test]
fn x64_spill_coloring_reuses_holes() {
    let mut body = Vec::new();
    spill_test_define(&mut body, 1..25);
    body.extend_from_slice(&[0x20, 0, 0xa7, 0x04, 0x7e]); // if (i32.wrap_i64 x) -> i64
    body.extend_from_slice(&[0x10, 0, 0x42, 0]); // call barrier; i64.const 0
    spill_test_sum(&mut body, 1..25);
    body.push(0x05); // else
    spill_test_define(&mut body, 25..49);
    body.extend_from_slice(&[0x10, 0, 0x42, 0]); // call barrier; i64.const 0
    spill_test_sum(&mut body, 25..49);
    body.push(0x0b);

    let wasm = spill_test_wasm(&body, 48);
    let (_, alloc) = spill_test_alloc(&wasm, 1);
    let calls = [0u64, 1, 0xdead_beef_0123_4567].map(|arg| {
        let locals = if arg as u32 == 0 { 25..49 } else { 1..25 };
        (arg, locals.fold(0u64, |sum, i| sum.wrapping_add(arg ^ i)))
    });
    let text_len = spill_test_run(&wasm, &calls, 0);
    eprintln!(
        "spill holes: frame={} B, .text={text_len} B",
        alloc.frame_size
    );
    // With eager hull-based allocation the two branches needed a 336-byte frame.
    assert!(alloc.frame_size <= 208, "frame={}", alloc.frame_size);
    assert!(text_len < 5684, ".text={text_len}");
}

#[test]
fn x64_spill_packing_prioritizes_hot_colors() {
    let mut body = Vec::new();
    spill_test_define(&mut body, 1..33);
    body.extend_from_slice(&[0x10, 0, 0x42, 0]); // call barrier; i64.const 0
    for _ in 0..10 {
        spill_test_sum(&mut body, 25..33);
    }
    spill_test_sum(&mut body, 1..25);
    let wasm = spill_test_wasm(&body, 32);
    let (ir, alloc) = spill_test_alloc(&wasm, 1);
    assert_eq!(alloc.outgoing_arg_bytes, 0);

    let offsets: Vec<_> = ir
        .blocks
        .iter()
        .flat_map(|bb| &bb.insts)
        .filter(|inst| {
            matches!(
                inst.op,
                Op::I64Bin(IntBinOp::Xor, ..) | Op::I64BinImm(IntBinOp::Xor, ..)
            )
        })
        .map(|inst| alloc.locs[inst.res.unwrap().0 as usize])
        .collect();
    assert_eq!(offsets.len(), 32);
    let spill_offset = |loc: &Loc| {
        if let Loc::Spill(off) = *loc {
            Some(off)
        } else {
            None
        }
    };
    let hot_max = offsets[24..].iter().filter_map(spill_offset).max().unwrap();
    let cold_min = offsets[..24].iter().filter_map(spill_offset).min().unwrap();
    assert!(hot_max <= 120 && hot_max < cold_min);
    assert!(
        offsets[..24]
            .iter()
            .filter_map(spill_offset)
            .any(|off| off > 120)
    );
    let calls = [0u64, 1, 0xfedc_ba98_7654_3210].map(|arg| {
        let cold = (1..25).fold(0u64, |sum, i| sum.wrapping_add(arg ^ i));
        let hot = (25..33).fold(0u64, |sum, i| sum.wrapping_add(arg ^ i));
        (arg, cold.wrapping_add(hot.wrapping_mul(10)))
    });
    let text_len = spill_test_run(&wasm, &calls, 0);
    eprintln!(
        "hot spill packing: frame={} B, .text={text_len} B",
        alloc.frame_size
    );
    // Eager spill placement emitted 5,628 bytes on this fixture with the same frame.
    assert!(text_len < 5628, ".text={text_len}");
}

#[test]
fn x64_spill_coloring_reuses_precise_gc_roots() {
    let wasm = spill_gc_wasm();
    let image = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: false,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    // CMP r/m64, imm32, with RSP as the SIB base. Accept all three disp widths.
    let text = x64_elf_text(&image);
    assert!(
        text.windows(4).enumerate().any(|(i, encoding)| {
            let disp = match encoding {
                [0x48, 0x81, 0x3c, 0x24] => 0,
                [0x48, 0x81, 0x7c, 0x24] => 1,
                [0x48, 0x81, 0xbc, 0x24] => 4,
                _ => return false,
            };
            text.get(i + 4 + disp..i + 8 + disp) == Some(&0x1234i32.to_le_bytes())
        }),
        "expected cmp [spill], imm32 before reloading the scalar"
    );
    let (ir, alloc) = spill_test_alloc(&wasm, 1);
    let at_call: Vec<_> = alloc
        .safepoints
        .iter()
        .filter(|sp| {
            matches!(
                ir.blocks[sp.block_id as usize].insts[sp.inst_idx as usize].op,
                Op::Call { func: 0, .. }
            )
        })
        .collect();
    let [scalar, gc, ext] = at_call.as_slice() else {
        panic!("expected three calls to churn");
    };
    assert!(scalar.gc_slots.is_empty() && scalar.ext_slots.is_empty());
    assert_eq!(gc.gc_slots.len(), 12);
    assert_eq!(ext.ext_slots.len(), 12);
    assert!(gc.ext_slots.is_empty() && ext.gc_slots.is_empty());

    let scalar_slots: Vec<_> = ir.blocks[scalar.block_id as usize].insts
        [..scalar.inst_idx as usize]
        .iter()
        .filter_map(|inst| {
            if matches!(inst.op, Op::I64Bin(IntBinOp::Xor, ..))
                && let Loc::Spill(off) = alloc.locs[inst.res.unwrap().0 as usize]
            {
                Some(off)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(gc.gc_slots, ext.ext_slots);
    assert!(scalar_slots.len() >= 8);
    assert!(scalar_slots.iter().all(|off| gc.gc_slots.contains(off)));
    let calls = [0u64, 1, 0xabcd_0123_8765_4321].map(|arg| {
        let hash = (1..=36).fold(0u64, |sum, i| sum.wrapping_mul(31).wrapping_add(arg ^ i));
        (arg, hash)
    });
    let text_len = spill_test_run(&wasm, &calls, 4096);
    eprintln!(
        "GC spills: frame={} B, .text={text_len} B",
        alloc.frame_size
    );

    // Check deterministic placement and safepoint serialization through the
    // optimized Store pipeline, including the optional join coalescer.
    let cache = crate::build::create_fresh_test_root("wtime-aot-x64-spill-color-cache");
    let opts = X64CompileOptions {
        target: crate::x64::module::X64Target::StoreCdylib,
        store_context_restore: crate::x64::StoreContextRestore::Shared,
        jobs: 1,
        opt: true,
        verify: true,
        inc_cache_dir: Some(cache.0.clone()),
        cache_key_salt: Some([0x42; 32]),
        ..X64CompileOptions::default()
    };
    let image = compile_wasm_to_x64_so(&wasm, &opts).unwrap();
    assert_eq!(
        image,
        compile_wasm_to_x64_so(&wasm, &X64CompileOptions { jobs: 2, ..opts }).unwrap()
    );
}

#[test]
fn x64_live_range_split_around_gc_bump_alloc_loop() {
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // Types:
    //   0: struct $node (field (mut i64)) (field (ref null 0))
    //   1: func (i32) -> i32  (recursive barrier f0, never inlined)
    //   2: func (i64) -> i64  (run(n): allocates struct.new inside loop with outside calls!)
    let mut ty_sec = vec![3u8];
    // type 0: struct { mut i64, imm (ref null 0) }
    ty_sec.extend_from_slice(&[0x5f, 2, 0x7e, 1, 0x63, 0, 0]);
    // type 1: (i32) -> i32
    ty_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    // type 2: (i64) -> i64
    ty_sec.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7e]);

    // f0(k): recursive sum 1..=k (never inlined, creates call safepoint barrier).
    let f0_body = vec![
        0x20, 0, 0x41, 0, 0x4c, // k <= 0
        0x04, 0x7f, 0x41, 0,    // if -> 0
        0x05, // else -> k + f0(k - 1)
        0x20, 0, 0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x6a, 0x0b,
    ];

    // f1(n: i64) -> i64:
    //   locals: 0=n, 1..=6=s1..s6 (i64), 7=i (i64), 8=acc (i64), 9=anchor (ref null 0), 10=cur (ref null 0)
    //   anchor = struct.new 0 (n ^ 0x11, ref.null 0)
    //   s1..s6 = n ^ k
    //   acc = i64.extend_i32_u(f0(3))   // pre-loop call safepoint!
    //   for i in 0..n {
    //     cur = struct.new 0 (acc ^ s1 ^ s2 ^ s3 ^ s4 ^ s5 ^ s6 ^ struct.get 0 0 anchor ^ i, cur)
    //     acc = struct.get 0 0 cur
    //   }
    //   acc += i64.extend_i32_u(f0(4))  // post-loop call safepoint!
    //   return acc ^ struct.get 0 0 anchor ^ s1 ^ s2 ^ s3 ^ s4 ^ s5 ^ s6
    let mut f1_body = Vec::new();
    // anchor = struct.new 0 (n ^ 17, ref.null 0)
    f1_body.extend_from_slice(&[0x20, 0, 0x42, 17, 0x85, 0xd0, 0, 0xfb, 0x00, 0, 0x21, 9]);
    for k in 1u8..=6 {
        f1_body.extend_from_slice(&[0x20, 0, 0x42, k, 0x85, 0x21, k]);
    }
    // acc = i64.extend_i32_u(f0(3))
    f1_body.extend_from_slice(&[0x41, 3, 0x10, 0, 0xad, 0x21, 8]);
    // i = 0; cur = ref.null 0
    f1_body.extend_from_slice(&[0x42, 0, 0x21, 7, 0xd0, 0, 0x21, 10]);
    // loop
    f1_body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    // if i >=u n break
    f1_body.extend_from_slice(&[0x20, 7, 0x20, 0, 0x5a, 0x0d, 1]);
    // field0 = acc ^ s1 ^ s2 ^ s3 ^ s4 ^ s5 ^ s6 ^ anchor.f0 ^ i
    f1_body.extend_from_slice(&[0x20, 8]);
    for k in 1u8..=6 {
        f1_body.extend_from_slice(&[0x20, k, 0x85]);
    }
    f1_body.extend_from_slice(&[0x20, 9, 0xfb, 0x02, 0, 0, 0x85, 0x20, 7, 0x85]);
    // cur = struct.new 0 (field0, cur)
    f1_body.extend_from_slice(&[0x20, 10, 0xfb, 0x00, 0, 0x22, 10]);
    // acc = cur.f0
    f1_body.extend_from_slice(&[0xfb, 0x02, 0, 0, 0x21, 8]);
    // i += 1; br 0
    f1_body.extend_from_slice(&[0x20, 7, 0x42, 1, 0x7c, 0x21, 7, 0x0c, 0, 0x0b, 0x0b]);
    // acc += i64.extend_i32_u(f0(4))
    f1_body.extend_from_slice(&[0x20, 8, 0x41, 4, 0x10, 0, 0xad, 0x7c]);
    // xor anchor.f0 and s1..s6 (keeping anchor + s1..s6 live across post-loop call!)
    f1_body.extend_from_slice(&[0x20, 9, 0xfb, 0x02, 0, 0, 0x85]);
    for k in 1u8..=6 {
        f1_body.extend_from_slice(&[0x20, k, 0x85]);
    }

    let mut locals = Vec::new();
    locals.push(2u8); // 2 local groups
    locals.extend_from_slice(&[8, 0x7e]); // locals 1..=8: i64
    locals.extend_from_slice(&[2, 0x63, 0]); // locals 9..=10: (ref null 0)
    let mut f1_enc = Vec::new();
    let mut f1_payload = locals;
    f1_payload.extend_from_slice(&f1_body);
    f1_payload.push(0x0b);
    leb_u32(&mut f1_enc, f1_payload.len() as u32);
    f1_enc.extend_from_slice(&f1_payload);

    let mut code = vec![2u8];
    code.extend_from_slice(&enc_body(&[], &f0_body));
    code.extend_from_slice(&f1_enc);

    let wasm = wasm_module(&[
        section(1, &ty_sec),
        func_sec(&[1, 2]),
        export_sec(&[("run", 0, 1)]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let ir0 = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 1).unwrap();
    let effects =
        crate::x64::opt::compute_module_effects(&[ir0, ir.clone()], &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    // Preheader must contain split `Op::Copy` values for the GC-bump-allocating loop.
    let copy_vals: Vec<crate::x64::ir::Val> = ir
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|inst| matches!(inst.op, Op::Copy(_)))
        .filter_map(|inst| inst.res)
        .collect();
    assert!(
        copy_vals.len() >= 4,
        "expected >= 4 preheader split copies for GC-bump-allocating loop, got {}",
        copy_vals.len()
    );
    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        allow_r14: true,
        has_bmi2: true,
        ..AllocConfig::default()
    }
    .for_function(&ir);
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    verify_alloc_with_config(&ir, &alloc, cfg).unwrap();

    // Every split loop copy used inside the GC-allocating loop should stay in a GP register
    // (including the traced GC ref `anchor`, which would otherwise be forced to a stack spill
    // by the outside `call f0` safepoints in standalone mode!).
    let gp_split_copies = copy_vals
        .iter()
        .filter(|&&v| matches!(alloc.locs[v.0 as usize], Loc::Gp(_)))
        .count();
    assert!(
        gp_split_copies >= 4,
        "expected split loop copies in GC-bump loop to stay in GP registers, got {gp_split_copies}/{}",
        copy_vals.len()
    );

    // Compile for both x64 and AArch64 with verification, and run natively on Linux x86_64
    // with a tiny 4 KiB GC heap so Cheney GC runs repeatedly inside the loop!
    let x64_opts = X64CompileOptions {
        opt: true,
        verify: true,
        gc_initial_heap_bytes: 4096,
        ..X64CompileOptions::default()
    };
    let so = compile_wasm_to_x64_so(&wasm, &x64_opts).unwrap();
    let _a64 = crate::aarch64::compile_wasm_to_aarch64_so(
        &wasm,
        &crate::aarch64::A64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            ..crate::aarch64::A64CompileOptions::default()
        },
    )
    .unwrap();

    let expected = |n: u64| -> u64 {
        let anchor_f0 = n ^ 17;
        let xor_s = (1u64..=6).fold(0u64, |a, k| a ^ (n ^ k));
        let mut acc = 6u64; // f0(3) = 6
        for i in 0..n {
            acc ^= xor_s ^ anchor_f0 ^ i;
        }
        acc.wrapping_add(10) ^ anchor_f0 ^ xor_s // f0(4) = 10
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-split-gc-bump");
        let so_path = root.0.join("gc_split.so");
        std::fs::write(&so_path, &so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // 300 iterations on a 4 KiB GC heap triggers multiple Cheney GC collections mid-loop!
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 0\ncall run 12c\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "gc_split failed: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\n",
                expected(0),
                expected(0x12c)
            )
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (&so, expected(0));
}

#[test]
fn x64_live_range_split_around_cold_call_in_loop() {
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // f0(k: i32) -> i32: recursive cold helper that traps if k < 0 (never inlined).
    let f0_body = vec![
        0x20, 0, 0x41, 0, 0x48, // k <s 0
        0x04, 0x40, 0x00, 0x0b, // if { unreachable }
        0x20, 0, 0x41, 0, 0x4c, // k <= 0
        0x04, 0x7f, 0x41, 1,    // if -> 1
        0x05, // else -> k + f0(k - 1)
        0x20, 0, 0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x6a, 0x0b,
    ];

    // f1(n: i32) -> i64:
    //   Derive 3 non-constant loop-invariant f64 values (x, y, z) from n, then run a loop
    //   0..n where hot iterations only do f64 arithmetic while rare iterations ((i & 31) == 31,
    //   or negative n triggering trap in f0) invoke cold `call f0(...)`!
    //   locals: 0=n(i32), 1=i(i32), 2=cold_sum(i32), 3=x(f64), 4=y(f64), 5=z(f64), 6=acc(f64)
    let mut f1_body = Vec::new();
    // if n <s 0 { drop(f0(n)) } -> tests trap propagation inside cold call!
    f1_body.extend_from_slice(&[
        0x20, 0, 0x41, 0, 0x48, 0x04, 0x40, 0x20, 0, 0x10, 0, 0x1a, 0x0b,
    ]);
    // x = f64.convert_i32_s(n) + 1.5; y = x * 0.5 + 2.25; z = y - 0.75; acc = 1.0
    f1_body.extend_from_slice(&[0x20, 0, 0xb7]); // f64.convert_i32_s(n)
    f1_body.push(0x44);
    f1_body.extend_from_slice(&1.5f64.to_le_bytes());
    f1_body.extend_from_slice(&[0xa0, 0x22, 3]); // x = ...
    f1_body.push(0x44);
    f1_body.extend_from_slice(&0.5f64.to_le_bytes());
    f1_body.push(0xa2);
    f1_body.push(0x44);
    f1_body.extend_from_slice(&2.25f64.to_le_bytes());
    f1_body.extend_from_slice(&[0xa0, 0x22, 4]); // y = ...
    f1_body.push(0x44);
    f1_body.extend_from_slice(&0.75f64.to_le_bytes());
    f1_body.extend_from_slice(&[0xa1, 0x21, 5]); // z = ...
    f1_body.push(0x44);
    f1_body.extend_from_slice(&1.0f64.to_le_bytes());
    f1_body.extend_from_slice(&[0x21, 6]); // acc = 1.0
    // loop: i = 0..n
    f1_body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    f1_body.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4e, 0x0d, 1]); // if i >=s n break
    // if (i & 31) == 31 { cold_sum += f0(i & 7) } else { acc = (acc + x) * 0.25 + y - z }
    f1_body.extend_from_slice(&[0x20, 1, 0x41, 31, 0x71, 0x41, 31, 0x46, 0x04, 0x40]);
    f1_body.extend_from_slice(&[0x20, 2, 0x20, 1, 0x41, 7, 0x71, 0x10, 0, 0x6a, 0x21, 2]);
    f1_body.push(0x05);
    f1_body.extend_from_slice(&[0x20, 6, 0x20, 3, 0xa0]); // acc + x
    f1_body.push(0x44);
    f1_body.extend_from_slice(&0.25f64.to_le_bytes());
    f1_body.extend_from_slice(&[0xa2, 0x20, 4, 0xa0, 0x20, 5, 0xa1, 0x21, 6]); // *0.25 + y - z
    f1_body.push(0x0b);
    // i += 1; br 0
    f1_body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    // return i64.reinterpret_f64(acc) ^ i64.extend_i32_u(cold_sum)
    f1_body.extend_from_slice(&[0x20, 6, 0xbd, 0x20, 2, 0xad, 0x85]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f], &[0x7e])]),
        func_sec(&[0, 1]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[
            enc_body(&[], &f0_body),
            enc_body(&[(2, 0x7f), (4, 0x7c)], &f1_body),
        ]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let ir0 = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let mut ir = crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, 1).unwrap();
    let effects =
        crate::x64::opt::compute_module_effects(&[ir0, ir.clone()], &module, None).unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    verify_ir(&ir, &module).unwrap();

    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        allow_r14: true,
        has_bmi2: true,
        ..AllocConfig::default()
    }
    .for_function(&ir);
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    verify_alloc_with_config(&ir, &alloc, cfg).unwrap();

    // The loop header must hold split F64 parameters in XMM registers (zero hot-loop FP spills
    // even though the loop body contains a conditional `call f0` that clobbers all XMMs!).
    let hdr = ir
        .blocks
        .iter()
        .find(|b| b.is_loop_header)
        .expect("loop header");
    let hot_xmm_params = hdr
        .params
        .iter()
        .filter(|&&p| {
            ir.val_tys[p.0 as usize] == crate::x64::ir::Ty::F64
                && matches!(alloc.locs[p.0 as usize], Loc::Xmm(_))
        })
        .count();
    assert!(
        hot_xmm_params >= 3,
        "expected >= 3 split F64 loop-header params in XMM registers across cold-call loop, got {hot_xmm_params}"
    );

    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            opt: true,
            verify: true,
            ..X64CompileOptions::default()
        },
    )
    .unwrap();
    let _a64 = crate::aarch64::compile_wasm_to_aarch64_so(
        &wasm,
        &crate::aarch64::A64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            ..crate::aarch64::A64CompileOptions::default()
        },
    )
    .unwrap();

    let expected = |n: i32| -> u64 {
        let x = f64::from(n) + 1.5;
        let y = x * 0.5 + 2.25;
        let z = y - 0.75;
        let mut acc = 1.0f64;
        let mut cold_sum = 0i32;
        for i in 0..n {
            if (i & 31) == 31 {
                let k = i & 7;
                cold_sum = cold_sum.wrapping_add(1 + k * (k + 1) / 2);
            } else {
                acc = (acc + x) * 0.25 + y - z;
            }
        }
        acc.to_bits() ^ u64::from(cold_sum as u32)
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-split-cold-call");
        let so_path = root.0.join("cold_split.so");
        std::fs::write(&so_path, &so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Run n=10 (hot only), n=70 (takes cold call twice), and n=-1 (trap in f0!).
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run a\ncall run 46\ncall run ffffffff\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "cold_split failed: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL {trap} deadbeefcafebabe {trap} 0\n",
                expected(10),
                expected(70),
                trap = crate::x64::TRAP_UNREACHABLE,
            )
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (&so, expected(10));
}

#[test]
fn x64_copy_coalescing_reduces_moves_gp_fp_and_inc_parity() {
    use crate::x64::ir::{Op, Term};
    use crate::x64::lower::{TargetIsa, lower_ir_to_x64};
    use crate::x64::regalloc::{AllocConfig, Loc, allocate_with_config};
    use crate::x64::verify::verify_alloc_with_config;

    // Helper func 0 (i32, i32) -> i32 (recursive base so never inlined, creates call clobber + ABI hints)
    // `gp_step(a, b) = if a < 0 { gp_step(a + 1, b) } else { (a * 3) ^ (b + 7) }`
    let gp_helper = vec![
        0x20, 0, 0x41, 0, 0x48, 0x04, 0x7f, // if a < 0
        0x20, 0, 0x41, 1, 0x6a, 0x20, 1, 0x10, 0, // gp_step(a + 1, b)
        0x05, 0x20, 0, 0x41, 3, 0x6c, 0x20, 1, 0x41, 7, 0x6a, 0x73, 0x0b,
    ];

    // Helper func 1 (f64, f64) -> f64 (recursive base so never inlined, clobbers Xmm0..Xmm7!)
    // `fp_step(a, b) = if a != a { fp_step(0.0, b) } else { (a + b) * 0.5 + 0.125 }`
    let mut fp_helper = vec![0x20, 0, 0x20, 0, 0x62, 0x04, 0x7c]; // if a != a (NaN)
    fp_helper.push(0x44);
    fp_helper.extend_from_slice(&0.0f64.to_le_bytes());
    fp_helper.extend_from_slice(&[0x20, 1, 0x10, 1, 0x05]);
    fp_helper.extend_from_slice(&[0x20, 0, 0x20, 1, 0xa0, 0x44]);
    fp_helper.extend_from_slice(&0.5f64.to_le_bytes());
    fp_helper.extend_from_slice(&[0xa2, 0x44]);
    fp_helper.extend_from_slice(&0.125f64.to_le_bytes());
    fp_helper.extend_from_slice(&[0xa0, 0x0b]);

    // Func 2: `gp_phi_loop(n: i32) -> i32`
    // 6-way br_table inside a loop with multiple live accumulators and a non-inlined call in one arm.
    // Exceeds linear scan's 4-slot `hint_peers` and creates call-clobber vs phi-arm register splits
    // that post-linear-scan GP coalescing eliminates!
    let gp_body = vec![
        0x41, 17, 0x21, 1, // a = 17
        0x41, 29, 0x21, 2, // b = 29
        0x41, 43, 0x21, 3, // c = 43
        0x41, 0, 0x21, 4, // i = 0
        0x02, 0x40, // block $done
        0x20, 0, 0x41, 0, 0x4c, 0x0d, 0, // if n <= 0 br $done
        0x03, 0x40, // loop $L
        0x02, 0x40, // $merge
        0x02, 0x40, // $b5
        0x02, 0x40, // $b4
        0x02, 0x40, // $b3
        0x02, 0x40, // $b2
        0x02, 0x40, // $b1
        0x02, 0x40, // $b0
        0x20, 4, 0x41, 6, 0x70, // i %u 6
        0x0e, 5, 0, 1, 2, 3, 4, 5,    // br_table 0..=5
        0x0b, // $b0: call gp_step(b & 0x7fff, c) -> a; b = b + c; c = c ^ 5
        0x20, 2, 0x41, 0xff, 0xff, 0x01, 0x71, 0x20, 3, 0x10, 0, 0x21, 1, 0x20, 2, 0x20, 3, 0x6a,
        0x21, 2, 0x20, 3, 0x41, 5, 0x73, 0x21, 3, 0x0c, 5,
        0x0b, // $b1: a = (a + b) ^ i; b = b + 3; c = c + a
        0x20, 1, 0x20, 2, 0x6a, 0x20, 4, 0x73, 0x21, 1, 0x20, 2, 0x41, 3, 0x6a, 0x21, 2, 0x20, 3,
        0x20, 1, 0x6a, 0x21, 3, 0x0c, 4, 0x0b, // $b2: a = (a - c) + 9; b = b ^ i; c = c - 1
        0x20, 1, 0x20, 3, 0x6b, 0x41, 9, 0x6a, 0x21, 1, 0x20, 2, 0x20, 4, 0x73, 0x21, 2, 0x20, 3,
        0x41, 1, 0x6b, 0x21, 3, 0x0c, 3, 0x0b, // $b3: a = a * 3 + 1; b = b - a; c = c ^ 11
        0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x21, 1, 0x20, 2, 0x20, 1, 0x6b, 0x21, 2, 0x20, 3,
        0x41, 11, 0x73, 0x21, 3, 0x0c, 2, 0x0b, // $b4: a = a ^ c; b = b + 13; c = c + i
        0x20, 1, 0x20, 3, 0x73, 0x21, 1, 0x20, 2, 0x41, 13, 0x6a, 0x21, 2, 0x20, 3, 0x20, 4, 0x6a,
        0x21, 3, 0x0c, 1, 0x0b, // $b5: a = a + 7; b = b ^ c; c = c * 5 + 3
        0x20, 1, 0x41, 7, 0x6a, 0x21, 1, 0x20, 2, 0x20, 3, 0x73, 0x21, 2, 0x20, 3, 0x41, 5, 0x6c,
        0x41, 3, 0x6a, 0x21, 3, 0x0b, // $merge
        0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x20, 0, 0x48, 0x0d, 0, 0x0b, // end loop
        0x0b, // end block
        0x20, 1, 0x20, 2, 0x73, 0x20, 3, 0x6a,
    ];

    // Func 3: `fp_phi_loop(n: i32) -> i64`
    // 6-way br_table inside an f64 loop with 3 live f64 accumulators AND a call to `fp_step` in arm 0
    // (forcing callee-saved Xmm8..Xmm10 at the loop header while non-call arms land in caller-saved Xmm
    // under linear scan — post-linear-scan XMM coalescing unifies them cleanly!).
    let mut fp_body = Vec::new();
    let push_f64 = |out: &mut Vec<u8>, v: f64| {
        out.push(0x44);
        out.extend_from_slice(&v.to_le_bytes());
    };
    push_f64(&mut fp_body, 1.25);
    fp_body.extend_from_slice(&[0x21, 1]); // a = 1.25
    push_f64(&mut fp_body, 2.5);
    fp_body.extend_from_slice(&[0x21, 2]); // b = 2.5
    push_f64(&mut fp_body, 0.75);
    fp_body.extend_from_slice(&[0x21, 3]); // c = 0.75
    fp_body.extend_from_slice(&[
        0x41, 0, 0x21, 4, // i = 0
        0x02, 0x40, // block $done
        0x20, 0, 0x41, 0, 0x4c, 0x0d, 0, // if n <= 0 br $done
        0x03, 0x40, // loop $L
        0x02, 0x40, // $merge
        0x02, 0x40, // $b5
        0x02, 0x40, // $b4
        0x02, 0x40, // $b3
        0x02, 0x40, // $b2
        0x02, 0x40, // $b1
        0x02, 0x40, // $b0
        0x20, 4, 0x41, 6, 0x70, // i %u 6
        0x0e, 5, 0, 1, 2, 3, 4, 5,    // br_table 0..=5
        0x0b, // $b0: a = fp_step(b, c); b = b + 0.5; c = c * 0.5
        0x20, 2, 0x20, 3, 0x10, 1, 0x21, 1, 0x20, 2,
    ]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa0, 0x21, 2, 0x20, 3]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[
        0xa2, 0x21, 3, 0x0c, 5, 0x0b, // $b1: a = (a + b) * 0.5; b = b - c; c = c + 0.25
        0x20, 1, 0x20, 2, 0xa0,
    ]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa2, 0x21, 1, 0x20, 2, 0x20, 3, 0xa1, 0x21, 2, 0x20, 3]);
    push_f64(&mut fp_body, 0.25);
    fp_body.extend_from_slice(&[
        0xa0, 0x21, 3, 0x0c, 4, 0x0b, // $b2: a = a - c; b = (b + a) * 0.5; c = c * 1.125
        0x20, 1, 0x20, 3, 0xa1, 0x21, 1, 0x20, 2, 0x20, 1, 0xa0,
    ]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa2, 0x21, 2, 0x20, 3]);
    push_f64(&mut fp_body, 1.125);
    fp_body.extend_from_slice(&[
        0xa2, 0x21, 3, 0x0c, 3,
        0x0b, // $b3: a = (a + c) * 0.75; b = b + 0.5; c = (c + a) * 0.5
        0x20, 1, 0x20, 3, 0xa0,
    ]);
    push_f64(&mut fp_body, 0.75);
    fp_body.extend_from_slice(&[0xa2, 0x21, 1, 0x20, 2]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa0, 0x21, 2, 0x20, 3, 0x20, 1, 0xa0]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[
        0xa2, 0x21, 3, 0x0c, 2,
        0x0b, // $b4: a = a * 0.5 + b; b = b * 0.5 + c; c = c * 0.5 + a
        0x20, 1,
    ]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa2, 0x20, 2, 0xa0, 0x21, 1, 0x20, 2]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[0xa2, 0x20, 3, 0xa0, 0x21, 2, 0x20, 3]);
    push_f64(&mut fp_body, 0.5);
    fp_body.extend_from_slice(&[
        0xa2, 0x20, 1, 0xa0, 0x21, 3, 0x0c, 1,
        0x0b, // $b5: a = a + 0.125; b = b * 0.75; c = c - 0.125
        0x20, 1,
    ]);
    push_f64(&mut fp_body, 0.125);
    fp_body.extend_from_slice(&[0xa0, 0x21, 1, 0x20, 2]);
    push_f64(&mut fp_body, 0.75);
    fp_body.extend_from_slice(&[0xa2, 0x21, 2, 0x20, 3]);
    push_f64(&mut fp_body, 0.125);
    fp_body.extend_from_slice(&[
        0xa1, 0x21, 3, 0x0b, // $merge
        0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x20, 0, 0x48, 0x0d, 0, 0x0b, // end loop
        0x0b, // end block
        0x20, 1, 0x20, 2, 0xa0, 0x20, 3, 0xa0, 0xbd,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f], &[0x7f]),
            (&[0x7c, 0x7c], &[0x7c]),
            (&[0x7f], &[0x7f]),
            (&[0x7f], &[0x7e]),
        ]),
        func_sec(&[0, 1, 2, 3]),
        export_sec(&[("gp_phi_loop", 0, 2), ("fp_phi_loop", 0, 3)]),
        code_sec(&[
            enc_body(&[], &gp_helper),
            enc_body(&[], &fp_helper),
            enc_body(&[(4, 0x7f)], &gp_body),
            enc_body(&[(3, 0x7c), (1, 0x7f)], &fp_body),
        ]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let layout = crate::x64::CtxLayout::compute(&module, Vec::new()).unwrap();
    let ro = crate::x64::RodataConsts::default();

    let is_reg = |loc: Loc| matches!(loc, Loc::Gp(_) | Loc::Xmm(_));
    let count_reg_reg_moves = |ir: &IrFunc, alloc: &crate::x64::regalloc::AllocResult| -> usize {
        let mut m = 0usize;
        for bb in &ir.blocks {
            for ins in &bb.insts {
                if let (Some(r), Op::Copy(a)) = (ins.res, ins.op) {
                    let lr = alloc.locs[r.0 as usize];
                    let la = alloc.locs[a.0 as usize];
                    if is_reg(lr) && is_reg(la) && lr != la {
                        m += 1;
                    }
                }
            }
            let mut check = |target: u32, args: crate::x64::ir::ValRange| {
                for (&p, &a) in ir.blocks[target as usize]
                    .params
                    .iter()
                    .zip(ir.pool_slice(args))
                {
                    let lp = alloc.locs[p.0 as usize];
                    let la = alloc.locs[a.0 as usize];
                    if is_reg(lp) && is_reg(la) && lp != la {
                        m += 1;
                    }
                }
            };
            match bb.term {
                Term::Jump { target, args } => check(target.0, args),
                Term::BranchIf {
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                    ..
                }
                | Term::CmpBranch {
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                    ..
                } => {
                    check(then_bb.0, then_args);
                    check(else_bb.0, else_args);
                }
                Term::BrTable { table_idx, .. } => {
                    for &(t, a) in &ir.br_tables[table_idx as usize].unique_edges {
                        check(t.0, a);
                    }
                }
                _ => {}
            }
        }
        m
    };

    let mut irs: Vec<_> = (0..4)
        .map(|fi| lower_wasm_to_ir(val.decoded(), &module, fi).unwrap())
        .collect();
    let effects = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    let mut total_uncoal_moves = 0usize;
    let mut total_coal_moves = 0usize;
    let mut total_uncoal_bytes = 0usize;
    let mut total_coal_bytes = 0usize;
    for (fi, ir) in irs.iter().enumerate().skip(2) {
        let base_cfg = AllocConfig {
            allow_r12: true,
            allow_r13: true,
            allow_r14: true,
            coalesce_joins: false,
            ..AllocConfig::default()
        }
        .for_function(ir);
        let coal_cfg = AllocConfig {
            coalesce_joins: true,
            ..base_cfg
        };
        let a_no = allocate_with_config(ir, base_cfg, None).unwrap();
        let a_yes = allocate_with_config(ir, coal_cfg, None).unwrap();
        verify_alloc_with_config(ir, &a_no, base_cfg).unwrap();
        verify_alloc_with_config(ir, &a_yes, coal_cfg).unwrap();

        let m_no = count_reg_reg_moves(ir, &a_no);
        let m_yes = count_reg_reg_moves(ir, &a_yes);
        let code_no = lower_ir_to_x64(ir, &a_no, &module, &layout, &ro, TargetIsa::default())
            .unwrap()
            .code
            .len();
        let code_yes = lower_ir_to_x64(ir, &a_yes, &module, &layout, &ro, TargetIsa::default())
            .unwrap()
            .code
            .len();
        assert!(
            m_yes <= m_no,
            "fn {fi}: coalescing must never increase reg-reg edge/copy moves ({m_yes} > {m_no})"
        );
        total_uncoal_moves += m_no;
        total_coal_moves += m_yes;
        total_uncoal_bytes += code_no;
        total_coal_bytes += code_yes;
    }
    assert!(
        total_coal_moves < total_uncoal_moves,
        "copy/move coalescing must strictly reduce reg-reg edge moves (uncoal={total_uncoal_moves}, coal={total_coal_moves}, bytes {total_uncoal_bytes} -> {total_coal_bytes})"
    );
    assert!(
        total_coal_bytes < total_uncoal_bytes,
        "copy/move coalescing must reduce emitted machine code bytes ({total_uncoal_bytes} -> {total_coal_bytes})"
    );

    // 3. `x64-inc` cold-vs-warm byte-identical ELF parity!
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-coalesce-inc");
    let cache_dir = root.0.join("x64-inc");
    let opts = X64CompileOptions {
        opt: true,
        verify: true,
        inc_cache_dir: Some(cache_dir),
        cache_key_salt: Some([0x77u8; 32]),
        ..Default::default()
    };
    let cold_so = compile_wasm_to_x64_so(&wasm, &opts).unwrap();
    let warm_so = compile_wasm_to_x64_so(&wasm, &opts).unwrap();
    assert_eq!(
        cold_so, warm_so,
        "x64-inc cold vs warm ELF with copy/move coalescing must be byte-identical"
    );

    // 4. Native x86-64 differential oracle parity!
    let expected_gp = |n: i32| -> u64 {
        let (mut a, mut b, mut c) = (17i32, 29i32, 43i32);
        for i in 0..n {
            match (i as u32) % 6 {
                0 => {
                    let arg0 = b & 0x7fff;
                    a = arg0.wrapping_mul(3) ^ c.wrapping_add(7);
                    b = b.wrapping_add(c);
                    c ^= 5;
                }
                1 => {
                    a = a.wrapping_add(b) ^ i;
                    b = b.wrapping_add(3);
                    c = c.wrapping_add(a);
                }
                2 => {
                    a = a.wrapping_sub(c).wrapping_add(9);
                    b ^= i;
                    c = c.wrapping_sub(1);
                }
                3 => {
                    a = a.wrapping_mul(3).wrapping_add(1);
                    b = b.wrapping_sub(a);
                    c ^= 11;
                }
                4 => {
                    a ^= c;
                    b = b.wrapping_add(13);
                    c = c.wrapping_add(i);
                }
                _ => {
                    a = a.wrapping_add(7);
                    b ^= c;
                    c = c.wrapping_mul(5).wrapping_add(3);
                }
            }
        }
        u64::from((a ^ b).wrapping_add(c) as u32)
    };
    let expected_fp = |n: i32| -> u64 {
        let (mut a, mut b, mut c) = (1.25f64, 2.5f64, 0.75f64);
        for i in 0..n {
            match (i as u32) % 6 {
                0 => {
                    a = (b + c) * 0.5 + 0.125;
                    b += 0.5;
                    c *= 0.5;
                }
                1 => {
                    a = (a + b) * 0.5;
                    b -= c;
                    c += 0.25;
                }
                2 => {
                    a -= c;
                    b = (b + a) * 0.5;
                    c *= 1.125;
                }
                3 => {
                    a = (a + c) * 0.75;
                    b += 0.5;
                    c = (c + a) * 0.5;
                }
                4 => {
                    a = a * 0.5 + b;
                    b = b * 0.5 + c;
                    c = c * 0.5 + a;
                }
                _ => {
                    a += 0.125;
                    b *= 0.75;
                    c -= 0.125;
                }
            }
        }
        (a + b + c).to_bits()
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::fmt::Write as _;
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let so_path = root.0.join("coalesce.so");
        std::fs::write(&so_path, &cold_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin_buf = String::new();
        let mut expected_out = String::from("NEW_OK\n");
        for n in [0i32, 1, 7, 50, 200] {
            writeln!(stdin_buf, "call gp_phi_loop {:x}", n as u32).unwrap();
            writeln!(expected_out, "CALL 0 {:016x} 0 0", expected_gp(n)).unwrap();
            writeln!(stdin_buf, "call fp_phi_loop {:x}", n as u32).unwrap();
            writeln!(expected_out, "CALL 0 {:016x} 0 0", expected_fp(n)).unwrap();
        }
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin_buf.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "coalesce driver failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected_out);
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (expected_gp(10), expected_fp(10));
}

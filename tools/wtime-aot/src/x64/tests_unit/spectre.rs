use super::*;

#[test]
fn x64_spectre_mitigations_emit_fences_and_separate_incremental_cache_keys() {
    let wasm = spectre_mitigations_wasm();
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-spectre");
    for spectre_mitigations in [false, true] {
        let opts = X64CompileOptions {
            spectre_mitigations,
            verify: true,
            inc_cache_dir: Some(root.0.clone()),
            cache_key_salt: Some([0x42; 32]),
            ..Default::default()
        };
        let image = compile_wasm_to_x64_so(&wasm, &opts).unwrap();
        // The second ELF64 program header describes the executable .text segment.
        let read_u64 = |off| u64::from_le_bytes(image[off..off + 8].try_into().unwrap()) as usize;
        let ph = read_u64(32) + 56;
        let text_off = read_u64(ph + 8);
        let text_len = read_u64(ph + 32);
        let text = &image[text_off..text_off + text_len];
        assert_eq!(
            text.windows(3).any(|bytes| bytes == [0x0f, 0xae, 0xe8]),
            spectre_mitigations
        );
        assert_eq!(compile_wasm_to_x64_so(&wasm, &opts).unwrap(), image);

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let path = root.0.join(format!("spectre-{spectre_mitigations}.so"));
            std::fs::write(&path, image).unwrap();
            let mut child = Command::new(driver)
                .arg(path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"call run 0\ncall run 1\ncall run 5\ncall run 6\ncall run 10000\n")
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                "NEW_OK\n\
                 CALL 0 0000000000000000 0 0\n\
                 CALL 0 0000000000000008 0 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n\
                 CALL 1 deadbeefcafebabe 2 0\n"
            );
        }
    }
    // Each ABI hash yields a separate base file even with identical Wasm and salt.
    let cache_entries = std::fs::read_dir(root.0.join("x64-inc"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .count();
    assert_eq!(cache_entries, 2);
}

#[test]
fn x64_spectre_bulk_helpers_and_drop_scrub() {
    let wasm = spectre_bulk_and_scrub_wasm();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-spectre-bulk");
    let has_lfence = |bytes: &[u8]| bytes.windows(3).any(|w| w == [0x0f, 0xae, 0xe8]);
    let has_rep_stosb = |bytes: &[u8]| bytes.windows(2).any(|w| w == [0xf3, 0xaa]);

    // Check individual bulk helper codegen directly for lfence presence/absence.
    for spectre in [false, true] {
        let mc = crate::x64::runtime::emit_helper_mem_copy(false, false, spectre).unwrap();
        let mf = crate::x64::runtime::emit_helper_mem_fill(false, false, spectre).unwrap();
        assert_eq!(has_lfence(&mc.code), spectre);
        assert_eq!(has_lfence(&mf.code), spectre);
    }

    // Check full module helpers + wtime_aot_drop scrub codegen + native Linux x86_64 execution.
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(validated.decoded()).unwrap();
    for spectre in [false, true] {
        let layout = CtxLayout::compute(&module, Vec::new())
            .unwrap()
            .with_spectre_mitigations(spectre);
        let ro = crate::x64::RodataConsts::default();
        let tables = crate::x64::runtime::RuntimeTables::default();
        let helpers = crate::x64::runtime::emit_all_helpers(
            &module,
            &layout,
            &ro,
            &tables,
            crate::x64::runtime::RuntimeTestHooks::default(),
        )
        .unwrap();
        for id in [
            crate::x64::HELPER_MEM_COPY,
            crate::x64::HELPER_MEM_FILL,
            crate::x64::HELPER_EXTRA_MEM_COPY,
            crate::x64::HELPER_EXTRA_MEM_FILL,
            crate::x64::HELPER_MEM_INIT,
            crate::x64::HELPER_TABLE_INIT,
            crate::x64::HELPER_TABLE_COPY,
            crate::x64::HELPER_TABLE_GROW,
            crate::x64::HELPER_TABLE_FILL,
        ] {
            assert_eq!(
                has_lfence(&helpers[id as usize].code),
                spectre,
                "helper {id} lfence mismatch for spectre={spectre}"
            );
        }
        let exports = crate::x64::runtime::emit_all_exports(
            &module,
            &layout,
            &ro,
            &tables,
            TargetIsa::default(),
            crate::x64::runtime::RuntimeTestHooks::default(),
        )
        .unwrap();
        // EXPORT_NAMES[5] == "wtime_aot_drop", EXPORT_NAMES[4] == "wtime_aot_new"
        let drop_code = &exports[5].code;
        assert_eq!(has_lfence(drop_code), spectre);
        assert_eq!(has_rep_stosb(drop_code), spectre);
        let new_code = &exports[4].code;
        assert_eq!(has_lfence(new_code), spectre);
        assert_eq!(has_rep_stosb(new_code), spectre);

        let image = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                spectre_mitigations: spectre,
                verify: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(image.starts_with(b"\x7fELF"));

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let path = root.0.join(format!("spectre-bulk-{spectre}.so"));
            std::fs::write(&path, image).unwrap();
            let mut child = Command::new(driver)
                .arg(path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(
                    b"call run 0\ncall run 1\ncall run 2\ncall run 3\ncall run 4\ncall run 5\ncall run 6\n",
                )
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                "NEW_OK\n\
                 CALL 0 0000000000000151 0 0\n\
                 CALL 0 0000000000000063 0 0\n\
                 CALL 1 deadbeefcafebabe 2 0\n\
                 CALL 1 deadbeefcafebabe 2 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n\
                 CALL 1 deadbeefcafebabe 2 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n"
            );
        }
    }
}

#[test]
fn x64_spectre_branchless_slh_bitwise_bce_and_dual_pinned_globals() {
    // 1. Pure memory load/store function with min_pages == 1 under `--spectre-mitigations`:
    //    must emit branchless `sbb` clamping without `lfence` in the guest body, and preserve
    //    both valid accesses and OOB traps.
    let mem_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]), // fixed 1-page memory
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(
            &[],
            &[
                0x20, 0, 0x41, 123, 0x36, 2, 0, // mem[arg] = 123
                0x20, 0, 0x28, 2, 0, // return mem[arg]
            ],
        )]),
    ]);
    let validated =
        wtime_validate::validate(&mem_wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let module = admit_x64_module(validated.decoded()).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new())
        .unwrap()
        .with_spectre_mitigations(true);
    let mut ir = crate::x64::ir::lower_wasm_to_ir(validated.decoded(), &module, 0).unwrap();
    let eff =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    let mut sc = crate::x64::opt::Stage2Scratch::default();
    crate::x64::opt::optimize_func_stage2_with_options(&mut ir, &module, &eff, true, None, &mut sc)
        .unwrap();
    verify_ir(&ir, &module).unwrap();
    // Under Spectre hardening, loads/stores must remain `checked: false` (never BCE-elided).
    assert!(
        ir.blocks.iter().all(|b| b.insts.iter().all(|i| !matches!(
            i.op,
            Op::Load { checked: true, .. } | Op::Store { checked: true, .. }
        ))),
        "spectre mode must not mark loads/stores checked"
    );
    let cfg = crate::x64::regalloc::AllocConfig {
        allow_r12: layout.pinned_global.is_none(),
        allow_r13: layout.fixed_mem_bytes.is_some() && layout.pinned_global_2.is_none(),
        has_bmi2: false,
        allow_xmm16_31: false,
        ..Default::default()
    };
    let alloc = crate::x64::regalloc::allocate_with_config(&ir, cfg, None).unwrap();
    let asm = crate::x64::lower::lower_ir_to_x64(
        &ir,
        &alloc,
        &module,
        &layout,
        &crate::x64::RodataConsts::default(),
        TargetIsa::default(),
    )
    .unwrap();
    assert!(
        !asm.code.windows(3).any(|w| w == [0x0f, 0xae, 0xe8]),
        "pure mem load/store under Spectre SLH must not emit lfence"
    );
    assert!(
        asm.code.windows(3).any(|w| w == [0x4d, 0x19, 0xdb]),
        "pure mem load/store under Spectre SLH must emit sbb r11, r11"
    );

    // 2. Bitwise mask + multiply + unsigned min_u clamp BCE (default unhardened mode):
    //    `mem[((x & 0xff) * 12) + 0]` and `mem[(min_u(x, 1000) << 2) + 0]` both fit inside
    //    the 64 KiB fixed memory, so Stage 2 must prove `checked: true` statically!
    let bce_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(
            &[(1, 0x7f)],
            &[
                // local 1 = (arg & 255) * 12
                0x20, 0, 0x41, 0xff, 0x01, 0x71, 0x41, 12, 0x6c, 0x21, 1,
                // load mem[local 1]
                0x20, 1, 0x28, 2, 0, // min_u(arg, 1000): select(arg, 1000, arg <u 1000)
                0x20, 0, 0x41, 0xe8, 0x07, 0x20, 0, 0x41, 0xe8, 0x07, 0x49, 0x1b,
                // << 2, load mem[...]
                0x41, 2, 0x74, 0x28, 2, 0, 0x6a, // add
            ],
        )]),
    ]);
    let val_bce =
        wtime_validate::validate(&bce_wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let mod_bce = admit_x64_module(val_bce.decoded()).unwrap();
    let mut ir_bce = crate::x64::ir::lower_wasm_to_ir(val_bce.decoded(), &mod_bce, 0).unwrap();
    let eff_bce =
        crate::x64::opt::compute_module_effects(std::slice::from_ref(&ir_bce), &mod_bce, None)
            .unwrap();
    crate::x64::opt::optimize_func_stage2(&mut ir_bce, &mod_bce, &eff_bce, None).unwrap();
    verify_ir(&ir_bce, &mod_bce).unwrap();
    let unchecked_loads = ir_bce
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::Load { checked: false, .. }))
        .count();
    assert_eq!(
        unchecked_loads, 0,
        "bitwise mul + min_u clamp loads must be statically BCE-proven checked: true"
    );

    // 3. Dual pinned globals (`R12` + `R13`) on a fixed-size memory module with 2 hot mutable globals.
    let mut gbody = Vec::new();
    for _ in 0..10 {
        gbody.extend_from_slice(&[0x23, 0, 0x20, 0, 0x6a, 0x24, 0]); // g0 += arg
        gbody.extend_from_slice(&[0x23, 1, 0x41, 1, 0x6a, 0x24, 1]); // g1 += 1
    }
    gbody.extend_from_slice(&[0x23, 0, 0x23, 1, 0x6a]);
    let g2_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        section(6, &[2, 0x7f, 1, 0x41, 5, 0x0b, 0x7f, 1, 0x41, 7, 0x0b]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[], &gbody)]),
    ]);
    let val_g2 =
        wtime_validate::validate(&g2_wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let mod_g2 = admit_x64_module(val_g2.decoded()).unwrap();
    assert!(
        mod_g2.pinned_global.is_some() && mod_g2.pinned_global_2.is_some(),
        "expected both pinned_global and pinned_global_2 to be assigned on fixed-size memory: {:?} / {:?}",
        mod_g2.pinned_global,
        mod_g2.pinned_global_2
    );
    assert_ne!(mod_g2.pinned_global, mod_g2.pinned_global_2);
    let so = compile_wasm_to_x64_so(
        &g2_wasm,
        &X64CompileOptions {
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-dual-pin");
        let path = root.0.join("g2.so");
        std::fs::write(&path, so).unwrap();
        let mut child = Command::new(driver)
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 3\ncall run a\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            "NEW_OK\nCALL 0 0000000000000034 0 0\nCALL 0 00000000000000a2 0 0\n"
        );
    }
}

#[test]
fn x64_audit_spectre_dropped_load_oob_and_remat_addr_select() {
    // 1) Dropped OOB load coalesced with an in-bounds load MUST still trap TRAP_OOB under
    //    `--spectre-mitigations` (even though Pass 2 coalesced BoundsCheck and Pass 3 DCE removed the load!).
    let mut f_oob = vec![
        0x20, 0, 0x28, 0x02, 0x00, // i32.load offset=0 (in-bounds at p=0)
        0x20, 0, 0x28, 0x02, // i32.load offset=100000 (MUST trap OOB!)
    ];
    leb_u32(&mut f_oob, 100_000);
    f_oob.push(0x1a); // drop

    // 2) `Loc::RematAddr` `base_reg` preservation in `Op::Select` and `Op::CmpSelect`:
    //    Pack `base = arg & 0xffff` (local 1) and `fallback = arg >> 16` (local 2) so the 1-arg
    //    oracle driver can invoke `sel` directly. Create high GP pressure so `base + 16` is
    //    allocated `Loc::RematAddr { base_reg, disp: 16 }`, then select `(base <u 100 ? base + 16 : fb)`
    //    and `(fb & 1 ? base + 32 : fb)` where `base` dies at the select and `r` can reuse `base_reg`!
    let mut f_sel = vec![
        // local 1 = arg & 0xffff (base)
        0x20, 0, 0x41, 0xff, 0xff, 0x03, 0x71, 0x21, 1,
        // local 2 = arg >>u 16 (fallback)
        0x20, 0, 0x41, 16, 0x76, 0x21, 2,
    ];
    // 12 live non-remat values derived from `fallback` (local 2) so GP regs are saturated:
    for k in 0u8..12 {
        f_sel.extend_from_slice(&[0x20, 2, 0x41, 2 * k + 3, 0x6c, 0x21, k + 3]);
    }
    // `s1 = select(base + 16, fallback, base <u 100)` (`Op::CmpSelect`),
    // `s2 = select(base + 32, fallback, (fallback & 1))` (`Op::Select`).
    f_sel.extend_from_slice(&[
        0x20, 1, 0x41, 16, 0x6a, // base + 16
        0x20, 2, // fallback
        0x20, 1, 0x41, 0xe4, 0x00, 0x49, // base <u 100
        0x1b, // select -> CmpSelect
        0x20, 1, 0x41, 32, 0x6a, // base + 32
        0x20, 2, // fallback
        0x20, 2, 0x41, 1, 0x71, // fallback & 1
        0x1b, // select -> Select
        0x6a, // s1 + s2
    ]);
    for k in 0u8..12 {
        f_sel.extend_from_slice(&[0x20, k + 3, 0x6a]);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x00, 1]), // 1 page (65,536 B)
        export_sec(&[("oob", 0, 0), ("sel", 0, 1)]),
        code_sec(&[enc_body(&[], &f_oob), enc_body(&[(14, 0x7f)], &f_sel)]),
    ]);

    let so_spectre = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            spectre_mitigations: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_default = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_spectre, so_default);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-audit-fixes");
        let expected_sel = |base: i32, fb: i32| -> u64 {
            let s1 = if (base as u32) < 100 {
                base.wrapping_add(16)
            } else {
                fb
            };
            let s2 = if (fb & 1) != 0 {
                base.wrapping_add(32)
            } else {
                fb
            };
            let mut acc = s1.wrapping_add(s2);
            for k in 0i32..12 {
                acc = acc.wrapping_add(fb.wrapping_mul(2 * k + 3));
            }
            acc as u32 as u64
        };
        for (name, bytes) in [("spectre.so", &so_spectre), ("default.so", &so_default)] {
            let p = root.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            let mut child = Command::new(driver)
                .arg(&p)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let arg1 = (999u32 << 16) | 10u32;
            let arg2 = (998u32 << 16) | 200u32;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(format!("call sel {arg1:x}\ncall sel {arg2:x}\ncall oob 0\n").as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                format!(
                    "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe 2 0\n",
                    expected_sel(10, 999),
                    expected_sel(200, 998),
                ),
                "mismatch on {name}"
            );
        }
    }
}

#[test]
fn x64_vidx_shell_hash_isolates_spectre_and_size_modes_and_stack_scrub_survives_fault() {
    let wasm = spectre_mitigations_wasm();
    let salt = [0x5au8; 32];
    let isa = crate::x64::lower::TargetIsa::default();
    let (h_default, _) = crate::x64::inc_cache::scan_wasm_shell_and_body_spans(
        &wasm,
        &salt,
        isa,
        true,
        false,
        false,
        true,
        crate::x64::module::X64Target::Cdylib,
    )
    .expect("default vidx shell scan");
    let (h_spectre, _) = crate::x64::inc_cache::scan_wasm_shell_and_body_spans(
        &wasm,
        &salt,
        isa,
        true,
        false,
        true,
        true,
        crate::x64::module::X64Target::Cdylib,
    )
    .expect("spectre vidx shell scan");
    let (h_size, _) = crate::x64::inc_cache::scan_wasm_shell_and_body_spans(
        &wasm,
        &salt,
        isa,
        true,
        true,
        false,
        true,
        crate::x64::module::X64Target::Cdylib,
    )
    .expect("size vidx shell scan");
    assert_ne!(h_default, h_spectre, ".vidx must isolate spectre mode");
    assert_ne!(h_default, h_size, ".vidx must isolate optimize_for_size");
    assert_ne!(h_spectre, h_size, ".vidx must isolate spectre vs size");

    // Verify guest-stack mprotect failure under --spectre-mitigations skips scrubbing PROT_NONE
    // (because OFF_GUEST_STACK_TOP is still zero) and returns cleanly without SIGSEGV.
    let fault_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            spectre_mitigations: true,
            hooks: crate::x64::runtime::RuntimeTestHooks {
                syscall_fault: crate::x64::runtime::SyscallFault::FailMprotectAt(
                    crate::x64::runtime::MprotectSite::GuestStack,
                ),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("compile spectre guest-stack fault test");
    // Also verify AArch64 Cdylib compilation with guest-stack scrubbing emits cleanly.
    let a64_spectre = crate::aarch64::compile_wasm_to_aarch64_so(
        &wasm,
        &crate::aarch64::A64CompileOptions {
            spectre_mitigations: true,
            ..Default::default()
        },
    )
    .expect("compile aarch64 spectre guest-stack scrub");
    assert!(!a64_spectre.is_empty());

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = fault_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = crate::x64::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-spectre-stack-fault");
        let p = root.0.join("fault.so");
        std::fs::write(&p, &fault_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&p)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(err) = child.stdin.take().unwrap().write_all(b"call run 0\n") {
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe,
                "unexpected stdin write error: {err}"
            );
        }
        let out = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&out.stdout).unwrap();
        assert!(
            stdout.contains("NEW_FAIL") || !out.status.success(),
            "expected wtime_aot_new failure on injected guest-stack mprotect fault, got:\n{stdout}"
        );
        // Must exit cleanly with an error code (not killed by SIGSEGV / signal).
        assert!(
            out.status.code().is_some(),
            "guest-stack mprotect fault under --spectre-mitigations crashed with signal: {:?}",
            out.status
        );
    }
}

#[test]
fn store_cdylib_spectre_mitigations_emit_barriers_and_inc_parity() {
    let wasm = spectre_mitigations_wasm();
    let has_lfence = |bytes: &[u8]| bytes.windows(3).any(|w| w == [0x0f, 0xae, 0xe8]);
    let has_a64_barrier = |bytes: &[u8]| {
        const DSB_NSH: [u8; 4] = 0xd503_379fu32.to_le_bytes();
        const ISB: [u8; 4] = 0xd503_3fdfu32.to_le_bytes();
        bytes
            .windows(8)
            .any(|w| w[0..4] == DSB_NSH && w[4..8] == ISB)
    };

    let x64_cache = crate::build::create_fresh_test_root("wtime-aot-store-spectre-x64-inc");
    let a64_cache = crate::build::create_fresh_test_root("wtime-aot-store-spectre-a64-inc");
    let mut x64_imgs = Vec::new();
    let mut a64_imgs = Vec::new();

    for spectre in [false, true] {
        let x64_cold = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                target: crate::x64::module::X64Target::StoreCdylib,
                opt: true,
                verify: true,
                spectre_mitigations: spectre,
                jobs: 1,
                ..Default::default()
            },
        )
        .expect("x64 StoreCdylib compile");
        assert_eq!(
            has_lfence(&x64_cold),
            spectre,
            "x64 StoreCdylib lfence presence mismatch for spectre={spectre}"
        );
        let x64_inc_opts = X64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            opt: true,
            verify: true,
            spectre_mitigations: spectre,
            jobs: 1,
            inc_cache_dir: Some(x64_cache.0.clone()),
            cache_key_salt: Some([0x55; 32]),
            ..Default::default()
        };
        assert_eq!(
            compile_wasm_to_x64_so(&wasm, &x64_inc_opts).unwrap(),
            x64_cold,
            "x64 StoreCdylib cold vs warm inc parity (spectre={spectre})"
        );
        assert_eq!(
            compile_wasm_to_x64_so(&wasm, &x64_inc_opts).unwrap(),
            x64_cold,
            "x64 StoreCdylib cold vs hit inc parity (spectre={spectre})"
        );
        x64_imgs.push(x64_cold);

        let a64_cold = crate::aarch64::compile_wasm_to_aarch64_so(
            &wasm,
            &crate::aarch64::A64CompileOptions {
                target: crate::x64::module::X64Target::StoreCdylib,
                optimize: true,
                verify: true,
                spectre_mitigations: spectre,
                jobs: 1,
                ..Default::default()
            },
        )
        .expect("aarch64 StoreCdylib compile");
        assert_eq!(
            has_a64_barrier(&a64_cold),
            spectre,
            "aarch64 StoreCdylib dsb+isb presence mismatch for spectre={spectre}"
        );
        let a64_inc_opts = crate::aarch64::A64CompileOptions {
            target: crate::x64::module::X64Target::StoreCdylib,
            optimize: true,
            verify: true,
            spectre_mitigations: spectre,
            jobs: 1,
            inc_cache_dir: Some(a64_cache.0.clone()),
            gen_fingerprint: [0x55; 32],
            ..Default::default()
        };
        assert_eq!(
            crate::aarch64::compile_wasm_to_aarch64_so(&wasm, &a64_inc_opts).unwrap(),
            a64_cold,
            "aarch64 StoreCdylib cold vs warm inc parity (spectre={spectre})"
        );
        assert_eq!(
            crate::aarch64::compile_wasm_to_aarch64_so(&wasm, &a64_inc_opts).unwrap(),
            a64_cold,
            "aarch64 StoreCdylib cold vs hit inc parity (spectre={spectre})"
        );
        a64_imgs.push(a64_cold);
    }

    assert_ne!(x64_imgs[0], x64_imgs[1]);
    assert_ne!(a64_imgs[0], a64_imgs[1]);
}

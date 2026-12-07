use super::*;

// ---- 1. Byte-level `asm.rs` unit tests (§4.3.1) ----

#[test]
#[should_panic(expected = "RSP")]
fn asm_rejects_rsp_as_sib_index() {
    let _ = Mem::indexed(Gp::R14, Gp::Rsp, 1, 0);
}

#[test]
#[should_panic(expected = "power of two")]
fn asm_rejects_zero_align_local_rodata() {
    let mut a = Asm::new();
    let _ = a.add_local_rodata(0, &[1, 2, 3, 4]);
}

#[test]
#[should_panic(expected = "power of two")]
fn asm_rejects_non_pow2_align_local_rodata() {
    let mut a = Asm::new();
    let _ = a.add_local_rodata(3, &[1, 2, 3]);
}

#[test]
fn small_test_masks_select_the_byte_register_and_preserve_the_sign_boundary() {
    for wide in [false, true] {
        for (reg, mask, bytes) in [
            (Gp::Rax, 0, &[0xa8, 0][..]),
            (Gp::Rcx, 1, &[0xf6, 0xc1, 1]),
            (Gp::Rsp, 1, &[0x40, 0xf6, 0xc4, 1]),
            (Gp::Rdi, 127, &[0x40, 0xf6, 0xc7, 127]),
            (Gp::R8, 127, &[0x41, 0xf6, 0xc0, 127]),
        ] {
            let mut a = Asm::new();
            a.test_ri(wide, reg, mask);
            assert_eq!(a.code, bytes);
        }
        let mut a = Asm::new();
        a.test_ri(wide, Gp::R8, 128);
        assert_eq!(
            a.code,
            [if wide { 0x49 } else { 0x41 }, 0xf7, 0xc0, 128, 0, 0, 0]
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn native_immediate_test_flags_match_full_width() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let mut a = Asm::new();
    let fail = a.new_label();
    for wide in [false, true] {
        for mask in [0, 1, 63, 127, 128, -1] {
            for value in [0u64, 1, 3, 0x80, 0x81, 1 << 31, 1 << 63, u64::MAX] {
                let result = value & mask as u64 & if wide { u64::MAX } else { u32::MAX as u64 };
                a.mov_ri64(Gp::Rdi, value);
                a.test_ri(wide, Gp::Rdi, mask);
                for (condition, expected) in [
                    (Cond::E, result == 0),
                    (Cond::P, (result as u8).count_ones().is_multiple_of(2)),
                    (Cond::S, result & (1 << if wide { 63 } else { 31 }) != 0),
                    (Cond::B, false),
                    (Cond::O, false),
                ] {
                    a.jcc(
                        if expected {
                            condition.invert()
                        } else {
                            condition
                        },
                        fail,
                    );
                }
            }
        }
    }
    a.mov_ri32(Gp::Rdi, 0);
    let finish = a.new_label();
    a.jmp(finish);
    a.bind(fail);
    a.mov_ri32(Gp::Rdi, 1);
    a.bind(finish);
    a.mov_ri32(Gp::Rax, 60); // Linux x86-64 exit(status).
    a.syscall();
    a.finish_labels().unwrap();
    let elf = crate::x64::elf::ElfExecLayout::plan(0)
        .unwrap()
        .emit(&[], &a.code, 0)
        .unwrap();
    let root = crate::build::create_fresh_test_root("wtime-aot-test-flags");
    let executable = root.0.join("test-flags");
    crate::build::assert_inside_test_root(&root.0, &executable);
    fs::write(&executable, elf).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(Command::new(executable).status().unwrap().success());
}

#[test]
fn cmp_memory_immediate_widths_and_displacements() {
    let mut a = Asm::new();
    a.cmp_mi(false, Mem::base(Gp::Rsp), 0);
    assert_eq!(a.code, [0x83, 0x3c, 0x24, 0]);
    a.code.clear();
    a.cmp_mi(true, Mem::base_disp(Gp::R12, 128), i32::MIN);
    assert_eq!(a.code, [0x49, 0x81, 0xbc, 0x24, 128, 0, 0, 0, 0, 0, 0, 128]);
}

#[test]
fn asm_byte_level_encodings() {
    // R12 as valid SIB index: `mov rax, [r14 + r12*4]` -> 4b 8b 04 a6
    let mut a = Asm::new();
    a.mov_rm(true, Gp::Rax, Mem::indexed(Gp::R14, Gp::R12, 4, 0));
    assert_eq!(a.code, [0x4b, 0x8b, 0x04, 0xa6]);

    // Rbp / R13 zero-disp MUST emit mod=0x40 + disp8=0:
    // `mov rax, [rbp]` -> 48 8b 45 00; `mov rax, [r13]` -> 49 8b 45 00
    let mut a = Asm::new();
    a.mov_rm(true, Gp::Rax, Mem::base(Gp::Rbp));
    assert_eq!(a.code, [0x48, 0x8b, 0x45, 0x00]);
    let mut a = Asm::new();
    a.mov_rm(true, Gp::Rax, Mem::base(Gp::R13));
    assert_eq!(a.code, [0x49, 0x8b, 0x45, 0x00]);

    // Forced REX (0x40) on Spl/Bpl/Sil/Dil for 8-bit register ops:
    let mut a = Asm::new();
    a.movzx_rr8(Gp::Rax, Gp::Rdi); // movzx eax, dil -> 40 0f b6 c7
    assert_eq!(a.code, [0x40, 0x0f, 0xb6, 0xc7]);
    let mut a = Asm::new();
    a.movzx_rr8(Gp::Rax, Gp::Rsi); // movzx eax, sil -> 40 0f b6 c6
    assert_eq!(a.code, [0x40, 0x0f, 0xb6, 0xc6]);
    let mut a = Asm::new();
    a.mov_mr8(Mem::base(Gp::Rax), Gp::Rbp); // mov [rax], bpl -> 40 88 28
    assert_eq!(a.code, [0x40, 0x88, 0x28]);
    let mut a = Asm::new();
    a.setcc(Cond::E, Gp::Rdi); // sete dil -> 40 0f 94 c7
    assert_eq!(a.code, [0x40, 0x0f, 0x94, 0xc7]);

    // SSE4.1 pextrq / pinsrq / roundss / roundsd:
    let mut a = Asm::new();
    a.pextrq(Gp::Rax, Xmm::Xmm0, 1); // 66 48 0f 3a 16 c0 01
    assert_eq!(a.code, [0x66, 0x48, 0x0f, 0x3a, 0x16, 0xc0, 0x01]);
    let mut a = Asm::new();
    a.pinsrq(Xmm::Xmm1, Gp::R8, 1); // 66 49 0f 3a 22 c8 01
    assert_eq!(a.code, [0x66, 0x49, 0x0f, 0x3a, 0x22, 0xc8, 0x01]);
    let mut a = Asm::new();
    a.roundss(Xmm::Xmm0, Xmm::Xmm1, 0x09); // 66 0f 3a 0a c1 09
    assert_eq!(a.code, [0x66, 0x0f, 0x3a, 0x0a, 0xc1, 0x09]);
    let mut a = Asm::new();
    a.roundsd(Xmm::Xmm8, Xmm::Xmm9, 0x0b); // 66 45 0f 3a 0b c1 0b
    assert_eq!(a.code, [0x66, 0x45, 0x0f, 0x3a, 0x0b, 0xc1, 0x0b]);

    // Portable bsr / bsf:
    let mut a = Asm::new();
    a.bsr(false, Gp::Rax, Gp::Rcx); // 0f bd c1
    assert_eq!(a.code, [0x0f, 0xbd, 0xc1]);
    let mut a = Asm::new();
    a.bsf(true, Gp::R8, Gp::R9); // 4d 0f bc c1
    assert_eq!(a.code, [0x4d, 0x0f, 0xbc, 0xc1]);

    // CPUID, RDSSPQ (`F3 48 0F 1E C8` / `F3 49 0F 1E C8`), STMXCSR / LDMXCSR:
    let mut a = Asm::new();
    a.cpuid();
    assert_eq!(a.code, [0x0f, 0xa2]);
    let mut a = Asm::new();
    a.rdsspq(Gp::Rax);
    assert_eq!(a.code, [0xf3, 0x48, 0x0f, 0x1e, 0xc8]);
    let mut a = Asm::new();
    a.rdsspq(Gp::R8);
    assert_eq!(a.code, [0xf3, 0x49, 0x0f, 0x1e, 0xc8]);
    let mut a = Asm::new();
    a.stmxcsr(Mem::base(Gp::Rsp)); // 0f ae 1c 24
    assert_eq!(a.code, [0x0f, 0xae, 0x1c, 0x24]);
    let mut a = Asm::new();
    a.ldmxcsr(Mem::base(Gp::Rsp)); // 0f ae 14 24
    assert_eq!(a.code, [0x0f, 0xae, 0x14, 0x24]);

    // Track 2 additions: test_ri, adc_ri8, shrd_cl, xgetbv, vzeroupper, 256-bit AVX2 VEX, lea_rip_label
    let mut a = Asm::new();
    a.test_ri(false, Gp::Rbp, 8);
    assert_eq!(a.code, [0x40, 0xf6, 0xc5, 0x08]);
    let mut a = Asm::new();
    a.test_ri(true, Gp::R12, 1);
    assert_eq!(a.code, [0x41, 0xf6, 0xc4, 0x01]);
    let mut a = Asm::new();
    a.adc_ri8(true, Gp::Rdx, 0);
    assert_eq!(a.code, [0x48, 0x83, 0xd2, 0x00]);
    let mut a = Asm::new();
    a.shrd_cl(true, Gp::Rax, Gp::Rdx);
    assert_eq!(a.code, [0x48, 0x0f, 0xad, 0xd0]);
    let mut a = Asm::new();
    a.xgetbv();
    assert_eq!(a.code, [0x0f, 0x01, 0xd0]);
    let mut a = Asm::new();
    a.vzeroupper();
    assert_eq!(a.code, [0xc5, 0xf8, 0x77]);
    let mut a = Asm::new();
    a.vmovdqu_ym(Xmm::Xmm8, Mem::base(Gp::R14));
    assert_eq!(a.code, [0xc4, 0x41, 0x7e, 0x6f, 0x06]);
    let mut a = Asm::new();
    a.vmovdqu_my(Mem::base_disp(Gp::Rdi, 32), Xmm::Xmm0);
    assert_eq!(a.code, [0xc4, 0xe1, 0x7e, 0x7f, 0x47, 0x20]);
    let mut a = Asm::new();
    a.vpbroadcastb_yx(Xmm::Xmm1, Xmm::Xmm0);
    assert_eq!(a.code, [0xc4, 0xe2, 0x7d, 0x78, 0xc8]);
    let mut a = Asm::new();
    a.vpxor_yyy(Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm2);
    assert_eq!(a.code, [0xc4, 0xe1, 0x6d, 0xef, 0xd2]);
    let mut a = Asm::new();
    a.vpsadbw_yym(Xmm::Xmm3, Xmm::Xmm1, Mem::base(Gp::Rax));
    assert_eq!(a.code, [0xc4, 0xe1, 0x75, 0xf6, 0x18]);
    let mut a = Asm::new();
    a.vpaddq_yyy(Xmm::Xmm2, Xmm::Xmm2, Xmm::Xmm3);
    assert_eq!(a.code, [0xc4, 0xe1, 0x6d, 0xd4, 0xd3]);
    let mut a = Asm::new();
    a.vextracti128_xy(Xmm::Xmm3, Xmm::Xmm2, 1);
    assert_eq!(a.code, [0xc4, 0xe3, 0x7d, 0x39, 0xd3, 0x01]);
    let mut a = Asm::new();
    let lbl = a.new_label();
    a.lea_rip_label(Gp::Rax, lbl);
    a.nop();
    a.bind(lbl);
    a.finish_labels().unwrap();
    assert_eq!(a.code, [0x48, 0x8d, 0x05, 0x01, 0x00, 0x00, 0x00, 0x90]);
}

// ---- 2. `elf.rs` SysV hash collision & validation unit tests (§4.3.2) ----

#[test]
fn elf_handles_sysv_hash_collision_and_validates_invariants() {
    // Construct two distinct names that collide modulo nbucket == 2 (or exact same elf_hash).
    // Even with nbucket = 2, two names with identical (hash % 2) share a chain in `.hash`!
    let names = ["sym_a", "sym_c"]; // 'a' = 97 (odd), 'c' = 99 (odd) -> both hash % 2 == 1!
    let layout = ElfLayout::plan(&names, 16).unwrap();
    let rodata = vec![0u8; 16];
    let text = vec![0xc3u8; 32];
    let defs = [
        ExportDef {
            name: "sym_a",
            text_off: 0,
            size: 16,
        },
        ExportDef {
            name: "sym_c",
            text_off: 16,
            size: 16,
        },
    ];
    let img = layout.emit(&rodata, &text, &defs).unwrap();
    assert_eq!(&img[0..4], b"\x7fELF");
    // Locate DT_HASH table and verify chain links symbol 2 -> symbol 1 -> 0.
    // Find .hash section header (index 2).
    let shoff = u64::from_le_bytes(img[40..48].try_into().unwrap()) as usize;
    let hash_off = u64::from_le_bytes(
        img[shoff + 2 * 64 + 24..shoff + 2 * 64 + 32]
            .try_into()
            .unwrap(),
    ) as usize;
    let nbucket = u32::from_le_bytes(img[hash_off..hash_off + 4].try_into().unwrap());
    let nchain = u32::from_le_bytes(img[hash_off + 4..hash_off + 8].try_into().unwrap());
    assert_eq!(nbucket, 2);
    assert_eq!(nchain, 3);
    let b0 = u32::from_le_bytes(img[hash_off + 8..hash_off + 12].try_into().unwrap());
    let b1 = u32::from_le_bytes(img[hash_off + 12..hash_off + 16].try_into().unwrap());
    let c0 = u32::from_le_bytes(img[hash_off + 16..hash_off + 20].try_into().unwrap());
    let c1 = u32::from_le_bytes(img[hash_off + 20..hash_off + 24].try_into().unwrap());
    let c2 = u32::from_le_bytes(img[hash_off + 24..hash_off + 28].try_into().unwrap());
    // Both symbols landed in bucket 1: head=2, chain[2]=1, chain[1]=0.
    assert_eq!(b0, 0);
    assert_eq!(b1, 2);
    assert_eq!((c0, c1, c2), (0, 0, 1));

    // Duplicate & empty names rejected.
    assert!(ElfLayout::plan(&["dup", "dup"], 0).is_err());
    assert!(ElfLayout::plan(&[""], 0).is_err());
    // Mismatched rodata length after plan rejected.
    let layout2 = ElfLayout::plan(&["f"], 16).unwrap();
    assert!(
        layout2
            .emit(
                &[0u8; 32],
                &[0xc3],
                &[ExportDef {
                    name: "f",
                    text_off: 0,
                    size: 1
                }]
            )
            .is_err()
    );
}

// ---- 3. `CtxLayout` 16 MiB cap unit test (§4.3.2) ----

#[test]
fn ctx_layout_enforces_16_mib_cap() {
    let make_mod = |n_v128_globals: usize, extern_len: u32| X64Module {
        imports: Vec::new(),
        func_type_idx: Vec::new(),
        func_canon_sig: Vec::new(),
        module_types: Vec::new(),
        globals: vec![(ValType::V128, true); n_v128_globals],
        global_inits: vec![X64ConstVal::V128([0; 16]); n_v128_globals],
        global_consts: vec![None; n_v128_globals],
        pinned_global: None,
        pinned_global_2: None,
        exported_globals: Vec::new(),
        exported_funcs: Vec::new(),
        ci_index: Default::default(),
        ci_sigs: Vec::new(),
        uses_dyn_ci: false,
        uses_call_ref: false,
        table_lens: if extern_len > 0 {
            vec![extern_len]
        } else {
            Vec::new()
        },
        table_is64: if extern_len > 0 {
            vec![false]
        } else {
            Vec::new()
        },
        mut_extern_tables: if extern_len > 0 {
            [(0, extern_len)].into_iter().collect()
        } else {
            Default::default()
        },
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

    // Exact boundary: CTX_HEADER_BYTES header + remaining 16-byte V128 globals = exactly 16 MiB.
    let max_v128 = (MAX_CTX_BYTES - crate::x64::CTX_HEADER_BYTES) / 16;
    let ok = CtxLayout::compute(&make_mod(max_v128, 0), Vec::new()).unwrap();
    assert_eq!(ok.total_bytes, MAX_CTX_BYTES);

    // One more global overflows the 16 MiB cap cleanly!
    let err = CtxLayout::compute(&make_mod(max_v128 + 1, 0), Vec::new());
    assert!(err.is_err(), "expected CtxLayout > 16 MiB to fail cleanly");

    // Also test overflow via externref table slots.
    let err_tbl = CtxLayout::compute(&make_mod(max_v128, 1), Vec::new());
    assert!(
        err_tbl.is_err(),
        "expected CtxLayout extern table overflow > 16 MiB to fail cleanly"
    );
}

// ---- 4. `CompileBudget` liveness scheduler contention tests (§4.3.3) ----

#[test]
fn liveness_scheduler_unblocks_waiting_worker_and_times_out_cleanly() {
    // (a) Waiting worker unblocks once competing guards drop.
    let budget = Arc::new(CompileBudget::new(Some(
        Instant::now() + Duration::from_secs(5),
    )));
    let n_fill = crate::x64::module::MAX_CONCURRENT_LIVENESS_BYTES / MAX_LIVENESS_BYTES;
    let mut held = Vec::with_capacity(n_fill);
    for _ in 0..n_fill {
        held.push(budget.reserve_liveness(MAX_LIVENESS_BYTES).unwrap());
    }
    let barrier = Arc::new(Barrier::new(2));
    let b2 = Arc::clone(&budget);
    let bar2 = Arc::clone(&barrier);
    let handle = std::thread::spawn(move || {
        bar2.wait();
        let guard = b2.reserve_liveness(MAX_LIVENESS_BYTES)?;
        drop(guard);
        Ok::<(), String>(())
    });
    barrier.wait();
    std::thread::sleep(Duration::from_millis(25));
    // Release one slot -> waiting worker MUST wake up and succeed.
    held.pop();
    handle
        .join()
        .unwrap()
        .expect("waiting worker should succeed after capacity released");
    drop(held);

    // (b) Waiting worker times out cleanly when deadline expires while capacity is held.
    let tight = Arc::new(CompileBudget::new(Some(
        Instant::now() + Duration::from_millis(60),
    )));
    let mut held2 = Vec::with_capacity(n_fill);
    for _ in 0..n_fill {
        held2.push(tight.reserve_liveness(MAX_LIVENESS_BYTES).unwrap());
    }
    let err = tight.reserve_liveness(MAX_LIVENESS_BYTES);
    assert!(
        err.is_err(),
        "expected timeout while waiting for liveness capacity"
    );
    assert!(err.err().unwrap().contains("time limit"));
    drop(held2);
}

// ---- 5. `emit_parallel_moves` invariants (§4.3.4) ----

#[test]
#[should_panic(expected = "distinct destinations")]
fn parallel_moves_rejects_duplicate_dst_even_with_self_move() {
    let mut a = Asm::new();
    emit_parallel_moves(
        &mut a,
        &[
            (MoveLoc::Gp(Gp::Rax), MoveLoc::Gp(Gp::Rax), Ty::I64),
            (MoveLoc::Gp(Gp::Rax), MoveLoc::Gp(Gp::Rcx), Ty::I64),
        ],
    );
}

#[test]
fn parallel_moves_emits_cycles_and_stack_swaps_cleanly() {
    let mut a = Asm::new();
    emit_parallel_moves(
        &mut a,
        &[
            (MoveLoc::Gp(Gp::Rax), MoveLoc::Gp(Gp::Rcx), Ty::I64),
            (MoveLoc::Gp(Gp::Rcx), MoveLoc::Gp(Gp::Rdx), Ty::I64),
            (MoveLoc::Gp(Gp::Rdx), MoveLoc::Gp(Gp::Rax), Ty::I64),
            (MoveLoc::Xmm(Xmm::Xmm0), MoveLoc::Xmm(Xmm::Xmm1), Ty::F64),
            (MoveLoc::Xmm(Xmm::Xmm1), MoveLoc::Xmm(Xmm::Xmm2), Ty::F64),
            (MoveLoc::Xmm(Xmm::Xmm2), MoveLoc::Xmm(Xmm::Xmm0), Ty::F64),
            (MoveLoc::Stack(0), MoveLoc::Stack(8), Ty::I64),
            (MoveLoc::Stack(8), MoveLoc::Stack(0), Ty::I64),
            (MoveLoc::Gp(Gp::R8), MoveLoc::Gp(Gp::R9), Ty::I32),
            (MoveLoc::Gp(Gp::Rsi), MoveLoc::Gp(Gp::R9), Ty::I32),
        ],
    );
    assert!(!a.code.is_empty());
}

// ---- Stage 2 Unit Tests: new asm encodings, Granlund–Montgomery magic div, opt.rs passes ----

#[test]
fn stage2_asm_encodings_and_magic_div_exhaustive() {
    // Verify Stage 2 memory-operand ALU & widening mul encodings byte-for-byte.
    let mut a = Asm::new();
    a.add_rm(false, Gp::Rax, Mem::base_disp(Gp::Rsp, 16));
    assert_eq!(a.code, [0x03, 0x44, 0x24, 0x10]);

    let mut a = Asm::new();
    a.sub_rm(true, Gp::R8, Mem::base_disp(Gp::Rsp, 8));
    assert_eq!(a.code, [0x4c, 0x2b, 0x44, 0x24, 0x08]);

    let mut a = Asm::new();
    a.and_rm(false, Gp::Rcx, Mem::base(Gp::Rax));
    assert_eq!(a.code, [0x23, 0x08]);

    let mut a = Asm::new();
    a.or_rm(false, Gp::Rdx, Mem::base(Gp::Rax));
    assert_eq!(a.code, [0x0b, 0x10]);

    let mut a = Asm::new();
    a.xor_rm(true, Gp::Rsi, Mem::base(Gp::Rax));
    assert_eq!(a.code, [0x48, 0x33, 0x30]);

    let mut a = Asm::new();
    a.imul_rm(true, Gp::R9, Mem::base_disp(Gp::R14, 32));
    assert_eq!(a.code, [0x4d, 0x0f, 0xaf, 0x4e, 0x20]);

    let mut a = Asm::new();
    a.mul_r(true, Gp::R10);
    assert_eq!(a.code, [0x49, 0xf7, 0xe2]);

    let mut a = Asm::new();
    a.imul1_r(true, Gp::R11);
    assert_eq!(a.code, [0x49, 0xf7, 0xeb]);

    // Exhaustive verification of 32-bit and 64-bit unsigned & signed Granlund–Montgomery magic constants.
    let u32_divs: &[u32] = &[
        3,
        5,
        6,
        7,
        9,
        10,
        11,
        12,
        13,
        14,
        15,
        17,
        19,
        25,
        31,
        63,
        100,
        127,
        255,
        1000,
        65535,
        0x3fff_ffff,
        0x4000_0001,
        0x7fff_ffff,
        0x8000_0001,
        0xffff_fffe,
        0xffff_ffff,
    ];
    for &d in u32_divs {
        let (m, sh, add) = crate::x64::lower::magic_u(32, u64::from(d));
        let mut samples = vec![
            0u32,
            1,
            2,
            3,
            d - 1,
            d,
            d.saturating_add(1),
            u32::MAX - 1,
            u32::MAX,
        ];
        samples.extend([
            7,
            10,
            99,
            1023,
            0x7fff_ffff,
            0x8000_0000,
            0x8000_0001,
            0xdead_beef,
        ]);
        for n in samples {
            let t = ((u64::from(n) * m) >> 32) as u32;
            let q = if add {
                ((n - t) >> 1).wrapping_add(t) >> (sh - 1)
            } else {
                t >> sh
            };
            assert_eq!(q, n / d, "magic_u32 mismatch for {n} / {d}");
        }
    }

    let u64_divs: &[u64] = &[
        3,
        5,
        6,
        7,
        9,
        10,
        11,
        13,
        15,
        100,
        1000,
        0x3fff_ffff,
        0x7fff_ffff,
        0x8000_0001,
        0xffff_ffff,
        (1u64 << 63) + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    for &d in u64_divs {
        let (m, sh, add) = crate::x64::lower::magic_u(64, d);
        let samples = [
            0u64,
            1,
            2,
            d - 1,
            d,
            d.saturating_add(1),
            0x7fff_ffff_ffff_ffff,
            0x8000_0000_0000_0000,
            0x8000_0000_0000_0001,
            0x1234_5678_9abc_def0,
            u64::MAX - 1,
            u64::MAX,
        ];
        for n in samples {
            let t = ((u128::from(n) * u128::from(m)) >> 64) as u64;
            let q = if add {
                ((n - t) >> 1).wrapping_add(t) >> (sh - 1)
            } else {
                t >> sh
            };
            assert_eq!(q, n / d, "magic_u64 mismatch for {n} / {d}");
        }
    }

    let i32_divs: &[i32] = &[
        3,
        -3,
        5,
        -5,
        6,
        -6,
        7,
        -7,
        9,
        -9,
        10,
        -10,
        12,
        -12,
        25,
        -25,
        100,
        -100,
        0x3fff_ffff,
        -0x3fff_ffff,
        i32::MAX,
        -i32::MAX,
        i32::MIN + 1,
    ];
    for &d in i32_divs {
        let (m, sh, add_sub) = crate::x64::lower::magic_s(32, i64::from(d));
        let samples = [
            0i32,
            1,
            -1,
            2,
            -2,
            d.wrapping_sub(1),
            d,
            d.wrapping_add(1),
            d.wrapping_neg().wrapping_sub(1),
            d.wrapping_neg(),
            d.wrapping_neg().wrapping_add(1),
            12345,
            -12345,
            i32::MIN,
            i32::MIN + 1,
            i32::MAX - 1,
            i32::MAX,
        ];
        for n in samples {
            let mut q = ((i64::from(n) * m) >> 32) as i32;
            if add_sub > 0 {
                q = q.wrapping_add(n);
            } else if add_sub < 0 {
                q = q.wrapping_sub(n);
            }
            if sh > 0 {
                q >>= sh;
            }
            q = q.wrapping_add(((q as u32) >> 31) as i32);
            assert_eq!(q, n / d, "magic_s32 mismatch for {n} / {d}");
        }
    }

    let i64_divs: &[i64] = &[
        3,
        -3,
        5,
        -5,
        7,
        -7,
        10,
        -10,
        100,
        -100,
        1000,
        -1000,
        0x7fff_ffff,
        -0x7fff_ffff,
        i64::MAX,
        -i64::MAX,
        i64::MIN + 1,
    ];
    for &d in i64_divs {
        let (m, sh, add_sub) = crate::x64::lower::magic_s(64, d);
        let samples = [
            0i64,
            1,
            -1,
            2,
            -2,
            d.wrapping_sub(1),
            d,
            d.wrapping_add(1),
            d.wrapping_neg(),
            123456789,
            -123456789,
            i64::MIN,
            i64::MIN + 1,
            i64::MAX - 1,
            i64::MAX,
        ];
        for n in samples {
            let mut q = ((i128::from(n) * i128::from(m)) >> 64) as i64;
            if add_sub > 0 {
                q = q.wrapping_add(n);
            } else if add_sub < 0 {
                q = q.wrapping_sub(n);
            }
            if sh > 0 {
                q >>= sh;
            }
            q = q.wrapping_add(((q as u64) >> 63) as i64);
            assert_eq!(q, n / d, "magic_s64 mismatch for {n} / {d}");
        }
    }
}

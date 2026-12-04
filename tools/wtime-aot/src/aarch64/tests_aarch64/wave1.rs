//! Wave 1 verification tests for `--backend aarch64`:
//! - Opt-in `.eh_frame` unwind tables & DWARF `.debug_line` (`readelf` + `a64-inc` parity)
//! - AOT `custom_page_sizes` (`pagesize 1`) emulated in `A64Vm` vs `wtime-runtime`
//! - Opt-in native backedge fuel metering (`consume_fuel`) emulated in `A64Vm` + zero diff when disabled

use std::process::Command;

use wtime_runtime::Value;

use super::emulator::A64Vm;
use super::helpers::{
    assert_aarch64_image_matches_oracle, assert_aarch64_oracle, verify_disasm_aarch64,
    verify_store_elf_and_desc,
};
use crate::aarch64::store_rt::{STORE_OFF_FUEL, TRAP_OUT_OF_FUEL};
use crate::aarch64::{
    A64CompileOptions, compile_wasm_to_aarch64_for_test, compile_wasm_to_aarch64_so,
};
use crate::x64::module::X64Target;
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
};

fn has_elf_section(elf: &[u8], target_name: &[u8]) -> Option<(u32, u64, u64, u64)> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return None;
    }
    let e_shoff = u64::from_le_bytes(elf[40..48].try_into().ok()?) as usize;
    let e_shentsize = u16::from_le_bytes(elf[58..60].try_into().ok()?) as usize;
    let e_shnum = u16::from_le_bytes(elf[60..62].try_into().ok()?) as usize;
    let e_shstrndx = u16::from_le_bytes(elf[62..64].try_into().ok()?) as usize;
    if e_shoff == 0 || e_shnum == 0 || e_shstrndx >= e_shnum {
        return None;
    }
    let str_sh = e_shoff + e_shstrndx * e_shentsize;
    let str_off = u64::from_le_bytes(elf[str_sh + 24..str_sh + 32].try_into().ok()?) as usize;
    let str_size = u64::from_le_bytes(elf[str_sh + 32..str_sh + 40].try_into().ok()?) as usize;
    let shstr = elf.get(str_off..str_off + str_size)?;
    for i in 0..e_shnum {
        let off = e_shoff + i * e_shentsize;
        let sh_name = u32::from_le_bytes(elf[off..off + 4].try_into().ok()?) as usize;
        let sh_type = u32::from_le_bytes(elf[off + 4..off + 8].try_into().ok()?);
        let sh_flags = u64::from_le_bytes(elf[off + 8..off + 16].try_into().ok()?);
        let sh_addr = u64::from_le_bytes(elf[off + 16..off + 24].try_into().ok()?);
        let sh_size = u64::from_le_bytes(elf[off + 32..off + 40].try_into().ok()?);
        if sh_name < shstr.len() {
            let end = shstr[sh_name..]
                .iter()
                .position(|&b| b == 0)
                .map_or(shstr.len(), |p| sh_name + p);
            if &shstr[sh_name..end] == target_name {
                return Some((sh_type, sh_flags, sh_addr, sh_size));
            }
        }
    }
    None
}

fn verify_readelf_dwarf_a64(label: &str, elf: &[u8], expected_min_fdes: usize) {
    let dir =
        std::env::temp_dir().join(format!("wtime-a64-dwarf-{}-{}", std::process::id(), label));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.elf");
    std::fs::write(&path, elf).unwrap();

    let frames = Command::new("readelf")
        .args(["--debug-dump=frames", path.to_str().unwrap()])
        .output()
        .expect("readelf must be installed to verify AArch64 .eh_frame");
    let lines = Command::new("readelf")
        .args(["--debug-dump=decodedline", path.to_str().unwrap()])
        .output()
        .expect("readelf must be installed to verify AArch64 .debug_line");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        frames.status.success(),
        "{label}: readelf --debug-dump=frames failed: {}",
        String::from_utf8_lossy(&frames.stderr)
    );
    let frames_stderr = String::from_utf8_lossy(&frames.stderr);
    assert!(
        !frames_stderr.contains("Warning:") && !frames_stderr.contains("Error:"),
        "{label}: readelf frames warnings/errors:\n{frames_stderr}"
    );
    let frames_out = String::from_utf8_lossy(&frames.stdout);
    assert!(frames_out.contains("CIE"), "{label}: missing CIE");
    let fde_count = frames_out.matches(" FDE cie=").count();
    assert!(
        fde_count >= expected_min_fdes,
        "{label}: expected >= {expected_min_fdes} FDEs, got {fde_count}:\n{frames_out}"
    );

    assert!(
        lines.status.success(),
        "{label}: readelf --debug-dump=decodedline failed: {}",
        String::from_utf8_lossy(&lines.stderr)
    );
    let lines_stderr = String::from_utf8_lossy(&lines.stderr);
    assert!(
        !lines_stderr.contains("Warning:") && !lines_stderr.contains("Error:"),
        "{label}: readelf decodedline warnings/errors:\n{lines_stderr}"
    );
    let lines_out = String::from_utf8_lossy(&lines.stdout);
    assert!(
        lines_out.contains("module.wasm"),
        "{label}: missing module.wasm in .debug_line"
    );
}

#[test]
fn aarch64_dwarf_eh_frame_and_debug_line_readelf_and_inc_parity() {
    let make_wasm = |delta: i32| {
        let mut b0 = vec![0x20, 0, 0x41];
        leb_i32(&mut b0, delta);
        b0.push(0x6a);
        let b1 = vec![0x20, 0, 0x10, 0, 0x20, 0, 0x41, 1, 0x6a, 0x10, 0, 0x6a];
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
            func_sec(&[0, 0, 1]),
            export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("_start", 0, 2)]),
            code_sec(&[enc_body(&[], &b0), enc_body(&[], &b1), enc_body(&[], &[])]),
        ])
    };
    let wasm_v1 = make_wasm(7);
    let wasm_v2 = make_wasm(29);

    for (tag, target) in [
        ("cdylib", X64Target::Cdylib),
        ("store", X64Target::StoreCdylib),
        ("exec", X64Target::StandaloneExec),
    ] {
        let no_dbg = compile_wasm_to_aarch64_so(
            &wasm_v1,
            &A64CompileOptions {
                target,
                debug_info: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(has_elf_section(&no_dbg, b".eh_frame").is_none());
        assert!(has_elf_section(&no_dbg, b".debug_line").is_none());

        let with_dbg = compile_wasm_to_aarch64_so(
            &wasm_v1,
            &A64CompileOptions {
                target,
                debug_info: true,
                ..Default::default()
            },
        )
        .unwrap();
        verify_disasm_aarch64(&format!("dwarf_{tag}"), &with_dbg);
        let (eh_ty, eh_flags, eh_addr, eh_size) =
            has_elf_section(&with_dbg, b".eh_frame").expect("AArch64 .eh_frame missing");
        assert_eq!(eh_ty, 1, "{tag}: AArch64 .eh_frame must be SHT_PROGBITS");
        assert_ne!(eh_flags & 2, 0, "{tag}: .eh_frame must be SHF_ALLOC");
        assert_ne!(eh_addr, 0);
        assert!(eh_size > 24);
        assert!(has_elf_section(&with_dbg, b".debug_line").is_some());
        verify_readelf_dwarf_a64(tag, &with_dbg, 3);
    }

    // Verify 100% byte-identical cold vs warm `a64-inc` parity with `debug_info: true`!
    let cache_dir =
        std::env::temp_dir().join(format!("wtime-a64-dwarf-inc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let inc_opts = A64CompileOptions {
        target: X64Target::Cdylib,
        debug_info: true,
        inc_cache_dir: Some(cache_dir.clone()),
        ..Default::default()
    };
    let _ = compile_wasm_to_aarch64_so(&wasm_v1, &inc_opts).unwrap();
    let warm_v2 = compile_wasm_to_aarch64_so(&wasm_v2, &inc_opts).unwrap();
    let cold_v2 = compile_wasm_to_aarch64_so(
        &wasm_v2,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            debug_info: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);
    assert_eq!(
        warm_v2, cold_v2,
        "a64-inc warm build with debug_info=true must match cold ELF byte-for-byte"
    );
}

#[test]
fn aarch64_custom_page_sizes_emulated_oracle_and_bounds_traps() {
    let mut mem_p = vec![2];
    mem_p.push(0x09);
    leb_u32(&mut mem_p, 10);
    leb_u32(&mut mem_p, 10000);
    leb_u32(&mut mem_p, 0); // page_size_log2 = 0 (1-byte pages)
    mem_p.extend_from_slice(&[0x01, 1, 2]); // memory 1: 64 KiB pages

    let b0 = vec![0x3f, 0x00];
    let b1 = vec![0x20, 0, 0x40, 0x00];
    let b2 = vec![
        0x20, 0, 0x20, 0, 0x41, 0x5a, 0x73, 0x3a, 0, 0, 0x20, 0, 0x2d, 0, 0,
    ];
    let b3 = vec![0x20, 0, 0x2d, 0, 0];
    let b4 = vec![
        0x41, 0, 0x41, 0x3c, 0x20, 0, 0xfc, 0x0b, 0x00, 0x20, 0, 0x41, 1, 0x6b, 0x2d, 0, 0,
    ];
    let b5 = vec![
        0x41, 2, 0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00, 0x20, 0, 0x41, 1, 0x6a, 0x2d, 0, 0,
    ];
    let b6 = vec![0x3f, 0x01];

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0]),
        section(5, &mem_p),
        export_sec(&[
            ("size0", 0, 0),
            ("grow0", 0, 1),
            ("store_load_u8", 0, 2),
            ("load_u8", 0, 3),
            ("fill_check", 0, 4),
            ("copy_check", 0, 5),
            ("size1", 0, 6),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
            enc_body(&[], &b6),
        ]),
    ]);

    let calls = [
        ("size0", Value::I32(0)),
        ("size1", Value::I32(0)),
        ("store_load_u8", Value::I32(9)),
        ("load_u8", Value::I32(10)), // OOB inside same 64 KiB OS page!
        ("store_load_u8", Value::I32(10)), // OOB store!
        ("fill_check", Value::I32(10)),
        ("fill_check", Value::I32(11)), // OOB fill!
        ("copy_check", Value::I32(8)),
        ("copy_check", Value::I32(9)), // OOB copy!
        ("grow0", Value::I32(1)),
        ("size0", Value::I32(0)),
        ("store_load_u8", Value::I32(10)),
        ("load_u8", Value::I32(11)),
        ("grow0", Value::I32(7)),
        ("size0", Value::I32(0)),
        ("store_load_u8", Value::I32(17)),
        ("load_u8", Value::I32(18)),
        ("grow0", Value::I32(4096)),
        ("size0", Value::I32(0)),
        ("store_load_u8", Value::I32(4113)),
        ("load_u8", Value::I32(4114)),
        ("grow0", Value::I32(9000)), // exceeds max -> -1
        ("size0", Value::I32(0)),
    ];

    assert_aarch64_oracle("a64_custom_page_sizes_1b", &wasm, &calls, 18);

    // Also verify `guard_pages: true` safely disables guard-page elision for pagesize=1!
    let img_gp = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            guard_pages: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("a64_custom_page_sizes_1b_gp", &img_gp.elf);
    assert_aarch64_image_matches_oracle("a64_custom_page_sizes_1b_gp", &wasm, &calls, 18, &img_gp);
}

#[test]
fn aarch64_store_consume_fuel_emulated_traps_and_zero_overhead() {
    let make_wasm = |add_const: i32| {
        let sum_body = vec![
            0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x41, 0, 0x4c, 0x0d, 1, 0x20, 1,
            0x20, 0, 0x6a, 0x21, 1, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0, 0x0b, 0x0b, 0x20, 1,
        ];
        let mut call_body = vec![0x20, 0, 0x10, 0, 0x41];
        leb_i32(&mut call_body, add_const);
        call_body.push(0x6a);
        let spin_body = vec![0x03, 0x40, 0x0c, 0, 0x0b, 0x20, 0];
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0]),
            export_sec(&[("sum_loop", 0, 0), ("call_sum", 0, 1), ("spin", 0, 2)]),
            code_sec(&[
                enc_body(&[(1, 0x7f)], &sum_body),
                enc_body(&[], &call_body),
                enc_body(&[], &spin_body),
            ]),
        ])
    };
    let wasm_v1 = make_wasm(1);
    let wasm_v2 = make_wasm(9);

    // 1. Zero codegen diff when `consume_fuel: false`.
    let default_elf = compile_wasm_to_aarch64_so(
        &wasm_v1,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            ..Default::default()
        },
    )
    .unwrap();
    let false_elf = compile_wasm_to_aarch64_so(
        &wasm_v1,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            consume_fuel: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(default_elf, false_elf);

    // 2. Compile with `consume_fuel: true`, verify disasm and `a64-inc` cold vs warm parity.
    let img = compile_wasm_to_aarch64_for_test(
        &wasm_v1,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            consume_fuel: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(img.elf, default_elf);
    verify_disasm_aarch64("a64_store_fuel", &img.elf);
    let _ = verify_store_elf_and_desc("a64_store_fuel", &img);

    let cache_dir = std::env::temp_dir().join(format!("wtime-a64-fuel-inc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let inc_opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        consume_fuel: true,
        inc_cache_dir: Some(cache_dir.clone()),
        ..Default::default()
    };
    let _ = compile_wasm_to_aarch64_so(&wasm_v1, &inc_opts).unwrap();
    let warm_v2 = compile_wasm_to_aarch64_so(&wasm_v2, &inc_opts).unwrap();
    let cold_v2 = compile_wasm_to_aarch64_so(
        &wasm_v2,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            consume_fuel: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);
    assert_eq!(
        warm_v2, cold_v2,
        "a64-inc warm build with consume_fuel=true must match cold ELF byte-for-byte"
    );

    // 3. Execute directly in `A64Vm` and verify deterministic fuel accounting & traps!
    let mut vm = A64Vm::new(&img);
    let desc_ptr = vm.alloc_seg(96);
    vm.x[0] = desc_ptr;
    vm.run_until_ret(img.export_vaddrs[0].1, 10_000).unwrap();
    let def_fn_tbl = vm.read_u64(desc_ptr + 72).unwrap();
    let def_vas: Vec<u64> = (0..3u64)
        .map(|i| {
            let rel = vm.read_u32(def_fn_tbl + i * 4).unwrap() as i32;
            def_fn_tbl.wrapping_add_signed(i64::from(rel))
        })
        .collect();
    let ctx = vm.alloc_seg(4096);
    let store_state = vm.alloc_seg(crate::x64::STORE_STATE_BYTES);
    let int_word = vm.alloc_seg(16);
    vm.write_bytes(int_word, &0u32.to_le_bytes()).unwrap();
    vm.write_bytes(
        ctx + crate::x64::OFF_STORE_PTR as u64,
        &store_state.to_le_bytes(),
    )
    .unwrap();
    vm.write_bytes(
        ctx + crate::x64::OFF_STORE_INTERRUPT_WORD as u64,
        &int_word.to_le_bytes(),
    )
    .unwrap();

    // Case 1: sum_loop(100) with ample fuel 10000 -> ok, 5050, fuel decremented
    vm.write_bytes(
        store_state + STORE_OFF_FUEL as u64,
        &10_000i64.to_le_bytes(),
    )
    .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 100;
    vm.run_until_ret(def_vas[0], 200_000).unwrap();
    assert_eq!(
        vm.x[16] as u32, 0,
        "sum_loop(100) with ample fuel must succeed"
    );
    assert_eq!(vm.x[0] as i32, 5050);
    let rem1 = i64::from_le_bytes(
        vm.read_bytes(store_state + STORE_OFF_FUEL as u64, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert!(
        (0..10_000).contains(&rem1),
        "fuel must decrement, got {rem1}"
    );

    // Case 2: sum_loop(100) with fuel 25 -> TRAP_OUT_OF_FUEL, remaining fuel intact >= 0
    vm.write_bytes(store_state + STORE_OFF_FUEL as u64, &25i64.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 100;
    vm.run_until_ret(def_vas[0], 200_000).unwrap();
    assert_eq!(vm.x[16] as u32, TRAP_OUT_OF_FUEL);
    let rem2 = i64::from_le_bytes(
        vm.read_bytes(store_state + STORE_OFF_FUEL as u64, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert!(
        (0..=25).contains(&rem2),
        "remaining fuel must stay intact >= 0, got {rem2}"
    );

    // Case 3: spin(0) with fuel 50 -> TRAP_OUT_OF_FUEL, remaining fuel == 0
    vm.write_bytes(store_state + STORE_OFF_FUEL as u64, &50i64.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 0;
    vm.run_until_ret(def_vas[2], 200_000).unwrap();
    assert_eq!(vm.x[16] as u32, TRAP_OUT_OF_FUEL);
    let rem3 = i64::from_le_bytes(
        vm.read_bytes(store_state + STORE_OFF_FUEL as u64, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(rem3, 0);

    // Case 4: nested call_sum(100) with fuel 25 -> TRAP_OUT_OF_FUEL propagated cleanly
    vm.write_bytes(store_state + STORE_OFF_FUEL as u64, &25i64.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 100;
    vm.run_until_ret(def_vas[1], 200_000).unwrap();
    assert_eq!(vm.x[16] as u32, TRAP_OUT_OF_FUEL);
    let rem4 = i64::from_le_bytes(
        vm.read_bytes(store_state + STORE_OFF_FUEL as u64, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert!((0..=25).contains(&rem4));

    // Case 5: i64::MIN initial fuel -> immediate TRAP_OUT_OF_FUEL, i64::MIN intact
    vm.write_bytes(store_state + STORE_OFF_FUEL as u64, &i64::MIN.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 1;
    vm.run_until_ret(def_vas[0], 200_000).unwrap();
    assert_eq!(vm.x[16] as u32, TRAP_OUT_OF_FUEL);
    let rem5 = i64::from_le_bytes(
        vm.read_bytes(store_state + STORE_OFF_FUEL as u64, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(rem5, i64::MIN);
}

#[test]
fn aarch64_store_cdylib_eh_frame_structural_parser_and_cold_split_verification() {
    use crate::aarch64::compile_wasm_to_aarch64_so_with_startup_layout_and_outline;
    use crate::x64::{NativeOutlinePlan, NativeStartupFunction, NativeStartupPlan};

    fn find_section_slice<'a>(
        elf: &'a [u8],
        target: &[u8],
    ) -> (u32, u64, u64, u64, usize, &'a [u8]) {
        let e_shoff = u64::from_le_bytes(elf[40..48].try_into().unwrap()) as usize;
        let e_shentsize = u16::from_le_bytes(elf[58..60].try_into().unwrap()) as usize;
        let e_shnum = u16::from_le_bytes(elf[60..62].try_into().unwrap()) as usize;
        let e_shstrndx = u16::from_le_bytes(elf[62..64].try_into().unwrap()) as usize;
        let str_sh = e_shoff + e_shstrndx * e_shentsize;
        let str_off =
            u64::from_le_bytes(elf[str_sh + 24..str_sh + 32].try_into().unwrap()) as usize;
        let str_sz = u64::from_le_bytes(elf[str_sh + 32..str_sh + 40].try_into().unwrap()) as usize;
        let shstr = &elf[str_off..str_off + str_sz];
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            let sh_name = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap()) as usize;
            let sh_type = u32::from_le_bytes(elf[off + 4..off + 8].try_into().unwrap());
            let sh_flags = u64::from_le_bytes(elf[off + 8..off + 16].try_into().unwrap());
            let sh_addr = u64::from_le_bytes(elf[off + 16..off + 24].try_into().unwrap());
            let sh_off = u64::from_le_bytes(elf[off + 24..off + 32].try_into().unwrap()) as usize;
            let sh_size = u64::from_le_bytes(elf[off + 32..off + 40].try_into().unwrap()) as usize;
            let sh_align = u64::from_le_bytes(elf[off + 48..off + 56].try_into().unwrap());
            let end = shstr[sh_name..]
                .iter()
                .position(|&b| b == 0)
                .map_or(shstr.len(), |p| sh_name + p);
            if &shstr[sh_name..end] == target {
                return (
                    sh_type,
                    sh_flags,
                    sh_addr,
                    sh_align,
                    sh_off,
                    &elf[sh_off..sh_off + sh_size],
                );
            }
        }
        panic!("section {:?} not found", String::from_utf8_lossy(target));
    }

    fn read_uleb128(buf: &[u8], pos: &mut usize) -> u64 {
        let mut res = 0u64;
        let mut shift = 0u32;
        loop {
            let b = buf[*pos];
            *pos += 1;
            res |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return res;
            }
            shift += 7;
            assert!(shift < 64, "ULEB128 overflow");
        }
    }

    fn read_sleb128(buf: &[u8], pos: &mut usize) -> i64 {
        let mut res = 0i64;
        let mut shift = 0u32;
        loop {
            let b = buf[*pos];
            *pos += 1;
            res |= i64::from(b & 0x7f) << shift;
            shift += 7;
            if (b & 0x80) == 0 {
                if shift < 64 && (b & 0x40) != 0 {
                    res |= !0i64 << shift;
                }
                return res;
            }
            assert!(shift < 64, "SLEB128 overflow");
        }
    }

    #[derive(Debug)]
    struct ParsedFde {
        pc_begin: u64,
        pc_range: u32,
        max_cfa_offset: u64,
        used_fp_cfa: bool,
        /// Ordered `(pc_off, cfa_reg, cfa_offset)` transitions emitted by this FDE.
        cfa_events: Vec<(u64, u64, u64)>,
        saved_regs: Vec<(u64, i64)>, // (dwarf_reg, cfa_signed_offset)
    }

    fn parse_and_verify_a64_eh_frame(elf: &[u8]) -> Vec<ParsedFde> {
        let (eh_ty, eh_flags, eh_addr, eh_align, _, eh) = find_section_slice(elf, b".eh_frame");
        let (_, _, text_addr, _, _, text) = find_section_slice(elf, b".text");
        assert_eq!(eh_ty, 1, ".eh_frame must be SHT_PROGBITS");
        assert_ne!(eh_flags & 2, 0, ".eh_frame must have SHF_ALLOC");
        assert_eq!(eh_align, 8, ".eh_frame must be 8-byte aligned");
        assert!(eh.len() >= 16);

        // Verify .eh_frame falls inside PT_LOAD 0 (read-only mapped segment).
        let e_phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
        let p0_vaddr = u64::from_le_bytes(elf[e_phoff + 16..e_phoff + 24].try_into().unwrap());
        let p0_memsz = u64::from_le_bytes(elf[e_phoff + 40..e_phoff + 48].try_into().unwrap());
        assert!(
            eh_addr >= p0_vaddr && eh_addr + eh.len() as u64 <= p0_vaddr + p0_memsz,
            ".eh_frame must be mapped inside PT_LOAD 0"
        );

        let mut pos = 0usize;
        // ---- Parse CIE at offset 0 ----
        let cie_len = u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap()) as usize;
        assert!(cie_len > 0 && cie_len != u32::MAX as usize);
        assert_eq!((cie_len + 4) % 8, 0, "CIE record must be 8-byte aligned");
        let cie_end = pos + 4 + cie_len;
        pos += 4;
        let cie_id = u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap());
        assert_eq!(cie_id, 0, "first record in .eh_frame must be CIE (id == 0)");
        pos += 4;
        assert_eq!(eh[pos], 1, "CIE version must be 1");
        pos += 1;
        let aug_end = eh[pos..cie_end]
            .iter()
            .position(|&b| b == 0)
            .expect("CIE augmentation NUL");
        assert_eq!(
            &eh[pos..pos + aug_end],
            b"zR",
            "CIE augmentation must be zR"
        );
        pos += aug_end + 1;
        let code_align = read_uleb128(eh, &mut pos);
        let data_align = read_sleb128(eh, &mut pos);
        let ra_reg = read_uleb128(eh, &mut pos);
        assert_eq!(code_align, 4, "AArch64 CIE code_align must be 4");
        assert_eq!(data_align, -8, "AArch64 CIE data_align must be -8");
        assert_eq!(
            ra_reg, 30,
            "AArch64 CIE return address reg must be 30 (x30/LR)"
        );
        let aug_len = read_uleb128(eh, &mut pos) as usize;
        assert_eq!(aug_len, 1);
        assert_eq!(
            eh[pos], 0x1b,
            "CIE FDE encoding must be DW_EH_PE_pcrel | DW_EH_PE_sdata4 (0x1b)"
        );
        pos += aug_len;

        // Execute CIE initial CFA instructions: must establish CFA = r31 (sp) + 0.
        let mut init_cfa_reg = None;
        let mut init_cfa_off = None;
        while pos < cie_end {
            match eh[pos] {
                0x00 => pos += 1, // DW_CFA_nop
                0x0c => {
                    pos += 1;
                    init_cfa_reg = Some(read_uleb128(eh, &mut pos));
                    init_cfa_off = Some(read_uleb128(eh, &mut pos));
                }
                op => panic!("unexpected CIE initial CFA opcode {op:#x}"),
            }
        }
        assert_eq!(
            init_cfa_reg,
            Some(31),
            "CIE initial CFA reg must be 31 (sp)"
        );
        assert_eq!(init_cfa_off, Some(0), "CIE initial CFA offset must be 0");

        // ---- Parse every FDE until exact 4-byte zero terminator ----
        let mut fdes = Vec::new();
        let mut prev_end_pc = 0u64;
        loop {
            assert!(
                pos + 4 <= eh.len(),
                ".eh_frame truncated before zero terminator"
            );
            let fde_len = u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap()) as usize;
            if fde_len == 0 {
                pos += 4;
                break;
            }
            assert_eq!((fde_len + 4) % 8, 0, "FDE record must be 8-byte aligned");
            let fde_end = pos + 4 + fde_len;
            assert!(fde_end <= eh.len(), "FDE exceeds .eh_frame bounds");
            pos += 4;

            let cie_ptr_off = pos;
            let cie_ptr = u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap()) as usize;
            assert_eq!(
                cie_ptr, cie_ptr_off,
                "FDE CIE pointer must resolve back to CIE at offset 0"
            );
            pos += 4;

            let pc_field_va = eh_addr + pos as u64;
            let rel = i32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap());
            let pc_begin = (i128::from(pc_field_va) + i128::from(rel)) as u64;
            pos += 4;
            let pc_range = u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap());
            pos += 4;
            assert!(
                pc_range > 0 && pc_range % 4 == 0,
                "FDE range must be >0 and 4B aligned"
            );
            assert!(
                pc_begin >= text_addr
                    && pc_begin + u64::from(pc_range) <= text_addr + text.len() as u64,
                "FDE range [{pc_begin:#x}..{:#x}) outside .text [{text_addr:#x}..{:#x})",
                pc_begin + u64::from(pc_range),
                text_addr + text.len() as u64
            );
            assert!(
                pc_begin >= prev_end_pc,
                "FDEs must be sorted and non-overlapping (prev_end={prev_end_pc:#x}, cur={pc_begin:#x})"
            );
            prev_end_pc = pc_begin + u64::from(pc_range);

            let fde_aug_len = read_uleb128(eh, &mut pos) as usize;
            assert_eq!(fde_aug_len, 0);

            let mut cur_pc_off = 0u64;
            let mut cur_cfa_reg = 31u64; // CIE initial rule: CFA = r31 (sp) + 0
            let mut max_cfa_offset = 0u64;
            let mut used_fp_cfa = false;
            let mut cfa_events = Vec::new();
            let mut saved_regs = Vec::new();
            while pos < fde_end {
                let op = eh[pos];
                pos += 1;
                match op & 0xc0 {
                    0x40 => cur_pc_off += u64::from(op & 0x3f) * code_align, // DW_CFA_advance_loc
                    0x80 => {
                        // DW_CFA_offset
                        let reg = u64::from(op & 0x3f);
                        let fact = read_uleb128(eh, &mut pos) as i64;
                        saved_regs.push((reg, fact * data_align));
                    }
                    0x00 => match op {
                        0x00 => {} // DW_CFA_nop
                        0x02 => {
                            let d = u64::from(eh[pos]);
                            pos += 1;
                            cur_pc_off += d * code_align;
                        }
                        0x03 => {
                            let d =
                                u64::from(u16::from_le_bytes(eh[pos..pos + 2].try_into().unwrap()));
                            pos += 2;
                            cur_pc_off += d * code_align;
                        }
                        0x04 => {
                            let d =
                                u64::from(u32::from_le_bytes(eh[pos..pos + 4].try_into().unwrap()));
                            pos += 4;
                            cur_pc_off += d * code_align;
                        }
                        0x05 => {
                            // DW_CFA_offset_extended (used for d8..d15 = regs 72..79!)
                            let reg = read_uleb128(eh, &mut pos);
                            let fact = read_uleb128(eh, &mut pos) as i64;
                            saved_regs.push((reg, fact * data_align));
                        }
                        0x0c => {
                            // DW_CFA_def_cfa
                            let reg = read_uleb128(eh, &mut pos);
                            let off = read_uleb128(eh, &mut pos);
                            cur_cfa_reg = reg;
                            if reg == 29 {
                                used_fp_cfa = true;
                            }
                            max_cfa_offset = max_cfa_offset.max(off);
                            cfa_events.push((cur_pc_off, reg, off));
                        }
                        0x0e => {
                            // DW_CFA_def_cfa_offset
                            let off = read_uleb128(eh, &mut pos);
                            max_cfa_offset = max_cfa_offset.max(off);
                            cfa_events.push((cur_pc_off, cur_cfa_reg, off));
                        }
                        other => panic!("unexpected FDE CFA opcode {other:#x}"),
                    },
                    _ => panic!("unexpected high-bit FDE CFA opcode {op:#x}"),
                }
                assert!(
                    cur_pc_off <= u64::from(pc_range),
                    "FDE CFA advance {cur_pc_off} exceeded pc_range {pc_range}"
                );
            }
            fdes.push(ParsedFde {
                pc_begin,
                pc_range,
                max_cfa_offset,
                used_fp_cfa,
                cfa_events,
                saved_regs,
            });
        }
        assert_eq!(
            pos,
            eh.len(),
            ".eh_frame must end immediately after 4-byte zero terminator"
        );
        fdes
    }

    // Build a StoreCdylib Wasm module with an imported function `env::ext` (never inlined!)
    // and 3 distinct defined function shapes:
    //  f1 (leaf): `x + 1` (zero frame)
    //  f2 (callee-saved GP + FP across calls + branchy for cold-split): holds 4 live i64 + 4 live f64
    //     values across calls to `env::ext` so the allocator MUST save x29, x30, x19..x23, and d8..d15!
    //  f3 (large frame > 512 bytes): holds 40 live v128 locals across a call to `env::ext` -> >640B CFA!
    let f0 = vec![0x20, 0, 0x41, 1, 0x6a];

    // f1(i32) -> i32: computes 4 live i64s and 4 live f64s, branches (cold path if p0 == 999),
    // calls imported func 0 (`env::ext`), and combines all live values after the call!
    let mut f1 = Vec::new();
    for k in 0..4u8 {
        f1.extend_from_slice(&[0x20, 0, 0xac, 0x42, k + 3, 0x7c, 0x21, 1 + k]);
    }
    for k in 0..4u8 {
        f1.extend_from_slice(&[0x20, 0, 0xb7, 0x44]);
        f1.extend_from_slice(&((k as f64) + 1.5).to_le_bytes());
        f1.extend_from_slice(&[0xa0, 0x21, 5 + k]);
    }
    f1.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut f1, 999);
    f1.extend_from_slice(&[0x46, 0x04, 0x40]); // if p0 == 999
    f1.extend_from_slice(&[0x20, 0, 0x10, 0, 0x1a]); // call env::ext; drop
    f1.push(0x0b); // end if
    f1.extend_from_slice(&[0x20, 0, 0x10, 0, 0x21, 0]);
    f1.extend_from_slice(&[0x20, 0]);
    for k in 0..4u8 {
        f1.extend_from_slice(&[0x20, 1 + k, 0xa7, 0x6a]);
    }
    for k in 0..4u8 {
        f1.extend_from_slice(&[0x20, 5 + k, 0xbd, 0xa7, 0x6a]);
    }

    // f2(i32) -> i32: 40 live v128 locals across a call to `env::ext` -> forces frame_size > 640 bytes!
    let mut f2 = Vec::new();
    for k in 0..40u8 {
        f2.extend_from_slice(&[0x20, 0, 0x41, k, 0x6a, 0xfd, 0x11, 0x21, 1 + k]);
    }
    f2.extend_from_slice(&[0x20, 0, 0x10, 0]); // call env::ext
    for k in 0..40u8 {
        f2.extend_from_slice(&[0x20, 1 + k, 0xfd, 0x1b, 0, 0x6a]);
    }

    // Import section: 1 import `(import "env" "ext" (func (type 0)))`
    let imp_sec = vec![1, 3, b'e', b'n', b'v', 3, b'e', b'x', b't', 0x00, 0x00];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        section(2, &imp_sec),
        func_sec(&[0, 0, 0]),
        export_sec(&[("f0", 0, 1), ("f1", 0, 2), ("f2", 0, 3)]),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[(4, 0x7e), (4, 0x7c)], &f1),
            enc_body(&[(40, 0x7b)], &f2),
        ]),
    ]);

    // 1. Standard StoreCdylib with debug_info = true
    let elf = compile_wasm_to_aarch64_so(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            debug_info: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("store_eh_frame_struct", &elf);
    verify_readelf_dwarf_a64("store_eh_frame_struct", &elf, 5);
    let fdes = parse_and_verify_a64_eh_frame(&elf);
    // f0 (leaf, 1 FDE) + f1 (framed + 8B unframed stack-limit stub = 2 FDEs)
    // + f2 (framed + 8B unframed stack-limit stub = 2 FDEs) = 5 FDEs.
    assert_eq!(
        fdes.len(),
        5,
        "expected 3 function FDEs + 2 dedicated unframed stack-limit stub FDEs: {fdes:?}"
    );
    let unframed_stubs: Vec<&ParsedFde> = fdes
        .iter()
        .filter(|f| f.pc_range == 8 && f.saved_regs.is_empty() && f.cfa_events.is_empty())
        .collect();
    assert_eq!(
        unframed_stubs.len(),
        2,
        "both framed functions (f1, f2) must emit dedicated 8B unframed stack-limit stub FDEs with pure CIE entry rules (CFA=sp+0, no x29/x30 saves): {fdes:?}"
    );

    // Verify FP/LR (regs 29/30), callee-saved GP (19..=28), callee-saved FP (d8..d15 = 72..=79),
    // and large-frame CFA > 512 are all accurately recorded!
    let has_fp_lr = fdes.iter().any(|f| {
        f.used_fp_cfa
            && f.saved_regs.iter().any(|&(r, off)| r == 29 && off < 0)
            && f.saved_regs.iter().any(|&(r, off)| r == 30 && off < 0)
    });
    assert!(
        has_fp_lr,
        "FDEs must record x29/x30 saves and FP-based CFA: {fdes:?}"
    );
    let has_callee_gp = fdes.iter().any(|f| {
        f.saved_regs
            .iter()
            .any(|&(r, off)| (19..=28).contains(&r) && off < 0)
    });
    assert!(
        has_callee_gp,
        "FDEs must record callee-saved GP x19..x28: {fdes:?}"
    );
    let has_callee_fp = fdes.iter().any(|f| {
        f.saved_regs
            .iter()
            .any(|&(r, off)| (72..=79).contains(&r) && off < 0)
    });
    assert!(
        has_callee_fp,
        "FDEs must record callee-saved FP d8..d15 (DWARF regs 72..79): {fdes:?}"
    );
    let has_large_frame = fdes.iter().any(|f| f.max_cfa_offset > 512);
    assert!(
        has_large_frame,
        "large-frame function FDE must record CFA offset > 512: {fdes:?}"
    );

    // 2. Startup-split StoreCdylib with debug_info = true: verify cold fragments ALSO receive valid FDEs!
    let split_opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        debug_info: true,
        ..Default::default()
    };
    let (_, base_layout) = compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
        &wasm,
        &split_opts,
        &[],
        &NativeOutlinePlan::default(),
        None,
    )
    .unwrap();
    let plan = NativeStartupPlan::new(
        crate::sha256::digest(&wasm),
        vec![NativeStartupFunction {
            defined_ordinal: 1,
            block_count: base_layout.functions[1].blocks.len() as u32,
            hot_blocks: vec![0],
        }],
        false,
    )
    .unwrap();
    let (split_elf, layout) = compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
        &wasm,
        &split_opts,
        &[],
        &NativeOutlinePlan::default(),
        Some(&plan),
    )
    .unwrap();
    verify_readelf_dwarf_a64("store_eh_frame_split", &split_elf, 6);
    let split_fdes = parse_and_verify_a64_eh_frame(&split_elf);
    let cold_range = layout.functions[1]
        .cold
        .clone()
        .expect("startup plan must produce a cold fragment for f1");
    let (_, _, split_text_va, _, split_text_off, split_text) =
        find_section_slice(&split_elf, b".text");
    let expected_cold_va = split_text_va + (cold_range.start - split_text_off) as u64;
    let expected_cold_len = (cold_range.end - cold_range.start) as u32;
    let expected_cold_end = expected_cold_va + u64::from(expected_cold_len);

    // Collect every FDE falling inside the cold fragment [expected_cold_va .. expected_cold_end)
    // and verify complete, contiguous, gap-free coverage of all three CFI regions:
    //   1. Framed cold body + trap stubs + pre-`ldp x29, x30` switch to `CFA = sp + frame_size`
    //   2. Post-`ldp x29, x30` cold epilogue tail (restored `x29`/`x30`/callee rules, `CFA = sp + frame_size`
    //      stepping down to `CFA = sp + 0` right after `add sp` before `ret`)
    //   3. Trailing 8-byte pre-frame stack-limit trap stub (`mov w16, #TRAP_CALL_STACK; ret`)
    //      with pure CIE entry rules (`CFA = sp + 0`, zero saved `x29`/`x30` slot rules!).
    let cold_fdes: Vec<&ParsedFde> = split_fdes
        .iter()
        .filter(|f| {
            f.pc_begin >= expected_cold_va
                && f.pc_begin + u64::from(f.pc_range) <= expected_cold_end
        })
        .collect();
    assert_eq!(
        cold_fdes.len(),
        3,
        "split cold fragment [{expected_cold_va:#x}..{expected_cold_end:#x}) must have 3 exact FDEs (framed cold body, post-ldp cold epilogue tail, pre-frame stack-limit stub): {cold_fdes:?}"
    );
    assert_eq!(cold_fdes[0].pc_begin, expected_cold_va);
    assert_eq!(
        cold_fdes[0].pc_begin + u64::from(cold_fdes[0].pc_range),
        cold_fdes[1].pc_begin
    );
    assert_eq!(
        cold_fdes[1].pc_begin + u64::from(cold_fdes[1].pc_range),
        cold_fdes[2].pc_begin
    );
    assert_eq!(
        cold_fdes[2].pc_begin + u64::from(cold_fdes[2].pc_range),
        expected_cold_end
    );

    let read_insn_at_va = |va: u64| -> u32 {
        let off = (va - split_text_va) as usize;
        u32::from_le_bytes(split_text[off..off + 4].try_into().unwrap())
    };

    // 1. Framed cold FDE: establishes x29/x30 saves + FP-based CFA, then switches CFA back to
    //    `r31 (sp) + frame_size` right before `ldp x29, x30, [sp, #...]`!
    let cold_framed = cold_fdes[0];
    assert!(cold_framed.used_fp_cfa);
    assert!(
        cold_framed
            .saved_regs
            .iter()
            .any(|&(r, off)| r == 29 && off < 0)
    );
    assert!(
        cold_framed
            .saved_regs
            .iter()
            .any(|&(r, off)| r == 30 && off < 0)
    );
    let (pre_ldp_off, switch_reg, switch_cfa_off) = *cold_framed
        .cfa_events
        .last()
        .expect("framed cold FDE must record pre-ldp CFA switch to sp");
    assert_eq!(
        switch_reg, 31,
        "cold epilogue must switch CFA back to sp (r31) before restoring caller x29: {cold_framed:?}"
    );
    assert!(
        switch_cfa_off > 0 && pre_ldp_off > 0 && pre_ldp_off < u64::from(cold_framed.pc_range),
        "pre-ldp CFA switch must precede ldp x29, x30 inside framed cold FDE: {cold_framed:?}"
    );
    let ldp_insn = read_insn_at_va(cold_framed.pc_begin + pre_ldp_off);
    // AArch64 `ldp x29, x30, [sp, #imm]` has Rt=29 (bits 0..5), Rn=31 (bits 5..10), Rt2=30 (bits 10..15).
    assert_eq!(
        ldp_insn & 0x7fff,
        29 | (31 << 5) | (30 << 10),
        "instruction at pre-ldp CFA switch must be `ldp x29, x30, [sp, #...]`, got {ldp_insn:#010x}"
    );

    // 2. Post-`ldp` cold epilogue tail FDE: zero `SaveReg` rules (x29/x30/callee regs restored to
    //    CIE initial in-register rules!), CFA = sp + frame_size before `add sp`, CFA = sp + 0 at `ret`!
    let cold_ep_tail = cold_fdes[1];
    assert!(
        cold_ep_tail.saved_regs.is_empty(),
        "post-ldp cold epilogue FDE must reset x29/x30/callee rules to CIE initial in-register rules: {cold_ep_tail:?}"
    );
    assert!(
        cold_ep_tail.cfa_events.len() >= 2,
        "post-ldp cold epilogue FDE must record CFA=sp+frame_size -> CFA=sp+0 transitions: {cold_ep_tail:?}"
    );
    assert_eq!(
        cold_ep_tail.cfa_events[0],
        (0, 31, switch_cfa_off),
        "post-ldp cold epilogue FDE must start with CFA = sp + frame_size"
    );
    let (post_sp_off, ret_cfa_reg, ret_cfa_off) = *cold_ep_tail.cfa_events.last().unwrap();
    assert_eq!(ret_cfa_reg, 31);
    assert_eq!(
        ret_cfa_off, 0,
        "cold epilogue must update CFA offset to 0 after `add sp` before `ret`"
    );
    assert_eq!(
        post_sp_off + 4,
        u64::from(cold_ep_tail.pc_range),
        "CFA=sp+0 transition must land immediately before the 4-byte `ret` instruction"
    );
    assert_eq!(
        read_insn_at_va(cold_ep_tail.pc_begin + post_sp_off),
        0xd65f_03c0,
        "final instruction of post-ldp cold epilogue FDE must be AArch64 `ret`"
    );

    // 3. Pre-frame stack-limit trap stub FDE: exact 8 bytes (`mov w16, #TRAP_CALL_STACK; ret`),
    //    pure CIE entry rules (`CFA = sp + 0`, zero saved `x29`/`x30` slot rules!).
    let cold_stack_stub = cold_fdes[2];
    assert_eq!(cold_stack_stub.pc_range, 8);
    assert!(
        cold_stack_stub.saved_regs.is_empty(),
        "pre-frame stack-limit stub FDE must have NO saved x29/x30 slot rules: {cold_stack_stub:?}"
    );
    assert!(
        cold_stack_stub.cfa_events.is_empty(),
        "pre-frame stack-limit stub FDE must rely on pure CIE entry rules (CFA = sp + 0): {cold_stack_stub:?}"
    );
    assert_eq!(
        read_insn_at_va(cold_stack_stub.pc_begin + 4),
        0xd65f_03c0,
        "second instruction of stack-limit stub must be AArch64 `ret`"
    );
}

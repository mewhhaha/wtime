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

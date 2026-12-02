use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};

use super::emulator::{A64Vm, RET_SENTINEL};
use super::helpers::{elf_section_range, elf_section_vaddr, verify_store_elf_and_desc};
use crate::aarch64::{A64CompileOptions, A64CompiledImage};
use crate::x64::module::{X64Target, x64_validate_features, x64_validate_limits};

#[test]
fn aarch64_store_startup_split_relocates_jump_tables_and_gc_return_pcs() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{
        NativeStartupFunction, NativeStartupPlan, OFF_STORE_CANON_MAP, OFF_STORE_PTR,
        STORE_OFF_GC_COLLECT_FN,
    };

    let mut body = vec![
        1, 1, 0x63, 0, // a local of type (ref null 0)
        0x20, 0, 0xfb, 0, 0, 0x21, 1, // save struct.new 0 of the key
        0x20, 0, 0x41, 63, 0x46, 0x04, 0x40, 0x00, 0x0b, // trap for key == 63
        0x02, 0x40, 0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 2, 0, 1,
        2, // br_table [0, 1] default=2
    ];
    for marker in [10, 20, 30] {
        body.extend_from_slice(&[
            0x0b, 0x41, marker, 0xfb, 0, 0, 0xfb, 2, 0,
            0, // struct.get 0 0 from a fresh struct.new 0
            0x20, 1, 0xfb, 2, 0, 0, // read the original struct across the allocation
            0x6a, 0x0f, // return their sum
        ]);
    }
    body.push(0x0b);
    let mut switch = Vec::new();
    leb_u32(&mut switch, body.len() as u32);
    switch.extend_from_slice(&body);
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("run", 0, 0), ("other", 0, 1), ("again", 0, 2)]),
        code_sec(&[switch.clone(), enc_body(&[], &[0x20, 0]), switch]),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        jobs: 2,
        ..Default::default()
    };
    let order = [1, 2, 0];
    let compile = |startup| {
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &order, startup)
    };
    let (base_elf, base) = compile(None).unwrap();
    let target_at = |elf: &[u8], table: usize, index: usize| {
        let text_off = elf_section_range(elf, b".text").start;
        let text_va = elf_section_vaddr(elf, b".text") as usize;
        let at = table + 4 * index;
        let delta = i32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
        let target_va = table.wrapping_add_signed(delta as isize);
        target_va - (text_va - text_off)
    };
    let dispatch_block = |elf: &[u8], blocks: &[std::ops::Range<usize>]| {
        blocks
            .iter()
            .position(|range| {
                elf[range.clone()].as_chunks::<4>().0.iter().any(|word| {
                    // ldrsw x24, [x17, wN, uxtw #2]
                    u32::from_le_bytes(*word) & 0xffe0_ffff == 0xb8a0_5a38
                })
            })
            .unwrap()
    };
    let selections: Vec<_> = [0, 2]
        .into_iter()
        .map(|di| {
            let function = &base.functions[di];
            let table = function.local_rodata.as_ref().unwrap();
            assert_eq!(table.len(), 8);
            let first_arm = target_at(&base_elf, table.start, 0);
            let hot_arm = function
                .blocks
                .iter()
                .position(|block| block.contains(&first_arm))
                .unwrap();
            let switch = dispatch_block(&base_elf, &function.blocks);
            assert!(switch != 0 && switch != hot_arm && hot_arm != 0);
            let mut hot_blocks = vec![0, hot_arm as u32];
            if di == 0 {
                hot_blocks.push(switch as u32);
            }
            hot_blocks.sort_unstable();
            NativeStartupFunction {
                defined_ordinal: di as u32,
                block_count: function.blocks.len() as u32,
                hot_blocks,
            }
        })
        .collect();
    let sha = crate::sha256::digest(&wasm);
    let wrong_wasm = NativeStartupPlan::new([0; 32], selections.clone(), false).unwrap();
    assert!(
        compile(Some(&wrong_wasm))
            .unwrap_err()
            .to_string()
            .contains("different Wasm")
    );
    let wrong_definition = NativeStartupPlan::new(
        sha,
        vec![NativeStartupFunction {
            defined_ordinal: 3,
            ..selections[0].clone()
        }],
        false,
    )
    .unwrap();
    assert!(
        compile(Some(&wrong_definition))
            .unwrap_err()
            .to_string()
            .contains("missing definition")
    );
    let wrong_count = NativeStartupPlan::new(
        sha,
        vec![NativeStartupFunction {
            block_count: selections[0].block_count + 1,
            ..selections[0].clone()
        }],
        false,
    )
    .unwrap();
    assert!(
        compile(Some(&wrong_count))
            .unwrap_err()
            .to_string()
            .contains("block count mismatch")
    );

    let plan = NativeStartupPlan::new(sha, selections.clone(), true).unwrap();
    let (elf, map) = compile(Some(&plan)).unwrap();
    let text = elf_section_range(&elf, b".text");
    let text_va = elf_section_vaddr(&elf, b".text");
    let text_va_bias = text_va as usize - text.start;
    let rodata = elf_section_range(&elf, b".rodata");
    let rodata_va = elf_section_vaddr(&elf, b".rodata");
    let dynsym = elf_section_range(&elf, b".dynsym");
    let symbol_value = dynsym.start + 24 + 8;
    let descriptor = u64::from_le_bytes(elf[symbol_value..symbol_value + 8].try_into().unwrap());
    assert_eq!(
        &elf[map.store_metadata.clone()],
        &base_elf[base.store_metadata]
    );
    assert_eq!(map.store_metadata.end, rodata.end);
    let img = A64CompiledImage {
        text_vaddr: text_va,
        rodata_vaddr: rodata_va,
        text: elf[text.clone()].to_vec(),
        rodata: elf[rodata.clone()].to_vec(),
        elf,
        export_vaddrs: vec![("wt_store_get_desc".into(), descriptor)],
        entry_vaddr: None,
        inc_reused_funcs: 0,
    };
    let (_, _, code_start, code_end, sp_header, _) =
        verify_store_elf_and_desc("aarch64_store_startup_split", &img);

    let mut vm = A64Vm::new(&img);
    let desc = vm.alloc_seg(96);
    vm.x[0] = desc;
    vm.run_until_ret(descriptor, 100).unwrap();
    assert_eq!(
        vm.read_u64(desc + 48).unwrap() as usize,
        map.store_metadata.start
    );
    assert_eq!(
        vm.read_u64(desc + 56).unwrap() as usize,
        map.store_metadata.len()
    );
    let defs = vm.read_u64(desc + 72).unwrap();
    let entries: [usize; 3] = std::array::from_fn(|di| {
        let rel = vm.read_u32(defs + (di * 4) as u64).unwrap() as i32;
        defs.wrapping_add_signed(i64::from(rel)) as usize
    });
    let count = vm.read_u32(sp_header).unwrap() as usize;
    let sp_entries = sp_header + u64::from(vm.read_u32(sp_header + 8).unwrap());
    let safepoints: Vec<_> = (0..count)
        .map(|i| {
            let at = sp_entries + (i * 16) as u64;
            let pc = code_start + u64::from(vm.read_u32(at).unwrap());
            let slots = vm.read_u32(at + 12).unwrap() & ((1 << 27) - 1);
            assert_eq!(vm.read_u32(pc - 4).unwrap() & 0xfc00_0000, 0x9400_0000);
            (pc as usize, slots)
        })
        .collect();
    assert_eq!(safepoints.len(), 8);
    assert!(safepoints.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let fragments = [
        &map.functions[2].entry,
        &map.functions[0].entry,
        &map.functions[1].entry,
        map.functions[2].cold.as_ref().unwrap(),
        map.functions[0].cold.as_ref().unwrap(),
    ];
    assert!(map.functions[1].cold.is_none());
    assert_eq!(fragments[0].start + text_va_bias, code_start as usize);
    assert_eq!(fragments[4].end + text_va_bias, code_end as usize);
    assert_eq!(fragments[4].end, text.end);
    for pair in fragments.windows(2) {
        let padding = &img.elf[pair[0].end..pair[1].start];
        let (words, tail) = padding.as_chunks::<4>();
        assert!(words.len() < 4 && tail.is_empty());
        assert!(
            words
                .iter()
                .all(|word| *word == 0xd503_201fu32.to_le_bytes())
        );
    }
    for (di, function) in map.functions.iter().enumerate() {
        assert_eq!(function.defined_ordinal as usize, di);
        assert_eq!(function.entry.start + text_va_bias, entries[di]);
    }
    for selection in &selections {
        let function = &map.functions[selection.defined_ordinal as usize];
        let cold = function.cold.as_ref().unwrap();
        assert_eq!(function.blocks.len(), selection.block_count as usize);
        let mut last_end = [function.entry.start, cold.start];
        for (i, range) in function.blocks.iter().enumerate() {
            let hot = selection.hot_blocks.contains(&(i as u32));
            let fragment = if hot { &function.entry } else { cold };
            assert!(fragment.start <= range.start && range.end <= fragment.end);
            assert!(last_end[usize::from(!hot)] <= range.start);
            last_end[usize::from(!hot)] = range.end;
        }
        let table = function.local_rodata.as_ref().unwrap();
        assert!(rodata.start <= table.start && table.end <= map.store_metadata.start);
        assert_eq!(table.len(), 8);
        let switch = function.blocks[dispatch_block(&img.elf, &function.blocks)].start;
        if selection.defined_ordinal == 0 {
            assert!(function.entry.contains(&switch));
        } else {
            assert!(cold.contains(&switch));
        }
        let hot_target = target_at(&img.elf, table.start, 0);
        assert!(function.entry.contains(&hot_target));
        assert!(
            function
                .blocks
                .iter()
                .any(|block| block.start == hot_target && !block.is_empty())
        );
        assert!(cold.contains(&target_at(&img.elf, table.start, 1)));
        for fragment in [&function.entry, cold] {
            let points: Vec<_> = safepoints
                .iter()
                .filter(|(pc, _)| fragment.contains(&(pc - text_va_bias - 4)))
                .collect();
            assert_eq!(points.len(), 2);
            assert!(points.iter().any(|&&(_, slots)| slots > 0));
        }
    }

    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    let ctx = vm.alloc_seg(4096);
    let store_state = vm.alloc_seg(4096);
    let heap = vm.alloc_seg(4096);
    let canon_map = vm.alloc_seg(16);
    let collect = vm.alloc_seg(4);
    let limit = store_state + GC_OFF_ALLOC_LIMIT as u64;
    let alloc = store_state + GC_OFF_ALLOC_PTR as u64;
    for (addr, value) in [
        (ctx + OFF_STORE_CANON_MAP as u64, canon_map),
        (ctx + OFF_STORE_PTR as u64, store_state),
        (alloc, heap),
        (limit, heap),
        (store_state + STORE_OFF_GC_COLLECT_FN as u64, collect),
    ] {
        vm.write_bytes(addr, &value.to_le_bytes()).unwrap();
    }
    vm.x[28] = ctx;
    let mut observed = std::collections::BTreeSet::new();
    for (di, name) in [(0, "run"), (2, "again")] {
        let External::Func(func) = inst.export(&store, name).unwrap() else {
            panic!("expected function")
        };
        for key in [0, 1, 2, -1, 63] {
            let outcome = store.invoke(func, &[Value::I32(key)]);
            vm.x[0] = key as u32 as u64;
            vm.x[30] = RET_SENTINEL;
            vm.pc = entries[di] as u64;
            let mut collects = 0;
            for _ in 0..2000 {
                if vm.pc == RET_SENTINEL {
                    break;
                }
                if vm.pc == collect {
                    // The native helper passes the actual guest return PC in
                    // the stack slot at X2. Force the slow path on every allocation.
                    let guest_pc = vm.read_u64(vm.x[2]).unwrap() as usize;
                    assert!(
                        safepoints
                            .binary_search_by_key(&guest_pc, |&(pc, _)| pc)
                            .is_ok()
                    );
                    observed.insert(guest_pc);
                    let next_limit = vm.read_u64(alloc).unwrap() + vm.x[1];
                    vm.write_bytes(limit, &next_limit.to_le_bytes()).unwrap();
                    vm.x[0] = 0;
                    vm.pc = vm.x[30];
                    collects += 1;
                } else {
                    vm.step().unwrap();
                }
            }
            assert_eq!(vm.pc, RET_SENTINEL);
            if key == 63 {
                assert!(outcome.is_err());
                assert_eq!(collects, 1);
                assert_eq!(vm.x[16], u64::from(crate::x64::TRAP_UNREACHABLE));
            } else {
                let RunOutcome::Returned(values) = outcome.unwrap() else {
                    panic!("expected interpreter return");
                };
                assert_eq!(collects, 2);
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
    }
    assert_eq!(observed.len(), safepoints.len());
}

#[test]
fn aarch64_startup_fragment_transfer_reaches_beyond_direct_branch_range() {
    use super::asm::A64Asm;
    use super::lower::SGP3;

    let near = 0x0200_4124;
    let far = 0x1c00_ff28;
    for (pc, target) in [(near, far), (far, near)] {
        let mut asm = A64Asm::new();
        asm.nop();
        asm.nop();
        asm.br(SGP3);
        super::patch_fragment_branch(&mut asm.code, pc, target);
        let img = A64CompiledImage {
            elf: Vec::new(),
            rodata_vaddr: 0,
            text_vaddr: pc,
            rodata: Vec::new(),
            text: asm.code,
            export_vaddrs: Vec::new(),
            entry_vaddr: None,
            inc_reused_funcs: 0,
        };
        let mut vm = A64Vm::new(&img);
        vm.segs
            .push((target, 4, 0xd65f_03c0u32.to_le_bytes().to_vec())); // ret
        assert_eq!(vm.run_until_ret(pc, 8).unwrap(), 4);
    }
}

#[test]
fn aarch64_store_checked_outlines_execute_and_preserve_gc_pcs() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{code_sec, enc_body, export_sec, func_sec, section, wasm_module};
    use crate::x64::{
        NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite, NativeStartupFunction,
        NativeStartupPlan, OFF_STORE_CANON_MAP, OFF_STORE_PTR, STORE_OFF_GC_COLLECT_FN,
    };
    let mut ops = vec![0x20, 0, 0x45, 0x04, 0x40, 0x41, 7, 0x0f, 0x0b, 0x20, 0];
    for i in 0..16 {
        ops.extend_from_slice(&[0x20, 0, if i % 2 == 0 { 0x6a } else { 0x73 }]);
    }
    let leaf = enc_body(&[], &ops);
    ops.extend_from_slice(&[0xfb, 0, 0, 0xfb, 2, 0, 0]);
    let body = enc_body(&[], &ops);
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("a", 0, 0), ("b", 0, 1), ("leaf", 0, 2)]),
        code_sec(&[body.clone(), body, leaf]),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        ..Default::default()
    };
    let order = [1, 2, 0];
    let baseline = |plan| {
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &order, plan).unwrap()
    };
    let (_, original) = baseline(None);
    let startup = NativeStartupPlan::new(
        crate::sha256::digest(&wasm),
        (0..2)
            .map(|id| NativeStartupFunction {
                defined_ordinal: id,
                block_count: original.functions[id as usize].blocks.len() as u32,
                hot_blocks: vec![0],
            })
            .collect(),
        true,
    )
    .unwrap();
    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    for plan in [None, Some(&startup)] {
        let (base, before) = baseline(plan);
        let mut functions = Vec::new();
        let mut expected = Vec::new();
        for f in &before.functions {
            let mut raw = Vec::new();
            for frag in std::iter::once(&f.entry).chain(&f.cold) {
                raw.extend(
                    base[frag.clone()]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|w| u32::from_le_bytes(*w)),
                );
            }
            // Recover this fixture's pre-link BL and cross-fragment transfer placeholders.
            for i in 0..raw.len() {
                if raw[i] >> 26 == 0b100101 {
                    raw[i] = 0x9400_0000;
                }
                if raw[i] >> 26 == 0b000101 && raw.get(i + 1..i + 3) == Some(&[0xd503201f; 2]) {
                    raw[i..i + 3].copy_from_slice(&[0x90000018, 0x91000318, 0xd61f0300]);
                }
            }
            let start = raw
                .windows(12)
                .position(|w| {
                    w.iter()
                        .all(|v| matches!(v & 0x7fe0_fc00, 0x0b00_0000 | 0x4a00_0000 | 0x2a00_0000))
                })
                .unwrap_or_else(|| panic!("missing arithmetic sequence: {raw:x?}"));
            if f.defined_ordinal == 0 {
                expected = raw[start..start + 12]
                    .iter()
                    .flat_map(|w| w.to_le_bytes())
                    .collect();
            }
            functions.push(NativeOutlineFunction {
                defined_ordinal: f.defined_ordinal,
                body_sha256: crate::sha256::digest(
                    &raw.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>(),
                ),
                sites: vec![NativeOutlineSite {
                    start: (4 * start) as u32,
                    end: (4 * (start + 12)) as u32,
                    group: 17,
                }],
            });
        }
        let leaf = functions.pop().unwrap();
        let outline = NativeOutlinePlan::new(functions.clone()).unwrap();
        let compile = |o: &NativeOutlinePlan| {
            super::compile_wasm_to_aarch64_so_with_startup_layout_and_outline(
                &wasm, &opts, &order, o, plan,
            )
        };
        let (elf, map) = compile(&outline).unwrap();
        if plan.is_none() {
            assert_eq!(
                super::compile_wasm_to_aarch64_so_with_layout_and_outline(
                    &wasm, &opts, &order, &outline
                )
                .unwrap(),
                elf
            );
            for (edit, reason) in [
                (0, "digest"),
                (1, "aligned"),
                (2, "unsaved LR"),
                (3, "conflicting"),
            ] {
                let mut bad = functions.clone();
                match edit {
                    0 => bad[0].body_sha256[0] ^= 1,
                    1 => bad[0].sites[0].start += 1,
                    2 => bad[1] = leaf.clone(),
                    _ => {
                        bad[1].sites[0].start += 4;
                        bad[1].sites[0].end += 4;
                    }
                }
                assert!(
                    compile(&NativeOutlinePlan::new(bad).unwrap())
                        .unwrap_err()
                        .to_string()
                        .contains(reason)
                );
            }
        }
        let text = elf_section_range(&elf, b".text");
        let text_before = elf_section_range(&base, b".text").len();
        eprintln!(
            "AArch64 outline split={} .text {} -> {} bytes",
            plan.is_some(),
            text_before,
            text.len()
        );
        assert!(text.len() < text_before);
        let thunk = text.end - expected.len() - 4;
        assert_eq!(elf[thunk..text.end - 4], expected);
        assert_eq!(elf[text.end - 4..text.end], 0xd65f03c0u32.to_le_bytes());
        for (di, f) in map.functions[..2].iter().enumerate() {
            let pc = functions[di].sites[0].start as usize;
            let at = if let Some(cold) = &f.cold {
                assert!(pc >= before.functions[di].entry.len());
                cold.start + pc - before.functions[di].entry.len()
            } else {
                f.entry.start + pc
            };
            let word = u32::from_le_bytes(elf[at..at + 4].try_into().unwrap());
            assert_eq!(word >> 26, 0b100101);
            assert_eq!(at + ((word & 0x03ffffff) as usize) * 4, thunk);
            assert!(f.blocks.iter().any(|r| r.contains(&at)));
        }
        let text_va = elf_section_vaddr(&elf, b".text");
        let text_va_bias = text_va as usize - text.start;
        let ro = elf_section_range(&elf, b".rodata");
        let ro_va = elf_section_vaddr(&elf, b".rodata");
        let sym = elf_section_range(&elf, b".dynsym").start + 32;
        let descriptor = u64::from_le_bytes(elf[sym..sym + 8].try_into().unwrap());
        let img = A64CompiledImage {
            text_vaddr: text_va,
            text: elf[text].to_vec(),
            rodata_vaddr: ro_va,
            rodata: elf[ro].to_vec(),
            elf,
            export_vaddrs: vec![("wt_store_get_desc".into(), descriptor)],
            entry_vaddr: None,
            inc_reused_funcs: 0,
        };
        let (_, _, guest, end, header, _) =
            verify_store_elf_and_desc("aarch64_checked_outlines", &img);
        assert_eq!(end as usize, thunk + text_va_bias + expected.len() + 4);
        let mut vm = A64Vm::new(&img);
        assert_eq!(vm.read_u32(header).unwrap(), 2);
        let table = header + u64::from(vm.read_u32(header + 8).unwrap());
        let ctx = vm.alloc_seg(4096);
        let state = vm.alloc_seg(4096);
        let heap = vm.alloc_seg(4096);
        let canon = vm.alloc_seg(16);
        let collect = vm.alloc_seg(4);
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (state + GC_OFF_ALLOC_PTR as u64, heap),
            (state + STORE_OFF_GC_COLLECT_FN as u64, collect),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }
        vm.x[28] = ctx;
        for (di, name) in ["a", "b"].into_iter().enumerate() {
            let expected_pc = guest + u64::from(vm.read_u32(table + 16 * (1 - di) as u64).unwrap());
            let External::Func(fun) = inst.export(&store, name).unwrap() else {
                panic!()
            };
            for key in [0, 5, -11] {
                let RunOutcome::Returned(values) = store.invoke(fun, &[Value::I32(key)]).unwrap()
                else {
                    panic!()
                };
                vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &0u64.to_le_bytes())
                    .unwrap();
                vm.x[0] = key as u32 as u64;
                vm.pc = (map.functions[di].entry.start + text_va_bias) as u64;
                vm.x[30] = RET_SENTINEL;
                let mut visits = (0, 0);
                for _ in 0..1000 {
                    if vm.pc == RET_SENTINEL {
                        break;
                    }
                    if vm.pc == (thunk + text_va_bias) as u64 {
                        visits.0 += 1;
                    }
                    if vm.pc == collect {
                        visits.1 += 1;
                        assert_eq!(vm.read_u64(vm.x[2]).unwrap(), expected_pc);
                        vm.write_bytes(
                            state + GC_OFF_ALLOC_LIMIT as u64,
                            &(heap + 4096).to_le_bytes(),
                        )
                        .unwrap();
                        vm.x[0] = 0;
                        vm.pc = vm.x[30];
                    } else {
                        vm.step().unwrap();
                    }
                }
                assert_eq!(vm.pc, RET_SENTINEL);
                assert_eq!(visits, (i32::from(key != 0), i32::from(key != 0)));
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
    }
}

#[test]
fn aarch64_outline_rejects_unproved_sites_even_with_exact_digest() {
    use super::{
        asm::{A64Asm, A64RelocTarget, Reg},
        lower::{Fragment, StartupCode},
        outline,
    };
    use crate::x64::NativeOutlineSite;
    fn check(name: &str, emit: impl FnOnce(&mut A64Asm), start: u32, end: u32) {
        let mut a = outline::recording(A64Asm::new);
        a.movz(true, Reg::X0, 7, 0);
        emit(&mut a);
        a.movz(true, Reg::X1, 8, 0);
        a.finish().unwrap();
        let digest = crate::sha256::digest(&a.code);
        let mut receipt = StartupCode {
            blocks: vec![(Fragment::Entry, 0..a.pos())],
            cold: None,
        };
        let site = NativeOutlineSite {
            start,
            end,
            group: 0,
        };
        assert!(
            outline::apply(
                &mut a,
                &mut receipt,
                digest,
                &[site],
                &[true],
                &mut Default::default()
            )
            .is_err(),
            "{name}"
        );
    }
    check("SP write", |a| a.sub_imm(true, Reg::SP, Reg::SP, 16), 0, 8);
    check(
        "LR read",
        |a| a.add_r(true, Reg::X0, Reg::LR, Reg::X1),
        0,
        8,
    );
    check("LR write", |a| a.ldr_uimm(true, Reg::LR, Reg::SP, 0), 0, 8);
    check(
        "opaque encoding of an eligible move",
        |a| a.emit(0xd28000e0),
        0,
        8,
    );
    check("return", |a| a.ret(), 0, 8);
    check(
        "relocated call",
        |a| a.bl_reloc(A64RelocTarget::Func(0)),
        0,
        8,
    );
    check(
        "ADRP pair straddling start",
        |a| a.adr_reloc(Reg::X0, A64RelocTarget::LocalRodata(0)),
        8,
        16,
    );
    check(
        "PC relative",
        |a| {
            let l = a.new_label();
            a.adr(Reg::X0, l);
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "local branch",
        |a| {
            let l = a.new_label();
            a.b(l);
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "internal label",
        |a| {
            let l = a.new_label();
            a.bind(l);
        },
        0,
        8,
    );
    check(
        "GC safepoint",
        |a| a.record_safepoint(8, vec![4], vec![], 0, 0),
        0,
        8,
    );
    check("partial instruction", |_| {}, 0, 7);
    check("outside body", |_| {}, 4, 12);
    check(
        "instruction limit",
        |a| {
            for _ in 0..24 {
                a.movz(true, Reg::X1, 8, 0);
            }
        },
        0,
        100,
    );
}

#[test]
fn aarch64_outline_far_calls_keep_lr_across_veneers() {
    use super::{
        asm::{A64Asm, A64RelocTarget, Reg, patch_a64_relocs},
        outline::Thunks,
    };
    let mut body = A64Asm::new();
    body.add_imm(true, Reg::X0, Reg::X0, 1);
    body.add_imm(true, Reg::X0, Reg::X0, 2);
    let words = body
        .code
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    let mut thunks = Thunks::new([(9, words)].into());
    let mut helpers = vec![None; super::FIRST_OUTLINE_HELPER as usize];
    let mut caller = A64Asm::new();
    caller.mov_r(true, Reg::X2, Reg::LR);
    caller.bl_reloc(A64RelocTarget::Helper(super::FIRST_OUTLINE_HELPER + 9));
    caller.br(Reg::X2);
    thunks.bind_calls(&mut caller, 0, &mut helpers);
    let mut text = caller.code;
    // Forecast large fragments to force two islands, without allocating 256 MiB.
    for _ in 0..2 {
        thunks.before_fragment(&mut text, &mut helpers, 1 << 27);
    }
    thunks.link(&mut text, &mut helpers).unwrap();
    patch_a64_relocs(&mut text, 0, 0, &caller.relocs, |target| {
        let A64RelocTarget::Helper(h) = target else {
            panic!()
        };
        Ok(helpers[h as usize].unwrap() as u64)
    })
    .unwrap();
    let img = A64CompiledImage {
        elf: vec![],
        text_vaddr: 4096,
        rodata_vaddr: 0,
        rodata: vec![],
        text,
        export_vaddrs: vec![],
        entry_vaddr: None,
        inc_reused_funcs: 0,
    };
    let mut vm = A64Vm::new(&img);
    assert_eq!(vm.run_until_ret(4096, 10).unwrap(), 8);
    assert_eq!(vm.x[0], 3);
    assert_eq!(vm.x[30], 4096 + 8);
}

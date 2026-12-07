use std::process::Command;
use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};

use super::emulator::{A64Vm, RET_SENTINEL};
use super::helpers::{
    elf_section_range, elf_section_vaddr, verify_disasm_aarch64, verify_store_elf_and_desc,
};
use crate::aarch64::{A64CompileOptions, A64CompiledImage, compile_wasm_to_aarch64_for_test};
use crate::x64::module::{X64Target, x64_validate_features, x64_validate_limits};

/// Counts 64-bit CBZs that branch to the shared null-reference trap in guest code.
fn a64_null_trap_checks(code: &[u8]) -> usize {
    let words = code.as_chunks::<4>().0;
    words
        .iter()
        .enumerate()
        .filter(|&(i, &w)| {
            let w = u32::from_le_bytes(w);
            if w & 0xff00_0000 != 0xb400_0000 {
                // cbz xN, target
                return false;
            }
            let delta = ((w << 8) as i32) >> 13; // sign-extend imm19 in instruction units
            let target = i.wrapping_add_signed(delta as isize);
            let mov_trap = 0x5280_0010 | (u32::from(crate::x64::TRAP_INDIRECT_CALL) << 5);
            words
                .get(target)
                .is_some_and(|&w| u32::from_le_bytes(w) == mov_trap)
        })
        .count()
}

#[test]
fn aarch64_gc_nonnull_allocations_across_blocks() {
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, section, wasm_module};

    let wasm = wasm_module(&[
        section(
            1,
            &[
                3, 0x5e, 0x7f, 0, // type 0: array i32
                0x5f, 1, 0x7f, 0, // type 1: struct with one i32 field
                0x60, 3, 0x7f, 0x63, 0, 0x63, 1, 1,
                0x7f, // (i32, (ref null 0), (ref null 1)) -> i32
            ],
        ),
        func_sec(&[2]),
        code_sec(&[enc_body(
            &[],
            &[
                0x41, 5, 0x41, 2, 0xfb, 6, 0, // array.new 0 (5, 2)
                0x41, 7, 0xfb, 0, 1, // struct.new 1 (7)
                0x20, 0, 0x04, 0x40, // if the input is nonzero
                0x20, 1, 0xfb, 0x0f, // array.len of nullable param 1
                0x20, 2, 0xfb, 2, 1, 0, // struct.get 1 0 of nullable param 2
                0x6a, 0x0f, // add and return
                0x0b, // end if
                0xfb, 2, 1, 0,    // struct.get 1 0 of freshly allocated struct
                0x1a, // drop
                0xfb, 0x0f, // array.len of freshly allocated array
            ],
        )]),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    let (_, _, start, end, _, _) = verify_store_elf_and_desc("a64_gc_nonnull", &img);
    let code = &img.text[(start - img.text_vaddr) as usize..(end - img.text_vaddr) as usize];
    let checks = a64_null_trap_checks(code);
    eprintln!(
        "GC fixture function .text: {} bytes, {checks} null trap CBZs",
        code.len()
    );
    assert_eq!(checks, 2, "only the two nullable parameters need CBZs");
}

#[test]
fn aarch64_gc_nonnull_facts_respect_cfg_paths() {
    use crate::x64::tests_unit::{code_sec, enc_body, func_sec, section, wasm_module};

    let wasm = wasm_module(&[
        section(
            1,
            &[
                2, 0x5e, 0x7f, 0, // array i32
                0x60, 4, 0x7f, 0x63, 0, 0x63, 0, 0x6f, 1, 0x7f,
            ],
        ),
        func_sec(&[1]),
        code_sec(&[enc_body(
            &[],
            &[
                0x20, 0, 0x04, 0x40, // if the input is nonzero
                0x20, 1, 0xfb, 0x0f, 0x1a, // checked array.len, then drop
                0x20, 2, 0xd4, 0xfb, 0x0f, 0x1a, // array.len after ref.as_non_null, then drop
                0x0b, // end if
                0x20, 1, 0xfb, 0x0f, // array.len still needs a check after the merge
                0x20, 3, 0xfb, 0x1a, // any.convert_extern, which preserves null
                0xfb, 0x17, 0, 0xfb,
                0x0f, // nullable ref.cast to array, then checked array.len
                0x6a,
            ],
        )]),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    let (_, _, start, end, _, _) = verify_store_elf_and_desc("a64_gc_nonnull_paths", &img);
    let code = &img.text[(start - img.text_vaddr) as usize..(end - img.text_vaddr) as usize];
    assert_eq!(a64_null_trap_checks(code), 3);
}

#[test]
fn aarch64_store_cdylib_defined_order_places_code_data_and_safepoints() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, section, wasm_module,
    };
    use crate::x64::{OFF_STORE_CANON_MAP, OFF_STORE_PTR};

    let bodies: Vec<_> = (10..13)
        .map(|result| {
            enc_body(
                &[],
                &[
                    0x02, 0x40, 0x02, 0x40, 0x20, 0, 0x0e, 1, 0,
                    1, // br_table: idx 0 falls through to the return
                    0x0b, 0x41, result, 0x0f, // distinct return value for each definition
                    0x0b, 0x41, 5, 0xfb, 0, 0, 0xfb, 2, 0,
                    0, // struct.get 0 0 after struct.new 0, with a safepoint
                ],
            )
        })
        .collect();
    let mut cold = Vec::new();
    enc_str(&mut cold, "squid:cold");
    cold.extend_from_slice(&[1, 1, 0]); // v1, one cold function (definition 0)
    let wasm = wasm_module(&[
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f]),
        func_sec(&[1, 1, 1]),
        export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("f2", 0, 2)]),
        code_sec(&bodies),
        section(0, &cold),
    ]);
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        ..Default::default()
    };

    let compile = |order| super::compile_wasm_to_aarch64_so_with_layout(&wasm, &opts, order);
    assert!(
        compile(&[0, 0])
            .unwrap_err()
            .to_string()
            .contains("duplicate layout ordinal 0")
    );
    assert!(
        compile(&[3])
            .unwrap_err()
            .to_string()
            .contains("layout ordinal 3 exceeds")
    );

    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    let exports = ["f0", "f1", "f2"].map(|name| {
        let External::Func(func) = inst.export(&store, name).unwrap() else {
            panic!("expected a function export");
        };
        func
    });

    for (order, expected_text_order) in [(&[][..], [1, 2, 0]), (&[0, 2][..], [0, 2, 1])] {
        let img: A64CompiledImage = super::compile_wasm_to_aarch64_detailed(
            &wasm,
            &opts,
            order,
            &Default::default(),
            None,
            None,
        )
        .unwrap()
        .into();
        let (elf, map) =
            super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, order, None)
                .unwrap();
        assert_eq!(compile(order).unwrap(), elf);
        assert_eq!(img.elf, elf);
        verify_disasm_aarch64("aarch64_store_defined_order_receipt", &elf);
        let text = elf_section_range(&elf, b".text");
        let rodata = elf_section_range(&elf, b".rodata");
        assert_eq!(&elf[text.clone()], img.text);
        assert_eq!(&elf[rodata.clone()], img.rodata);

        let mut vm = A64Vm::new(&img);
        let desc = vm.alloc_seg(96);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 100).unwrap();
        let code_start = vm.read_u64(desc + 16).unwrap();
        let code_end = vm.read_u64(desc + 24).unwrap();
        let sp_header = vm.read_u64(desc + 32).unwrap();
        let meta = vm.read_u64(desc + 48).unwrap() as usize;
        let meta_len = vm.read_u64(desc + 56).unwrap() as usize;
        assert_eq!(map.store_metadata, meta..meta + meta_len);
        assert!(rodata.start <= meta && meta + meta_len <= rodata.end);
        let def_table = vm.read_u64(desc + 72).unwrap();
        let defs: [u64; 3] = std::array::from_fn(|i| {
            let rel = vm.read_u32(def_table + (i as u64) * 4).unwrap() as i32;
            def_table.wrapping_add_signed(i64::from(rel))
        });
        let ordered_defs = expected_text_order.map(|i| defs[i]);
        let text_va_bias = (img.text_vaddr as usize) - text.start;
        assert_eq!(map.functions.len(), defs.len());
        for (di, function) in map.functions.iter().enumerate() {
            assert_eq!(function.defined_ordinal as usize, di);
            assert_eq!(function.entry.start + text_va_bias, defs[di] as usize);
            assert!(text.start <= function.entry.start && function.entry.end <= text.end);
            assert!(function.cold.is_none());
            assert!(function.blocks.len() >= 3);
            assert!(
                function
                    .blocks
                    .windows(2)
                    .all(|pair| pair[0].end <= pair[1].start)
            );
            for block in &function.blocks {
                assert!(function.entry.start <= block.start && block.end <= function.entry.end);
            }
        }
        assert_eq!(ordered_defs[0], code_start);
        assert!(ordered_defs.is_sorted());
        assert_eq!(vm.read_u32(sp_header).unwrap(), 3);
        let entries = sp_header + u64::from(vm.read_u32(sp_header + 8).unwrap());
        for (i, (&start, end)) in ordered_defs
            .iter()
            .zip(ordered_defs[1..].iter().copied().chain([code_end]))
            .enumerate()
        {
            let pc = code_start + u64::from(vm.read_u32(entries + (i as u64) * 16).unwrap());
            assert!(
                (start..end).contains(&pc),
                "safepoint must follow physical function order"
            );
            let call = vm.read_u32(pc - 4).unwrap();
            assert_eq!(call & 0xfc00_0000, 0x9400_0000);
            let function = &map.functions[expected_text_order[i]];
            let end_off = end as usize - text_va_bias;
            let pc_off = pc as usize - text_va_bias;
            let padding = &elf[function.entry.end..end_off];
            let (words, tail) = padding.as_chunks::<4>();
            assert!(words.len() < 4 && tail.is_empty());
            assert!(
                words
                    .iter()
                    .all(|word| *word == 0xd503_201fu32.to_le_bytes())
            );
            assert!(
                function.entry.contains(&(pc_off - 4)) && pc_off <= function.entry.end,
                "safepoint PC must sit inside the owning function's entry fragment"
            );
        }

        // Execute the local jump table in each function and record its address
        // just before the table lookup loads the displacement.
        let ctx = vm.alloc_seg(4096);
        let store_state = vm.alloc_seg(4096);
        let heap = vm.alloc_seg(4096);
        let canon_map = vm.alloc_seg(16);
        for (addr, value) in [
            (ctx + OFF_STORE_CANON_MAP as u64, canon_map),
            (ctx + OFF_STORE_PTR as u64, store_state),
            (store_state + GC_OFF_ALLOC_PTR as u64, heap),
            (store_state + GC_OFF_ALLOC_LIMIT as u64, heap + 4096),
        ] {
            vm.write_bytes(addr, &value.to_le_bytes()).unwrap();
        }
        vm.x[28] = ctx;
        let mut tables = [0; 3];
        for (i, &entry) in defs.iter().enumerate() {
            vm.x[0] = 0;
            vm.x[30] = RET_SENTINEL;
            vm.pc = entry;
            for _ in 0..100 {
                if vm.pc == RET_SENTINEL {
                    break;
                }
                if vm.read_u32(vm.pc).unwrap() & 0xffe0_ffff == 0xb8a0_5a38 {
                    // ldrsw x24, [x17, wN, uxtw #2]
                    tables[i] = vm.x[17];
                }
                vm.step().unwrap();
            }
            assert_eq!(vm.pc, RET_SENTINEL);
            assert_eq!(vm.x[16], 0);
            let table = map.functions[i].local_rodata.clone().unwrap();
            assert!(rodata.start <= table.start && table.end <= rodata.end);
            assert_eq!(table, tables[i] as usize..tables[i] as usize + 4);
            for key in [0, 1, -1] {
                let RunOutcome::Returned(values) =
                    store.invoke(exports[i], &[Value::I32(key)]).unwrap()
                else {
                    panic!("expected the interpreter call to return");
                };
                vm.x[0] = key as u32 as u64;
                vm.run_until_ret(entry, 500).unwrap();
                assert_eq!(vm.x[16], 0);
                assert_eq!(values, [Value::I32(vm.x[0] as i32)]);
            }
        }
        let data_order = if order.is_empty() {
            [0, 1, 2]
        } else {
            expected_text_order
        };
        let [first, second, third] = data_order.map(|i| tables[i]);
        assert!(first < second && second < third);
    }
}

#[test]
fn aarch64_store_cdylib_gc_structs_arrays_casts_safepoints() {
    use crate::x64::tests_unit::{export_sec, func_sec, leb_u32, section, wasm_module};

    // Types:
    //   0: (sub (struct (field (mut i32))))
    //   1: (sub final 0 (struct (field (mut i32)) (field (mut anyref))))
    //   2: (array (mut i8))
    //   3: (array (mut anyref))
    //   4: (func (param i32 externref) (result i32))
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 5);
    // type 0: non-final struct { mut i32 }
    ty_body.extend_from_slice(&[0x50, 0x00, 0x5f, 0x01, 0x7f, 0x01]);
    // type 1: final subtype of 0: struct { mut i32, mut anyref (0x6e) }
    ty_body.extend_from_slice(&[0x4f, 0x01, 0x00, 0x5f, 0x02, 0x7f, 0x01, 0x6e, 0x01]);
    // type 2: array (mut i8)
    ty_body.extend_from_slice(&[0x5e, 0x78, 0x01]);
    // type 3: array (mut anyref)
    ty_body.extend_from_slice(&[0x5e, 0x6e, 0x01]);
    // type 4: func (i32, externref) -> (i32)
    ty_body.extend_from_slice(&[0x60, 0x02, 0x7f, 0x6f, 0x01, 0x7f]);

    // Global 0: (global (mut (ref null 0)) (struct.new 0 (i32.const 7)))
    let mut glob_body = Vec::new();
    glob_body.extend_from_slice(&[
        0x01, // 1 global
        0x63, 0x00, 0x01, // (ref null 0), mut
        0x41, 0x07, // i32.const 7
        0xfb, 0x00, 0x00, // struct.new 0
        0x0b,
    ]);

    // Passive element segment 0: (elem anyref (ref.i31 (i32.const 11)) (ref.i31 (i32.const 22)))
    let mut elem_body = Vec::new();
    elem_body.extend_from_slice(&[
        0x01, // 1 elem seg
        0x05, // flags=5 (passive + reftype + exprs)
        0x6e, // anyref
        0x02, // 2 exprs
        0x41, 0x0b, 0xfb, 0x1c, 0x0b, // ref.i31(11)
        0x41, 0x16, 0xfb, 0x1c, 0x0b, // ref.i31(22)
    ]);

    // DataCount section (section 12) = 1
    let datacount = section(12, &[0x01]);
    // Passive data segment 0: "hello_gc"
    let mut data_body = Vec::new();
    data_body.push(0x01); // 1 seg
    data_body.push(0x01); // passive
    leb_u32(&mut data_body, 8);
    data_body.extend_from_slice(b"hello_gc");

    // Function 0 body: exercises structs, arrays, bulk array ops, i31, extern/any conversions,
    // ref.test/ref.cast, ref.eq, and keeps a live GC struct across a second allocation (safepoint!).
    // Params: 0: i32, 1: externref
    // Locals: 2: (ref null 1), 3: (ref null 2), 4: (ref null 3), 5: anyref
    let mut f0 = Vec::new();
    // local.set 5 = any.convert_extern(local.get 1)
    f0.extend_from_slice(&[0x20, 1, 0xfb, 0x1a, 0x21, 5]);
    // local.set 2 = struct.new 1 (local.get 0, local.get 5)
    f0.extend_from_slice(&[0x20, 0, 0x20, 5, 0xfb, 0x00, 0x01, 0x21, 2]);
    // struct.set 1 0 (local.get 2, i32.const 99)
    f0.extend_from_slice(&[0x20, 2, 0x41, 99, 0xfb, 0x05, 0x01, 0x00]);
    // Allocate a second object (`array.new_data 2 0 (0, 8)`) while local 2 is LIVE -> forces GC safepoint slot!
    f0.extend_from_slice(&[0x41, 0, 0x41, 8, 0xfb, 0x09, 0x02, 0x00, 0x21, 3]);
    // array.fill 2 (local 3, 1, 42, 2)
    f0.extend_from_slice(&[0x20, 3, 0x41, 1, 0x41, 42, 0x41, 2, 0xfb, 0x10, 0x02]);
    // array.copy 2 2 (local 3, 4, local 3, 0, 4)
    f0.extend_from_slice(&[
        0x20, 3, 0x41, 4, 0x20, 3, 0x41, 0, 0x41, 4, 0xfb, 0x11, 0x02, 0x02,
    ]);
    // array.init_data 2 0 (local 3, 0, 0, 4)
    f0.extend_from_slice(&[0x20, 3, 0x41, 0, 0x41, 0, 0x41, 4, 0xfb, 0x12, 0x02, 0x00]);
    // local.set 4 = array.new_elem 3 0 (0, 2)
    f0.extend_from_slice(&[0x41, 0, 0x41, 2, 0xfb, 0x0a, 0x03, 0x00, 0x21, 4]);
    // array.init_elem 3 0 (local 4, 0, 0, 2)
    f0.extend_from_slice(&[0x20, 4, 0x41, 0, 0x41, 0, 0x41, 2, 0xfb, 0x13, 0x03, 0x00]);
    // array.new_fixed 2 2 (1, 2) -> drop
    f0.extend_from_slice(&[0x41, 1, 0x41, 2, 0xfb, 0x08, 0x02, 0x02, 0x1a]);
    // array.new_default 2 (4) -> array.len -> drop
    f0.extend_from_slice(&[0x41, 4, 0xfb, 0x07, 0x02, 0xfb, 0x0f, 0x1a]);
    // struct.new_default 0 -> ref.test (ref 0) -> drop
    f0.extend_from_slice(&[0xfb, 0x01, 0x00, 0xfb, 0x14, 0x00, 0x1a]);
    // extern.convert_any(ref.i31(5)) -> drop
    f0.extend_from_slice(&[0x41, 5, 0xfb, 0x1c, 0xfb, 0x1b, 0x1a]);
    // Compute result using live local 2 (struct.get 1 0 after ref.cast 0), local 3 (array.get_u 2),
    // local 4 (array.get 3 -> ref.cast i31 -> i31.get_s + i31.get_u), and ref.eq:
    f0.extend_from_slice(&[
        0x20, 2, 0xfb, 0x16, 0x00, // ref.cast (ref 0)
        0xfb, 0x02, 0x00, 0x00, // struct.get 0 0
        0x20, 3, 0x41, 0, 0xfb, 0x0d, 0x02, // array.get_u 2 (local 3, 0)
        0x6a, // i32.add
        0x20, 4, 0x41, 0, 0xfb, 0x0b, 0x03, // array.get 3 (local 4, 0)
        0xfb, 0x16, 0x6c, // ref.cast (ref i31)
        0xfb, 0x1d, // i31.get_s
        0x6a, // i32.add
        0x20, 2, 0x20, 2, 0xd3, // ref.eq
        0x6a, // i32.add
        0x23, 0, 0xfb, 0x02, 0x00, 0x00, // global.get 0 -> struct.get 0 0
        0x6a, // i32.add
    ]);

    let mut body_bytes = Vec::new();
    leb_u32(&mut body_bytes, 4); // 4 local decl groups
    body_bytes.extend_from_slice(&[1, 0x63, 0x01]); // (ref null 1)
    body_bytes.extend_from_slice(&[1, 0x63, 0x02]); // (ref null 2)
    body_bytes.extend_from_slice(&[1, 0x63, 0x03]); // (ref null 3)
    body_bytes.extend_from_slice(&[1, 0x6e]); // anyref
    body_bytes.extend_from_slice(&f0);
    body_bytes.push(0x0b);
    let mut code_payload = Vec::new();
    leb_u32(&mut code_payload, 1);
    leb_u32(&mut code_payload, body_bytes.len() as u32);
    code_payload.extend_from_slice(&body_bytes);

    let wasm_gc = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[4]),
        section(6, &glob_body),
        export_sec(&[("gc_ops", 0, 0)]),
        section(9, &elem_body),
        datacount,
        section(10, &code_payload),
        section(11, &data_body),
    ]);

    for opt in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm_gc,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: opt,
                ..Default::default()
            },
        )
        .expect("aarch64 StoreCdylib GC compilation must succeed");

        let label = if opt {
            "a64_store_gc_opt"
        } else {
            "a64_store_gc_noopt"
        };
        let (meta, flags, code_start, code_end, sp_hdr, _init_fn) =
            verify_store_elf_and_desc(label, &img);

        assert_ne!(flags & 1, 0, "{label}: flags bit0 (uses_gc) must be set");
        assert!(meta.uses_gc);
        assert_eq!(meta.n_defs, 1);
        assert_eq!(meta.exported_funcs.len(), 1);
        assert_eq!(meta.exported_funcs[0].0, "gc_ops");
        assert_eq!(meta.passive_gc_elem_ranges.len(), 1);
        assert_ne!(sp_hdr, 0, "{label}: GC module must emit safepoint_header");

        // Inspect SafepointHeader + sorted SafepointEntry table directly from `.rodata`!
        let ro_off = (sp_hdr - img.rodata_vaddr) as usize;
        let num_entries = u32::from_le_bytes(img.rodata[ro_off..ro_off + 4].try_into().unwrap());
        let entries_rel =
            i32::from_le_bytes(img.rodata[ro_off + 8..ro_off + 12].try_into().unwrap());
        let slots_rel =
            i32::from_le_bytes(img.rodata[ro_off + 12..ro_off + 16].try_into().unwrap());
        // Under `opt = true`, dead/non-escaping `struct.new`/`struct.new_default`/`array.new_fixed`
        // allocations (including those tested only by `ref.test`/`ref.eq`) are scalar-replaced,
        // leaving 3 live allocations (`any.convert_extern`, `array.new_data`, `array.new_elem`).
        let min_safepoints = if opt { 3 } else { 4 };
        assert!(
            num_entries >= min_safepoints,
            "{label}: expected at least {min_safepoints} GC allocation safepoints, got {num_entries}"
        );
        assert_eq!(entries_rel, 16);
        assert_eq!(slots_rel, 16 + (num_entries as i32) * 16);

        let code_len = (code_end - code_start) as u32;
        let mut prev_pc: Option<u32> = None;
        let mut saw_live_root_slot = false;
        for i in 0..num_entries as usize {
            let eoff = ro_off + (entries_rel as usize) + i * 16;
            let pc_rel = u32::from_le_bytes(img.rodata[eoff..eoff + 4].try_into().unwrap());
            let frame_ret_off =
                u32::from_le_bytes(img.rodata[eoff + 4..eoff + 8].try_into().unwrap());
            let num_slots =
                u32::from_le_bytes(img.rodata[eoff + 12..eoff + 16].try_into().unwrap());
            assert!(pc_rel < code_len && (pc_rel & 3) == 0);
            assert_eq!(
                frame_ret_off & 15,
                8,
                "{label}: AArch64 frame_caller_ret_off must be frame_size - 8 (== 8 mod 16)"
            );
            if let Some(p) = prev_pc {
                assert!(
                    pc_rel > p,
                    "{label}: safepoint table must be strictly sorted"
                );
            }
            prev_pc = Some(pc_rel);
            if num_slots & ((1 << 27) - 1) != 0 {
                saw_live_root_slot = true;
            }
        }
        assert!(
            saw_live_root_slot,
            "{label}: expected live GC reference slot across allocation safepoint"
        );
    }
}

#[test]
fn aarch64_store_cdylib_threads_atomics_and_disasm() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };

    // Shared memory: flags = 0x03 (has_max | shared), min = 1, max = 4
    let mem_sec = section(5, &[0x01, 0x03, 0x01, 0x04]);

    // f0(addr: i32, val: i32) -> i32: exercises atomic.fence, load/store (8/16/32/64),
    // RMW add/sub/and/or/xor/xchg, cmpxchg (32 & 64), atomic.wait32/wait64, atomic.notify!
    let mut f0 = Vec::new();
    // atomic.fence (0xfe 0x03 0x00)
    f0.extend_from_slice(&[0xfe, 0x03, 0x00]);
    // i32.atomic.store (align=2, off=0)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x17, 0x02, 0x00]);
    // i32.atomic.store8 (align=0, off=4)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x19, 0x00, 0x04]);
    // i32.atomic.store16 (align=1, off=8)
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x1a, 0x01, 0x08]);
    // i64.atomic.store (align=3, off=16)
    f0.extend_from_slice(&[0x20, 0, 0x42, 42, 0xfe, 0x18, 0x03, 0x10]);
    // i32.atomic.rmw.add / sub / and / or / xor / xchg
    for subop in [0x1eu8, 0x25, 0x2c, 0x33, 0x3a, 0x41] {
        f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, subop, 0x02, 0x00, 0x1a]);
    }
    // i32.atomic.rmw8.add_u & rmw16.add_u
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x20, 0x00, 0x04, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0xfe, 0x21, 0x01, 0x08, 0x1a]);
    // i64.atomic.rmw.add
    f0.extend_from_slice(&[0x20, 0, 0x42, 1, 0xfe, 0x1f, 0x03, 0x10, 0x1a]);
    // i32.atomic.rmw.cmpxchg & i64.atomic.rmw.cmpxchg
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0x41, 7, 0xfe, 0x48, 0x02, 0x00, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x42, 42, 0x42, 43, 0xfe, 0x49, 0x03, 0x10, 0x1a]);
    // memory.atomic.wait32, memory.atomic.wait64, memory.atomic.notify
    f0.extend_from_slice(&[0x20, 0, 0x20, 1, 0x42, 0, 0xfe, 0x01, 0x02, 0x00, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x42, 0, 0x42, 0, 0xfe, 0x02, 0x03, 0x10, 0x1a]);
    f0.extend_from_slice(&[0x20, 0, 0x41, 1, 0xfe, 0x00, 0x02, 0x00, 0x1a]);
    // Return i32.atomic.load + i32.atomic.load8_u + i32.atomic.load16_u + i32.wrap_i64(i64.atomic.load)
    f0.extend_from_slice(&[
        0x20, 0, 0xfe, 0x10, 0x02, 0x00, // i32.atomic.load
        0x20, 0, 0xfe, 0x12, 0x00, 0x04, // i32.atomic.load8_u
        0x6a, // add
        0x20, 0, 0xfe, 0x13, 0x01, 0x08, // i32.atomic.load16_u
        0x6a, // add
        0x20, 0, 0xfe, 0x11, 0x03, 0x10, // i64.atomic.load
        0xa7, // i32.wrap_i64
        0x6a, // add
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[0x7f])]),
        func_sec(&[0]),
        mem_sec,
        export_sec(&[("atomic_ops", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[], &f0)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            ..Default::default()
        },
    )
    .expect("aarch64 StoreCdylib Wasm Threads compilation must succeed");

    let (meta, flags, _, _, sp_hdr, _) = verify_store_elf_and_desc("a64_store_threads", &img);
    assert_ne!(flags & 4, 0, "flags bit2 (uses_threads) must be set");
    assert_eq!(sp_hdr, 0, "non-GC module must have null safepoint_header");
    assert!(meta.uses_threads);
    assert_eq!(meta.defined_mems.len(), 1);
    assert!(meta.defined_mems[0].5, "defined memory must be shared");

    // Confirm real ARMv8-A atomic & barrier instructions appear in llvm-objdump output!
    let dir = std::env::temp_dir().join(format!("wtime-a64-atomics-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.so");
    std::fs::write(&path, &img.elf).unwrap();
    let out = Command::new("llvm-objdump")
        .args(["--triple=aarch64", "-d", path.to_str().unwrap()])
        .output()
        .expect("llvm-objdump required");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success());
    let disasm = String::from_utf8_lossy(&out.stdout);
    for mnemonic in ["dmb", "ldar", "stlr", "ldaxr", "stlxr", "clrex"] {
        assert!(
            disasm.contains(mnemonic),
            "expected `{mnemonic}` in AArch64 Wasm Threads disassembly"
        );
    }
}

#[test]
fn aarch64_store_cdylib_imports_exports_tables_mems_globals_eh() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    // Types:
    //   0: (func (param i32 i64 f32 f64 v128 i32 i32 i32 i32 i32) (result i32 i64 f32 f64 v128 i32 i32 i32 i32))
    //      -> exercises stack args AND overflow return buffer in BOTH host & export trampolines!
    //   1: (func (param i32) (result i32))
    //   2: (func (param i32))  -- tag payload type
    //   3: (func)              -- start func
    let big_params: &[u8] = &[0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f];
    let big_rets: &[u8] = &[0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x7f, 0x7f, 0x7f, 0x7f];
    let t_sec = type_sec(&[
        (big_params, big_rets),
        (&[0x7f], &[0x7f]),
        (&[0x7f], &[]),
        (&[], &[]),
    ]);

    // Imports (5 total: 1 func, 1 table, 1 mem, 1 global, 1 tag):
    let mut imp_body = Vec::new();
    let push_str = |buf: &mut Vec<u8>, s: &str| {
        leb_u32(buf, s.len() as u32);
        buf.extend_from_slice(s.as_bytes());
    };
    leb_u32(&mut imp_body, 5);
    // 1. func "env" "host_big" type 0
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "host_big");
    imp_body.extend_from_slice(&[0x00, 0x00]);
    // 2. table "env" "imp_tbl" funcref min=2 max=8
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_tbl");
    imp_body.extend_from_slice(&[0x01, 0x70, 0x01, 0x02, 0x08]);
    // 3. memory "env" "imp_mem" min=1 max=4
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_mem");
    imp_body.extend_from_slice(&[0x02, 0x01, 0x01, 0x04]);
    // 4. global "env" "imp_glob" (mut i32)
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_glob");
    imp_body.extend_from_slice(&[0x03, 0x7f, 0x01]);
    // 5. tag "env" "imp_tag" type 2
    push_str(&mut imp_body, "env");
    push_str(&mut imp_body, "imp_tag");
    imp_body.extend_from_slice(&[0x04, 0x00, 0x02]);

    // Defined functions:
    //   func 1 (def 0): type 0 -> calls imported func 0 (`host_big`)
    //   func 2 (def 1): type 1 -> throws/catches with try_table + tag 1, calls table 0 via call_indirect, uses mem 0 & 1, global 0 & 1
    //   func 3 (def 2): type 3 -> start func
    let f_sec = func_sec(&[0, 1, 3]);
    // Defined table 1: funcref min=1 max=4
    let tbl_sec = section(4, &[0x01, 0x70, 0x01, 0x01, 0x04]);
    // Defined memory 1: min=1 max=2
    let mem_sec = section(5, &[0x01, 0x01, 0x01, 0x02]);
    // Defined tag 1: type 2 (section 13)
    let tag_sec = section(13, &[0x01, 0x00, 0x02]);
    // Defined global 1: (mut i64) = 1234
    let mut glob_body = Vec::new();
    glob_body.extend_from_slice(&[0x01, 0x7e, 0x01, 0x42, 0xd2, 0x09, 0x0b]);
    let glob_sec = section(6, &glob_body);
    // Start section (section 8): func 3
    let start_sec = section(8, &[0x03]);
    // Active element segment placing func 2 into table 0 slot 0
    let elem_sec = section(9, &[0x01, 0x00, 0x41, 0x00, 0x0b, 0x01, 0x02]);

    // Export func, mem, table, global, tag
    let exp_sec = export_sec(&[
        ("call_big", 0, 1),
        ("eh_and_misc", 0, 2),
        ("def_tbl", 1, 1),
        ("def_mem", 2, 1),
        ("def_glob", 3, 1),
        ("def_tag", 4, 1),
    ]);

    // func 1 body: forward all 10 params to imported func 0
    let mut b1 = Vec::new();
    for i in 0..10u8 {
        b1.extend_from_slice(&[0x20, i]);
    }
    b1.extend_from_slice(&[0x10, 0x00]); // call 0

    // func 2 body: try_table catching tag 1 (throws param 0), reads imp_glob, touches mem 1
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x02, 0x7f, // block (result i32)
        0x1f, 0x40, // try_table (empty result)
        0x01, // 1 catch clause
        0x00, 0x01, 0x00, // catch tag=1 -> label 0 (outer block expects i32!)
        0x20, 0, // local.get 0
        0x08, 0x01, // throw tag 1
        0x0b, // end try_table
        0x41, 0x00, // fallback i32.const 0
        0x0b, // end block
        0x23, 0x00, // global.get 0 (imported global)
        0x6a, // i32.add
        0x3f, 0x01, // memory.size 1 (multi-memory)
        0x6a, // i32.add
        0xfc, 0x10, 0x01, // table.size 1
        0x6a, // i32.add
        0x20, 0, 0x45, // if param == 0 -> call_indirect table 0 type 1
        0x04, 0x40, 0x41, 0x01, 0x41, 0x00, 0x11, 0x01, 0x00, 0x1a, 0x0b,
    ]);

    // func 3 (start): bump imported global 0 by 1
    let b3 = vec![0x23, 0x00, 0x41, 0x01, 0x6a, 0x24, 0x00];

    let wasm = wasm_module(&[
        t_sec,
        section(2, &imp_body),
        f_sec,
        tbl_sec,
        mem_sec,
        tag_sec,
        glob_sec,
        exp_sec,
        start_sec,
        elem_sec,
        code_sec(&[enc_body(&[], &b1), enc_body(&[], &b2), enc_body(&[], &b3)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            ..Default::default()
        },
    )
    .expect("aarch64 StoreCdylib full imports/exports/EH compilation must succeed");

    let (meta, flags, _, _, _, _) = verify_store_elf_and_desc("a64_store_full_eh", &img);
    assert_ne!(flags & 2, 0, "flags bit1 (uses_exceptions) must be set");
    assert!(meta.uses_exceptions);
    assert_eq!(meta.start_func, Some(3));
    assert_eq!(meta.imported_funcs.len(), 1);
    assert_eq!(meta.imported_tables.len(), 1);
    assert_eq!(meta.imported_mems.len(), 1);
    assert_eq!(meta.imported_globals.len(), 1);
    assert_eq!(meta.imported_tags.len(), 1);
    assert_eq!(meta.defined_mems.len(), 1);
    assert_eq!(meta.defined_tables.len(), 1);
    assert_eq!(meta.defined_globals.len(), 1);
    assert_eq!(meta.defined_tags.len(), 1);
    assert_eq!(meta.all_tag_layouts.len(), 2);
    assert_eq!(meta.exported_funcs.len(), 2);
    assert_eq!(meta.exported_tables.len(), 1);
    assert_eq!(meta.exported_mems.len(), 1);
    assert_eq!(meta.exported_globals.len(), 1);
    assert_eq!(meta.exported_tags.len(), 1);
    assert!(meta.host_tramp_sigs.len() >= 3);
    assert_eq!(meta.host_tramp_sigs.len(), meta.export_tramp_sigs.len());
}

fn encode_single_a64(emit: impl FnOnce(&mut super::asm::A64Asm)) -> u32 {
    let mut a = super::asm::A64Asm::new();
    emit(&mut a);
    assert_eq!(a.code.len(), 4);
    u32::from_le_bytes(a.code[0..4].try_into().unwrap())
}

fn a64_def_ranges(
    vm: &mut A64Vm,
    img: &A64CompiledImage,
    n_defs: usize,
) -> (u64, u64, u64, Vec<u64>, Vec<std::ops::Range<usize>>) {
    let desc = vm.alloc_seg(96);
    vm.x[0] = desc;
    vm.run_until_ret(img.export_vaddrs[0].1, 1000).unwrap();
    let code_start = vm.read_u64(desc + 16).unwrap();
    let code_end = vm.read_u64(desc + 24).unwrap();
    let sp_hdr = vm.read_u64(desc + 32).unwrap();
    let def_tbl = vm.read_u64(desc + 72).unwrap();
    let defs: Vec<u64> = (0..n_defs)
        .map(|i| {
            let rel = vm.read_u32(def_tbl + (i as u64) * 4).unwrap() as i32;
            def_tbl.wrapping_add_signed(i64::from(rel))
        })
        .collect();
    let mut sorted = defs.clone();
    sorted.sort_unstable();
    let ranges = defs
        .iter()
        .map(|&start| {
            let pos = sorted.binary_search(&start).unwrap();
            let end = sorted.get(pos + 1).copied().unwrap_or(code_end);
            (start - img.text_vaddr) as usize..(end - img.text_vaddr) as usize
        })
        .collect();
    (code_start, code_end, sp_hdr, defs, ranges)
}

fn decode_a64_safepoint_map(
    vm: &A64Vm,
    code_start: u64,
    sp_hdr: u64,
) -> (std::collections::BTreeMap<u64, (u32, u32, u32)>, u64) {
    assert_ne!(sp_hdr, 0);
    assert_eq!(
        vm.read_u32(sp_hdr + 4).unwrap(),
        crate::x64::gc_rt::STORE_WIDE_SAFEPOINTS_V2
    );
    let count = vm.read_u32(sp_hdr).unwrap();
    let entries = sp_hdr + u64::from(vm.read_u32(sp_hdr + 8).unwrap());
    let slots = sp_hdr + u64::from(vm.read_u32(sp_hdr + 12).unwrap());
    let mut maps = std::collections::BTreeMap::new();
    for i in 0..count {
        let at = entries + 16 * u64::from(i);
        let pc = code_start + u64::from(vm.read_u32(at).unwrap());
        maps.insert(
            pc,
            (
                vm.read_u32(at + 4).unwrap(),
                vm.read_u32(at + 8).unwrap(),
                vm.read_u32(at + 12).unwrap(),
            ),
        );
    }
    (maps, slots)
}

#[test]
fn aarch64_store_gc_alloc_batching_fast_slow_roots_and_barriers() {
    use super::asm::Reg;
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR, GC_OFF_STACK_CHAIN};
    use crate::x64::tests_unit::{
        code_sec, enc_str, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{
        OFF_MEM_RESERVE_BYTES, OFF_STORE_CANON_MAP, OFF_STORE_FUNC_REFS, OFF_STORE_INTERRUPT_WORD,
        OFF_STORE_PTR, STORE_OFF_GC_COLLECT_FN, STORE_OFF_HOST_CALL_FN, TRAP_ALLOC_FAILED,
    };
    use std::collections::BTreeMap;

    // Types:
    //   0: (struct (field (mut i32)) (field (mut i32)))               -> 16 bytes
    //   1: (array (mut i32))                                          -> array.new_fixed 3 = 24 bytes
    //   2: (struct (field (ref 0)) (field (ref 1)) (field (ref 0)) (field i32)) -> 40 bytes
    //   3: (func (param i32) (result i32))                            -> env.barrier / interleaved / spilled_batch
    //   4: (func (param i32 (ref null 0)) (result i32))               -> batched
    //   5: (array (mut (ref null 0)))                                 -> escape sink for spilled_batch (64 B for 7 elems)
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 6);
    ty_body.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x7f, 1]); // type 0
    ty_body.extend_from_slice(&[0x5e, 0x7f, 1]); // type 1
    ty_body.extend_from_slice(&[0x5f, 4, 0x64, 0, 0, 0x64, 1, 0, 0x64, 0, 0, 0x7f, 0]); // type 2
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 3
    ty_body.extend_from_slice(&[0x60, 2, 0x7f, 0x63, 0, 1, 0x7f]); // type 4
    ty_body.extend_from_slice(&[0x5e, 0x63, 0, 1]); // type 5

    // Import 0: env.barrier (i32) -> i32 (cannot be inlined; acts as a true call barrier)
    let mut imp_body = vec![1];
    enc_str(&mut imp_body, "env");
    enc_str(&mut imp_body, "barrier");
    imp_body.extend_from_slice(&[0x00, 0x03]);

    // Globals:
    //   0: (mut (ref null 2)) = ref.null 2
    //   1: (mut (ref null 0)) = ref.null 0
    //   2: (mut (ref null 1)) = ref.null 1
    //   3: (mut (ref null 5)) = ref.null 5
    let glob_body = vec![
        4, 0x63, 2, 1, 0xd0, 2, 0x0b, // global 0
        0x63, 0, 1, 0xd0, 0, 0x0b, // global 1
        0x63, 1, 1, 0xd0, 1, 0x0b, // global 2
        0x63, 5, 1, 0xd0, 5, 0x0b, // global 3
    ];

    let encode_raw = |locals: &[u8], body: &[u8]| -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(locals);
        raw.extend_from_slice(body);
        raw.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, raw.len() as u32);
        out.extend_from_slice(&raw);
        out
    };

    // def 0 (`batched(x: i32, prev: (ref null 0)) -> i32`):
    //   4 consecutive fixed allocations in one basic block totaling 16 + 24 + 16 + 40 = 96 bytes:
    //     s0 = struct.new 0 (x, x + 1)
    //     a0 = array.new_fixed 1 3 (x + 2, x + 3, x + 4)
    //     s1 = struct.new_default 0
    //     outer = struct.new 2 (s0, a0, s1, x + 5)
    //   Escapes `outer` to global 0 so SRA cannot eliminate the batch, then sums all fields + `prev`.
    let mut b_batched = Vec::new();
    b_batched.extend_from_slice(&[
        0x20, 0, 0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0, // s0 = struct.new 0 (x, x + 1)
        0x20, 0, 0x41, 2, 0x6a, 0x20, 0, 0x41, 3, 0x6a, 0x20, 0, 0x41, 4, 0x6a, 0xfb, 0x08, 1,
        3, // a0 = array.new_fixed 1 3 (x + 2, x + 3, x + 4)
        0xfb, 0x01, 0, // s1 = struct.new_default 0
        0x20, 0, 0x41, 5, 0x6a, // x + 5
        0xfb, 0x00, 2, // outer = struct.new 2 (s0, a0, s1, x + 5)
        0x22, 2, 0x24, 0, // local.tee 2; global.set 0 (outer)
    ]);
    // Sum all fields of outer + prev (live GC root across ReserveAndAlloc(96)!)
    b_batched.extend_from_slice(&[
        0x20, 2, 0xfb, 0x02, 2, 0, 0xfb, 0x02, 0, 0, // s0.0
        0x20, 2, 0xfb, 0x02, 2, 0, 0xfb, 0x02, 0, 1, 0x6a, // + s0.1
        0x20, 2, 0xfb, 0x02, 2, 1, 0x41, 0, 0xfb, 0x0b, 1, 0x6a, // + a0[0]
        0x20, 2, 0xfb, 0x02, 2, 1, 0x41, 1, 0xfb, 0x0b, 1, 0x6a, // + a0[1]
        0x20, 2, 0xfb, 0x02, 2, 1, 0x41, 2, 0xfb, 0x0b, 1, 0x6a, // + a0[2]
        0x20, 2, 0xfb, 0x02, 2, 2, 0xfb, 0x02, 0, 0, 0x6a, // + s1.0 (0)
        0x20, 2, 0xfb, 0x02, 2, 2, 0xfb, 0x02, 0, 1, 0x6a, // + s1.1 (0)
        0x20, 2, 0xfb, 0x02, 2, 3, 0x6a, // + outer.3
        0x20, 1, 0xfb, 0x02, 0, 0, 0x6a, // + prev.0
        0x20, 1, 0xfb, 0x02, 0, 1, 0x6a, // + prev.1
    ]);
    let f_batched = encode_raw(&[1, 1, 0x63, 2], &b_batched);

    // def 1 (`interleaved(x: i32) -> i32`):
    //   3 allocations separated by `call 0` (env.barrier) -> MUST NOT merge across calls!
    let mut b_inter = Vec::new();
    // local 1 = struct.new 0 (x, 1); global.set 1
    b_inter.extend_from_slice(&[0x20, 0, 0x41, 1, 0xfb, 0x00, 0, 0x22, 1, 0x24, 1]);
    // local 4 = call env.barrier(x)
    b_inter.extend_from_slice(&[0x20, 0, 0x10, 0, 0x21, 4]);
    // local 2 = struct.new 0 (x + 1, 2); global.set 1
    b_inter.extend_from_slice(&[
        0x20, 0, 0x41, 1, 0x6a, 0x41, 2, 0xfb, 0x00, 0, 0x22, 2, 0x24, 1,
    ]);
    // local 5 = call env.barrier(x + 1)
    b_inter.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a, 0x10, 0, 0x21, 5]);
    // local 3 = array.new_fixed 1 2 (x + 2, x + 3); global.set 2 (prevent SRA under opt=true)
    b_inter.extend_from_slice(&[
        0x20, 0, 0x41, 2, 0x6a, 0x20, 0, 0x41, 3, 0x6a, 0xfb, 0x08, 1, 2, 0x22, 3, 0x24, 2,
    ]);
    b_inter.extend_from_slice(&[
        0x20, 1, 0xfb, 0x02, 0, 0, 0x20, 2, 0xfb, 0x02, 0, 1, 0x6a, 0x20, 3, 0x41, 0, 0xfb, 0x0b,
        1, 0x6a, 0x20, 3, 0x41, 1, 0xfb, 0x0b, 1, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a,
    ]);
    let f_inter = encode_raw(&[3, 2, 0x63, 0, 1, 0x63, 1, 2, 0x7f], &b_inter);

    // def 2 (`spilled_batch(x: i32) -> i32`):
    //   7 consecutive `struct.new 0` (7 * 16 = 112 B) + 1 `array.new_fixed 5 7` (64 B) = 176 B
    //   escaped to global 3 (preventing SRA even under opt=true), with all 7 structs kept live
    //   across `call env.barrier(x)` — exercising both X19..X23 anchor folding AND spilled
    //   tail-offset fallback!
    let mut b_spilled = Vec::new();
    for i in 0..7u8 {
        b_spilled.extend_from_slice(&[
            0x20,
            0,
            0x41,
            i + 1,
            0x6a,
            0x41,
            (i + 1) * 5,
            0xfb,
            0x00,
            0,
            0x22,
            1 + i, // local.tee (leaves ref on stack for array.new_fixed 5 7!)
        ]);
    }
    b_spilled.extend_from_slice(&[0xfb, 0x08, 5, 7, 0x24, 3]); // array.new_fixed 5 7; global.set 3
    b_spilled.extend_from_slice(&[0x20, 0, 0x10, 0]); // call env.barrier(x) with all 7 structs live!
    for i in 0..7u8 {
        b_spilled.extend_from_slice(&[
            0x20,
            1 + i,
            0xfb,
            0x02,
            0,
            0,
            0x6a,
            0x20,
            1 + i,
            0xfb,
            0x02,
            0,
            1,
            0x6a,
        ]);
    }
    let f_spilled = encode_raw(&[1, 7, 0x63, 0], &b_spilled);

    let wasm = wasm_module(&[
        section(1, &ty_body),
        section(2, &imp_body),
        func_sec(&[4, 3, 3]),
        section(6, &glob_body),
        export_sec(&[
            ("batched", 0, 1),
            ("interleaved", 0, 2),
            ("spilled_batch", 0, 3),
        ]),
        code_sec(&[f_batched, f_inter, f_spilled]),
    ]);

    let bump_store_word = encode_single_a64(|a| {
        a.str_uimm(true, Reg::X17, Reg::X16, GC_OFF_ALLOC_PTR as u32);
    });

    for opt in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: opt,
                ..Default::default()
            },
        )
        .expect("aarch64 StoreCdylib batching compile must succeed");
        verify_store_elf_and_desc(
            if opt {
                "a64_batch_opt"
            } else {
                "a64_batch_noopt"
            },
            &img,
        );

        let mut vm = A64Vm::new(&img);
        let (code_start, _code_end, sp_hdr, defs, ranges) = a64_def_ranges(&mut vm, &img, 3);
        let (sp_maps, sp_slots) = decode_a64_safepoint_map(&vm, code_start, sp_hdr);

        let count_bump_stores = |r: &std::ops::Range<usize>| {
            img.text[r.clone()]
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&w| u32::from_le_bytes(w) == bump_store_word)
                .count()
        };
        let count_anchor_adds = |r: &std::ops::Range<usize>| {
            img.text[r.clone()]
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&w| {
                    let insn = u32::from_le_bytes(w);
                    let rn = (insn >> 5) & 31;
                    let imm12 = (insn >> 10) & 0xfff;
                    (insn & 0xffc0_001f) == 0x9100_0011
                        && (rn <= 15 || (19..=23).contains(&rn) || (25..=27).contains(&rn))
                        && imm12 > 0
                })
                .count()
        };
        let count_safepoints = |r: &std::ops::Range<usize>| {
            let start_va = img.text_vaddr + r.start as u64;
            let end_va = img.text_vaddr + r.end as u64;
            sp_maps
                .keys()
                .filter(|&&pc| (start_va..end_va).contains(&pc))
                .count()
        };

        // 1. Machine-code verification: 4-object batch folds to 1 bump store + 1 safepoint + anchor ADDs!
        assert_eq!(
            count_bump_stores(&ranges[0]),
            1,
            "opt={opt}: 4 consecutive fixed allocs must emit exactly 1 bump-pointer store"
        );
        assert_eq!(
            count_safepoints(&ranges[0]),
            1,
            "opt={opt}: 4 consecutive fixed allocs must fold to 1 GC safepoint"
        );
        assert!(
            count_anchor_adds(&ranges[0]) >= 2,
            "opt={opt}: expected in-register `add x17, x_anchor, #delta` derivations in batched fn"
        );

        // 2. Interleaved allocations across calls MUST NOT merge!
        assert_eq!(
            count_bump_stores(&ranges[1]),
            3,
            "opt={opt}: allocations separated by calls must NOT fold"
        );
        assert_eq!(
            count_safepoints(&ranges[1]),
            5,
            "opt={opt}: 3 unbatched allocs + 2 calls must emit 5 safepoints"
        );

        // 3. 7-object spilled batch folds to 1 bump store + 2 safepoints (1 batch + 1 call)!
        assert_eq!(
            count_bump_stores(&ranges[2]),
            1,
            "opt={opt}: 7 consecutive fixed allocs must fold to 1 bump-pointer store"
        );
        assert_eq!(
            count_safepoints(&ranges[2]),
            2,
            "opt={opt}: 7 folded allocs + 1 call must emit 2 safepoints"
        );

        // Set up Store runtime state in A64Vm.
        let desc = vm.alloc_seg(96);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 1000).unwrap();
        let host_tramp_tbl = vm.read_u64(desc + 80).unwrap();
        let host_tramp = host_tramp_tbl
            .wrapping_add_signed(i64::from(vm.read_u32(host_tramp_tbl).unwrap() as i32));

        let ctx = vm.alloc_seg(4096);
        let state = vm.alloc_seg(4096);
        let canon = vm.alloc_seg(64);
        let refs = vm.alloc_seg(32);
        let funcref = vm.alloc_seg(32);
        let host_ctx = vm.alloc_seg(64);
        let mem_desc = vm.alloc_seg(32);
        let int_word = vm.alloc_seg(16);
        let gc_hook = vm.alloc_seg(8);
        let host_hook = vm.alloc_seg(8);
        let heap1 = vm.alloc_seg(4096);
        let heap2 = vm.alloc_seg(4096);
        // Populate canonical header words at `canon + (n_types + cid) * 4`:
        // 6 types total -> header words start at offset 24.
        for i in 0..6u32 {
            let hdr = (i << 3) | if i == 1 || i == 5 { 4 } else { 2 };
            vm.write_bytes(canon + 24 + u64::from(i) * 4, &hdr.to_le_bytes())
                .unwrap();
        }
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (ctx + OFF_STORE_FUNC_REFS as u64, refs),
            (ctx + OFF_MEM_RESERVE_BYTES as u64, mem_desc),
            (ctx + OFF_STORE_INTERRUPT_WORD as u64, int_word),
            (refs, funcref),
            (funcref, host_tramp),
            (funcref + 8, host_ctx),
            (host_ctx + 16, state),
            (host_ctx + 24, mem_desc),
            (state + STORE_OFF_GC_COLLECT_FN as u64, gc_hook),
            (state + STORE_OFF_HOST_CALL_FN as u64, host_hook),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }

        // Pre-allocate live `prev` struct (16 bytes: hdr + field0=100 + field1=200).
        let prev_orig = vm.alloc_seg(16);
        vm.write_bytes(prev_orig, &2u64.to_le_bytes()).unwrap();
        vm.write_bytes(prev_orig + 8, &100i32.to_le_bytes())
            .unwrap();
        vm.write_bytes(prev_orig + 12, &200i32.to_le_bytes())
            .unwrap();

        // (a) Fast path for `batched(10, prev)`: plenty of nursery space -> 0 collects!
        vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap1.to_le_bytes())
            .unwrap();
        vm.write_bytes(
            state + GC_OFF_ALLOC_LIMIT as u64,
            &(heap1 + 4096).to_le_bytes(),
        )
        .unwrap();
        vm.x[28] = ctx;
        vm.x[0] = 10;
        vm.x[1] = prev_orig;
        vm.run_until_ret(defs[0], 50_000).unwrap();
        assert_eq!(vm.x[16], 0, "opt={opt}: fast path must not trap");
        // 10 + 11 + (12 + 13 + 14) + 0 + 0 + 15 + 100 + 200 = 375
        assert_eq!(vm.x[0] as i32, 375);
        assert_eq!(
            vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap(),
            heap1 + 80,
            "opt={opt}: 4-object batch must advance alloc_ptr by exactly 80 bytes"
        );
        // Verify all 4 objects in `[heap1 .. heap1 + 80]` were initialized cleanly!
        assert_eq!(vm.read_u32(heap1 + 8).unwrap() as i32, 10);
        assert_eq!(vm.read_u32(heap1 + 12).unwrap() as i32, 11);
        assert_eq!(vm.read_u32(heap1 + 16 + 4).unwrap(), 3); // array len
        assert_eq!(vm.read_u32(heap1 + 16 + 8).unwrap() as i32, 12);
        assert_eq!(vm.read_u32(heap1 + 16 + 12).unwrap() as i32, 13);
        assert_eq!(vm.read_u32(heap1 + 16 + 16).unwrap() as i32, 14);
        assert_eq!(vm.read_u64(heap1 + 40 + 8).unwrap(), 0); // struct.new_default zeroed!
        assert_eq!(vm.read_u32(heap1 + 56 + 8).unwrap(), (heap1 >> 1) as u32); // outer.0 == s0 (compressed)
        assert_eq!(
            vm.read_u32(heap1 + 56 + 12).unwrap(),
            ((heap1 + 16) >> 1) as u32
        ); // outer.1 == a0
        assert_eq!(
            vm.read_u32(heap1 + 56 + 16).unwrap(),
            ((heap1 + 40) >> 1) as u32
        ); // outer.2 == s1
        assert_eq!(vm.read_u32(heap1 + 56 + 20).unwrap() as i32, 15); // outer.3 == x + 5

        // (b) Forced-GC slow path for `batched(20, prev)`:
        //     Limit has room for object 0 (16 B) + extra (32 B total), NOT for full 80 B batch!
        //     Must trigger GC ONCE requesting 80 B, relocate `prev`, poison old `prev`, and fit all 4
        //     objects inside tight `heap2 .. heap2 + 80`.
        let prev_gc = vm.alloc_seg(16);
        vm.write_bytes(prev_gc, &2u64.to_le_bytes()).unwrap();
        vm.write_bytes(prev_gc + 8, &100i32.to_le_bytes()).unwrap();
        vm.write_bytes(prev_gc + 12, &200i32.to_le_bytes()).unwrap();
        vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap1.to_le_bytes())
            .unwrap();
        vm.write_bytes(
            state + GC_OFF_ALLOC_LIMIT as u64,
            &(heap1 + 32).to_le_bytes(),
        )
        .unwrap();
        vm.x[28] = ctx;
        vm.x[0] = 20;
        vm.x[1] = prev_gc;
        vm.x[30] = RET_SENTINEL;
        vm.pc = defs[0];
        let mut collects = 0usize;
        let mut relocated_prev = false;
        for _ in 0..50_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc == gc_hook {
                collects += 1;
                assert_eq!(
                    vm.x[1], 80,
                    "opt={opt}: ReserveAndAlloc slow path must request full batch size 80 B"
                );
                let ret = vm.x[2];
                let ret_pc = vm.read_u64(ret).unwrap();
                let &(frame, first, packed) = sp_maps
                    .get(&ret_pc)
                    .expect("missing safepoint at ReserveAndAlloc");
                let sp = ret + 8;
                let live = (packed >> 22) & 31;
                let count = packed & 0x3f_ffff;
                let mut root_addrs = Vec::new();
                for i in 0..count {
                    root_addrs.push(
                        sp + u64::from(vm.read_u32(sp_slots + 4 * u64::from(first + i)).unwrap()),
                    );
                }
                for i in 0..5u64 {
                    if (live & (1 << i)) != 0 {
                        root_addrs.push(ret - 16 - 8 * i);
                    }
                }
                assert_eq!(frame & 15, 8);
                for addr in root_addrs {
                    if vm.read_u64(addr).unwrap() == prev_gc {
                        let moved = vm.alloc_seg(16);
                        let bytes = vm.read_bytes(prev_gc, 16).unwrap().to_vec();
                        vm.write_bytes(moved, &bytes).unwrap();
                        vm.write_bytes(prev_gc, &[0xde; 16]).unwrap(); // poison old copy!
                        vm.write_bytes(addr, &moved.to_le_bytes()).unwrap();
                        relocated_prev = true;
                    }
                }
                vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap2.to_le_bytes())
                    .unwrap();
                vm.write_bytes(
                    state + GC_OFF_ALLOC_LIMIT as u64,
                    &(heap2 + 80).to_le_bytes(),
                )
                .unwrap();
                vm.x[0] = 0;
                vm.pc = vm.x[30];
            } else {
                vm.step().unwrap();
            }
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], 0);
        assert_eq!(collects, 1, "opt={opt}: batch must collect exactly once");
        assert!(
            relocated_prev,
            "opt={opt}: live `prev` GC root must be present at ReserveAndAlloc safepoint"
        );
        // 20 + 21 + (22 + 23 + 24) + 0 + 0 + 25 + 100 + 200 = 435
        assert_eq!(vm.x[0] as i32, 435);
        assert_eq!(
            vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap(),
            heap2 + 80
        );

        // (c) OOM slow path cleanly traps with TRAP_ALLOC_FAILED.
        vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap1.to_le_bytes())
            .unwrap();
        vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &heap1.to_le_bytes())
            .unwrap();
        vm.x[28] = ctx;
        vm.x[0] = 5;
        vm.x[1] = prev_orig;
        vm.x[30] = RET_SENTINEL;
        vm.pc = defs[0];
        for _ in 0..50_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc == gc_hook {
                assert_eq!(vm.x[1], 80);
                vm.x[0] = u64::from(TRAP_ALLOC_FAILED);
                vm.pc = vm.x[30];
            } else {
                vm.step().unwrap();
            }
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], u64::from(TRAP_ALLOC_FAILED));

        // (d) Spilled 7-object batch (`spilled_batch(10)`) with forced GC at batch start AND
        //     copying GC inside `env.barrier` relocating all 7 live structs (5 regs + 2 spill slots)!
        let heap3 = vm.alloc_seg(4096);
        vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap3.to_le_bytes())
            .unwrap();
        vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &heap3.to_le_bytes())
            .unwrap();
        vm.x[28] = ctx;
        vm.x[0] = 10;
        vm.x[30] = RET_SENTINEL;
        vm.pc = defs[2];
        let mut spilled_collects = 0usize;
        let mut barrier_calls = 0usize;
        let mut moved_ptrs = Vec::new();
        for _ in 0..50_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc == gc_hook {
                spilled_collects += 1;
                assert_eq!(
                    vm.x[1], 152,
                    "opt={opt}: 7-struct + 7-elem-array batch must request 152 B"
                );
                vm.write_bytes(
                    state + GC_OFF_ALLOC_LIMIT as u64,
                    &(heap3 + 152).to_le_bytes(),
                )
                .unwrap();
                vm.x[0] = 0;
                vm.pc = vm.x[30];
            } else if vm.pc == host_hook {
                barrier_calls += 1;
                let chain = vm.read_u64(state + GC_OFF_STACK_CHAIN as u64).unwrap();
                let ret = vm.read_u64(chain + 16).unwrap();
                let &(frame, first, packed) = sp_maps
                    .get(&vm.read_u64(ret).unwrap())
                    .expect("missing safepoint at barrier call");
                assert_eq!(frame & 15, 8);
                let sp = ret + 8;
                let live = (packed >> 22) & 31;
                let count = packed & 0x3f_ffff;
                assert_eq!(
                    live, 0b11111,
                    "opt={opt}: all 5 X19..X23 roots must be live"
                );
                assert!(
                    count >= 2,
                    "opt={opt}: at least 2 spilled roots must be live"
                );
                let mut root_addrs = Vec::new();
                for i in 0..count {
                    root_addrs.push(
                        sp + u64::from(vm.read_u32(sp_slots + 4 * u64::from(first + i)).unwrap()),
                    );
                }
                for i in 0..5u64 {
                    if (live & (1 << i)) != 0 {
                        root_addrs.push(ret - 16 - 8 * i);
                    }
                }
                let mut fwd = BTreeMap::new();
                for addr in root_addrs {
                    let old = vm.read_u64(addr).unwrap();
                    if old == 0 {
                        continue;
                    }
                    let new = *fwd.entry(old).or_insert_with(|| {
                        assert!(!moved_ptrs.contains(&old));
                        let bytes = vm.read_bytes(old, 16).unwrap().to_vec();
                        let new = vm.alloc_seg(16);
                        vm.write_bytes(new, &bytes).unwrap();
                        vm.write_bytes(old, &[0xcc; 16]).unwrap();
                        moved_ptrs.push(old);
                        new
                    });
                    vm.write_bytes(addr, &new.to_le_bytes()).unwrap();
                }
                // Return `77` from env.barrier(10) into `rets_ptr` (`X3`).
                vm.write_bytes(vm.x[3], &77u64.to_le_bytes()).unwrap();
                vm.x[0] = 0;
                vm.pc = vm.x[30];
            } else {
                vm.step().unwrap();
            }
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], 0);
        assert_eq!(spilled_collects, 1);
        assert_eq!(barrier_calls, 1);
        assert_eq!(moved_ptrs.len(), 7, "all 7 batched structs must relocate");
        // barrier(77) + sum_{i=1..=7} ((10 + i) + 5*i) = 77 + 70 + 28 + 140 = 315
        assert_eq!(vm.x[0] as i32, 315);
    }
}

#[test]
fn aarch64_store_loop_interrupt_hoist_cold_stub_and_pressure_fallback() {
    use super::asm::Reg;
    use crate::x64::tests_unit::{code_sec, enc_body, export_sec, func_sec, type_sec, wasm_module};
    use crate::x64::{
        NativeStartupFunction, NativeStartupPlan, OFF_STORE_INTERRUPT_WORD, TRAP_STOP_ITER,
    };

    // f0 = bump(x: i32) -> i32: x + 1
    let f0 = enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]);

    // f1 = multi_loop_hoisted(n: i32) -> i32:
    //   Two consecutive counted loops (2 loop headers!), low register pressure -> X23 is free!
    let mut b1 = Vec::new();
    // Loop 1: acc += i * 3 + 1 for i in 0..n
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, // i = 0
        0x41, 0, 0x21, 2, // acc = 0
        0x03, 0x40, // loop 1
        0x20, 1, 0x20, 0, 0x48, // i <s n
        0x04, 0x40, // if
        0x20, 2, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x6a, 0x21, 2, // acc += i*3 + 1
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 1, // br loop 1
        0x0b, 0x0b, // end if, end loop 1
    ]);
    // Loop 2: acc += i * 5 + 2 for i in 0..n
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, // i = 0
        0x03, 0x40, // loop 2
        0x20, 1, 0x20, 0, 0x48, // i <s n
        0x04, 0x40, // if
        0x20, 2, 0x20, 1, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0x6a, 0x21, 2, // acc += i*5 + 2
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 1, // br loop 2
        0x0b, 0x0b, // end if, end loop 2
        0x20, 2, // return acc
    ]);
    let f1 = enc_body(&[(2, 0x7f)], &b1);

    // f2 = multi_loop_high_pressure(a0, a1, a2, a3, a4, a5, n: i32) -> i32:
    //   Two loops calling `f0` inside each loop while keeping all 6 params + n + i + acc live
    //   across every call -> saturates all 5 callee-saved GP regs X19..X23 (forcing fallback!).
    let mut b2 = Vec::new();
    // Loop 1: acc = 0; i = 0; while i < n { acc += call f0(i) + a0 + a1 + a2; i += 1 }
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 7, // i = 0
        0x41, 0, 0x21, 8, // acc = 0
        0x03, 0x40, // loop 1
        0x20, 7, 0x20, 6, 0x48, // i <s n
        0x04, 0x40, // if
        0x20, 8, 0x20, 7, 0x10, 0, 0x6a, // acc + bump(i)
        0x20, 0, 0x6a, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x21, 8, // + a0 + a1 + a2
        0x20, 7, 0x41, 1, 0x6a, 0x21, 7, // i += 1
        0x0c, 1, // br loop 1
        0x0b, 0x0b,
    ]);
    // Loop 2: i = 0; while i < n { acc += call f0(i) + a3 + a4 + a5; i += 1 }
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 7, // i = 0
        0x03, 0x40, // loop 2
        0x20, 7, 0x20, 6, 0x48, // i <s n
        0x04, 0x40, // if
        0x20, 8, 0x20, 7, 0x10, 0, 0x6a, // acc + bump(i)
        0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a, 0x21, 8, // + a3 + a4 + a5
        0x20, 7, 0x41, 1, 0x6a, 0x21, 7, // i += 1
        0x0c, 1, // br loop 2
        0x0b, 0x0b, // end if, end loop 2
        0x20, 8, 0x20, 0, 0x6a, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20,
        5, 0x6a,
    ]);
    let f2 = enc_body(&[(2, 0x7f)], &b2);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f; 7], &[0x7f])]),
        func_sec(&[0, 0, 1]),
        export_sec(&[("hoisted", 0, 1), ("high_pressure", 0, 2)]),
        code_sec(&[f0, f1, f2]),
    ]);

    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: false,
        ..Default::default()
    };
    let img = compile_wasm_to_aarch64_for_test(&wasm, &opts).unwrap();
    verify_store_elf_and_desc("a64_loop_int_hoist", &img);

    let mut vm = A64Vm::new(&img);
    let (_code_start, _code_end, _sp_hdr, defs, ranges) = a64_def_ranges(&mut vm, &img, 3);

    // 1. Machine-code inspection on `multi_loop_hoisted` (def 1):
    //    - Must load `[x28, #OFF_STORE_INTERRUPT_WORD]` ONCE into a callee-saved reg X19..=X23!
    //    - Must emit 2 `ldr w16, [x_hoist, #0]` polls and 2 `cbnz w16, target` branches targeting
    //      the EXACT SAME shared cold interrupt trap stub!
    let ldr_int_word_into = |r: Reg| {
        encode_single_a64(|a| {
            a.ldr_uimm(true, r, Reg::X28, OFF_STORE_INTERRUPT_WORD as u32);
        })
    };
    let f1_words: Vec<u32> = img.text[ranges[1].clone()]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    let f1_int_loads: Vec<Reg> = f1_words
        .iter()
        .filter_map(|&w| {
            [Reg::X16, Reg::X19, Reg::X20, Reg::X21, Reg::X22, Reg::X23]
                .into_iter()
                .find(|&r| w == ldr_int_word_into(r))
        })
        .collect();
    assert_eq!(
        f1_int_loads.len(),
        1,
        "hoisted multi-loop function must load OFF_STORE_INTERRUPT_WORD once in prologue, got {f1_int_loads:?}"
    );
    let hoist_reg = f1_int_loads[0];
    assert!(
        (19..=23).contains(&hoist_reg.id()),
        "hoisted interrupt pointer must live in callee-saved X19..=X23, got {hoist_reg:?}"
    );
    let poll_ldr = encode_single_a64(|a| a.ldr_uimm(false, Reg::X16, hoist_reg, 0));
    assert_eq!(
        f1_words.iter().filter(|&&w| w == poll_ldr).count(),
        2,
        "expected 2 hoisted `ldr w16, [{hoist_reg:?}]` polls for 2 loop headers"
    );
    let cbnz_w16_targets = |words: &[u32]| -> Vec<usize> {
        words
            .iter()
            .enumerate()
            .filter_map(|(i, &w)| {
                if (w & 0xff00_001f) == 0x3500_0010 {
                    let delta = ((w << 8) as i32) >> 13;
                    Some(i.wrapping_add_signed(delta as isize))
                } else {
                    None
                }
            })
            .collect()
    };
    let f1_trap_targets = cbnz_w16_targets(&f1_words);
    assert_eq!(f1_trap_targets.len(), 2);
    assert_eq!(
        f1_trap_targets[0], f1_trap_targets[1],
        "both loop headers must share one cold interrupt trap stub"
    );

    // 2. Machine-code inspection on `multi_loop_high_pressure` (def 2):
    //    - All X19..=X23 are busy -> must cleanly fall back to loading into X16 at each loop header!
    let f2_words: Vec<u32> = img.text[ranges[2].clone()]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    for r in [Reg::X19, Reg::X20, Reg::X21, Reg::X22, Reg::X23] {
        assert!(
            !f2_words.contains(&ldr_int_word_into(r)),
            "high-pressure function must not hoist into busy callee-saved reg {r:?}"
        );
    }
    assert_eq!(
        f2_words
            .iter()
            .filter(|&&w| w == ldr_int_word_into(Reg::X16))
            .count(),
        2,
        "high-pressure function must fall back to loading OFF_STORE_INTERRUPT_WORD at both loop headers"
    );
    let f2_trap_targets = cbnz_w16_targets(&f2_words);
    // f2 has 2 loop-header `cbnz w16, trap_interrupt` plus 2 call-trap `cbnz w16, trap_prop` -> all share the trap epilogue!
    assert!(f2_trap_targets.len() >= 2);
    assert!(
        f2_trap_targets.windows(2).all(|p| p[0] == p[1]),
        "all interrupt/propagation cbnz branches in f2 must target the single shared cold trap epilogue"
    );

    // 3. Reference `wtime-runtime` oracle + A64Vm execution for flag=0, flag=1, flag=TRAP_STOP_ITER, and mid-loop flip!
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
    let int_word = vm.alloc_seg(16);
    vm.write_bytes(
        ctx + OFF_STORE_INTERRUPT_WORD as u64,
        &int_word.to_le_bytes(),
    )
    .unwrap();
    let sentinels = [
        0x1919_0000_0000_0019u64,
        0x2020_0000_0000_0020,
        0x2121_0000_0000_0021,
        0x2222_0000_0000_0022,
        0x2323_0000_0000_0023,
    ];

    let RunOutcome::Returned(ref_hoisted) = store
        .invoke(
            match inst.export(&store, "hoisted").unwrap() {
                External::Func(f) => f,
                _ => unreachable!(),
            },
            &[Value::I32(12)],
        )
        .unwrap()
    else {
        panic!("expected return");
    };
    let RunOutcome::Returned(ref_pressure) = store
        .invoke(
            match inst.export(&store, "high_pressure").unwrap() {
                External::Func(f) => f,
                _ => unreachable!(),
            },
            &[
                Value::I32(1),
                Value::I32(2),
                Value::I32(3),
                Value::I32(4),
                Value::I32(5),
                Value::I32(6),
                Value::I32(10),
            ],
        )
        .unwrap()
    else {
        panic!("expected return");
    };

    for flag in [0u32, 1, u32::from(TRAP_STOP_ITER)] {
        vm.write_bytes(int_word, &flag.to_le_bytes()).unwrap();
        // Run `multi_loop_hoisted(12)`
        vm.x[28] = ctx;
        vm.x[0] = 12;
        for (i, &s) in sentinels.iter().enumerate() {
            vm.x[19 + i] = s;
        }
        vm.run_until_ret(defs[1], 50_000).unwrap();
        assert_eq!(vm.x[16], u64::from(flag), "hoisted flag={flag}");
        if flag == 0 {
            assert_eq!(ref_hoisted, &[Value::I32(vm.x[0] as i32)]);
        }
        for (i, &s) in sentinels.iter().enumerate() {
            assert_eq!(vm.x[19 + i], s, "hoisted clobbered X{}", 19 + i);
        }

        // Run `multi_loop_high_pressure(1, 2, 3, 4, 5, 6, 10)`
        vm.x[28] = ctx;
        for i in 0..6u64 {
            vm.x[i as usize] = i + 1;
        }
        vm.x[6] = 10;
        for (i, &s) in sentinels.iter().enumerate() {
            vm.x[19 + i] = s;
        }
        vm.run_until_ret(defs[2], 50_000).unwrap();
        assert_eq!(vm.x[16], u64::from(flag), "high_pressure flag={flag}");
        if flag == 0 {
            assert_eq!(ref_pressure, &[Value::I32(vm.x[0] as i32)]);
        }
        for (i, &s) in sentinels.iter().enumerate() {
            assert_eq!(vm.x[19 + i], s, "high_pressure clobbered X{}", 19 + i);
        }
    }

    // Mid-loop interrupt flip: start with 0, flip to TRAP_STOP_ITER after 40 steps!
    vm.write_bytes(int_word, &0u32.to_le_bytes()).unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 1000;
    for (i, &s) in sentinels.iter().enumerate() {
        vm.x[19 + i] = s;
    }
    vm.x[30] = RET_SENTINEL;
    vm.pc = defs[1];
    for step in 0..5000 {
        if vm.pc == RET_SENTINEL {
            break;
        }
        if step == 40 {
            vm.write_bytes(int_word, &u32::from(TRAP_STOP_ITER).to_le_bytes())
                .unwrap();
        }
        vm.step().unwrap();
    }
    assert_eq!(vm.pc, RET_SENTINEL);
    assert_eq!(vm.x[16], u64::from(TRAP_STOP_ITER));
    for (i, &s) in sentinels.iter().enumerate() {
        assert_eq!(vm.x[19 + i], s, "mid-loop trap clobbered X{}", 19 + i);
    }

    // 4. Verify NativeStartupPlan splitting places the shared cold interrupt trap stub in Cold!
    let (_base_elf, base_map) =
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &[], None).unwrap();
    let f1_blocks = base_map.functions[1].blocks.len() as u32;
    let plan = NativeStartupPlan::new(
        crate::sha256::digest(&wasm),
        vec![NativeStartupFunction {
            defined_ordinal: 1,
            block_count: f1_blocks,
            hot_blocks: vec![0, 1],
        }],
        true,
    )
    .unwrap();
    let (split_elf, split_map) =
        super::compile_wasm_to_aarch64_so_with_startup_layout(&wasm, &opts, &[], Some(&plan))
            .unwrap();
    verify_disasm_aarch64("a64_loop_int_hoist_split", &split_elf);
    assert!(
        split_map.functions[1].cold.is_some(),
        "split function must emit a Cold fragment containing the shared interrupt trap stub"
    );
    let text = elf_section_range(&split_elf, b".text");
    let split_text_va = elf_section_vaddr(&split_elf, b".text");
    let split_text_bias = split_text_va as usize - text.start;
    let ro = elf_section_range(&split_elf, b".rodata");
    let split_ro_va = elf_section_vaddr(&split_elf, b".rodata");
    let dynsym = elf_section_range(&split_elf, b".dynsym");
    let descriptor = u64::from_le_bytes(
        split_elf[dynsym.start + 32..dynsym.start + 40]
            .try_into()
            .unwrap(),
    );
    let split_img = A64CompiledImage {
        text_vaddr: split_text_va,
        rodata_vaddr: split_ro_va,
        text: split_elf[text].to_vec(),
        rodata: split_elf[ro].to_vec(),
        elf: split_elf,
        export_vaddrs: vec![("wt_store_get_desc".into(), descriptor)],
        entry_vaddr: None,
        inc_reused_funcs: 0,
    };
    let mut split_vm = A64Vm::new(&split_img);
    let split_ctx = split_vm.alloc_seg(4096);
    let split_int = split_vm.alloc_seg(16);
    split_vm
        .write_bytes(
            split_ctx + OFF_STORE_INTERRUPT_WORD as u64,
            &split_int.to_le_bytes(),
        )
        .unwrap();
    let split_f1_entry = (split_map.functions[1].entry.start + split_text_bias) as u64;
    for flag in [0u32, u32::from(TRAP_STOP_ITER)] {
        split_vm
            .write_bytes(split_int, &flag.to_le_bytes())
            .unwrap();
        split_vm.x[28] = split_ctx;
        split_vm.x[0] = 12;
        for (i, &s) in sentinels.iter().enumerate() {
            split_vm.x[19 + i] = s;
        }
        split_vm.run_until_ret(split_f1_entry, 50_000).unwrap();
        assert_eq!(split_vm.x[16], u64::from(flag));
        if flag == 0 {
            assert_eq!(ref_hoisted, &[Value::I32(split_vm.x[0] as i32)]);
        }
        for (i, &s) in sentinels.iter().enumerate() {
            assert_eq!(split_vm.x[19 + i], s);
        }
    }
}

#[test]
fn aarch64_store_loop_interrupt_hoist_preserves_gc_safepoint_root_walking() {
    use super::asm::Reg;
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::tests_unit::{code_sec, export_sec, func_sec, leb_u32, section, wasm_module};
    use crate::x64::{
        OFF_STORE_CANON_MAP, OFF_STORE_INTERRUPT_WORD, OFF_STORE_PTR, STORE_OFF_GC_COLLECT_FN,
        TRAP_STOP_ITER,
    };
    use std::collections::BTreeMap;

    // Types:
    //   0: (struct (field (mut i32)))               -> 16 bytes
    //   1: (func (param i32) (result (ref 0)))      -> leaf_alloc
    //   2: (func (param i32) (result i32))          -> loop_gc_worker / outer_caller
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 3);
    ty_body.extend_from_slice(&[0x5f, 1, 0x7f, 1]); // type 0
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 0]); // type 1
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 2

    let encode_raw = |locals: &[u8], body: &[u8]| -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(locals);
        raw.extend_from_slice(body);
        raw.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, raw.len() as u32);
        out.extend_from_slice(&raw);
        out
    };

    // def 0: leaf_alloc(v: i32) -> (ref 0)
    let f_leaf = encode_raw(&[0], &[0x20, 0, 0xfb, 0x00, 0]);

    // def 1: loop_gc_worker(n: i32) -> i32
    //   Counts `n` down while executing a folded 2-struct batch AND calling `leaf_alloc` each
    //   iteration with `s_a` live across the call. Storing `tmp.0 + s_a.0` into `s_a.0` before the
    //   call keeps only `(n, acc, s_a)` = 3 values live across `call leaf_alloc`, leaving `X23`
    //   FREE to hoist `interrupt_ptr` across BOTH GC allocations AND calls!
    let mut b_worker = Vec::new();
    // acc (local 2) = 0
    b_worker.extend_from_slice(&[0x41, 0, 0x21, 2]);
    b_worker.extend_from_slice(&[
        0x03, 0x40, // loop
        0x20, 0, 0x41, 0, 0x4a, // n >s 0
        0x04, 0x40, // if
        // Folded 2-struct batch inside the loop:
        //   s_a (local 1) = struct.new 0 (n + 1)
        //   tmp           = struct.new 0 (n + 2)
        0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0, 0x22, 1, // push s_a (also local.tee 1)
        0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0, // push tmp
        0xfb, 0x02, 0, 0, // tmp.0
        0x20, 1, 0xfb, 0x02, 0, 0, 0x6a, // tmp.0 + s_a.0
        0xfb, 0x05, 0, 0, // struct.set 0 0 (s_a, tmp.0 + s_a.0)
        // Call leaf_alloc(n + 10) while only (n, acc, s_a) are live!
        0x20, 0, 0x41, 10, 0x6a, 0x10, 0, // returns (ref 0)
        0xfb, 0x02, 0, 0, // leaf.0
        0x20, 1, 0xfb, 0x02, 0, 0, 0x6a, // + s_a.0 (live across call!)
        0x20, 2, 0x6a, 0x21, 2, // acc += leaf.0 + s_a.0
        0x20, 0, 0x41, 1, 0x6b, 0x21, 0, // n -= 1
        0x0c, 1, // br loop
        0x0b, 0x0b, // end if, end loop
        0x20, 2, // return acc
    ]);
    let f_worker = encode_raw(&[2, 1, 0x63, 0, 1, 0x7f], &b_worker);

    // def 2: outer_caller(n: i32) -> i32
    //   Allocates 5 live GC structs occupying ALL FIVE X19..=X23 (including X23, which
    //   `loop_gc_worker` saves in its prologue and reuses for the hoisted interrupt pointer!),
    //   calls `loop_gc_worker(n)`, and reads all 5 structs after return!
    let mut b_outer = Vec::new();
    for i in 0..5u8 {
        b_outer.extend_from_slice(&[0x41, (i + 1) * 10, 0xfb, 0x00, 0, 0x21, 1 + i]);
    }
    b_outer.extend_from_slice(&[0x20, 0, 0x10, 1]); // call loop_gc_worker(n)
    for i in 0..5u8 {
        b_outer.extend_from_slice(&[0x20, 1 + i, 0xfb, 0x02, 0, 0, 0x6a]);
    }
    let f_outer = encode_raw(&[1, 5, 0x63, 0], &b_outer);

    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[1, 2, 2]),
        export_sec(&[("outer", 0, 2)]),
        code_sec(&[f_leaf, f_worker, f_outer]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    verify_store_elf_and_desc("a64_loop_int_gc_roots", &img);

    let mut vm = A64Vm::new(&img);
    let (code_start, _code_end, sp_hdr, defs, ranges) = a64_def_ranges(&mut vm, &img, 3);
    let (sp_maps, sp_slots) = decode_a64_safepoint_map(&vm, code_start, sp_hdr);

    // Confirm `loop_gc_worker` (def 1) hoisted `[x28, #OFF_STORE_INTERRUPT_WORD]` into a callee-saved reg,
    // AND every safepoint in `loop_gc_worker` has `pushed_callee_mask` bit set & `live_callee_mask` bit CLEAR!
    let ldr_int_word_into = |r: Reg| {
        encode_single_a64(|a| {
            a.ldr_uimm(true, r, Reg::X28, OFF_STORE_INTERRUPT_WORD as u32);
        })
    };
    let worker_words: Vec<u32> = img.text[ranges[1].clone()]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    let hoist_reg = [Reg::X19, Reg::X20, Reg::X21, Reg::X22, Reg::X23]
        .into_iter()
        .find(|&r| worker_words.contains(&ldr_int_word_into(r)))
        .expect("loop_gc_worker must hoist interrupt_ptr into a free X19..=X23 register");
    let hoist_bit = 1u32 << (hoist_reg.id() - 19);
    let worker_start = img.text_vaddr + ranges[1].start as u64;
    let worker_end = img.text_vaddr + ranges[1].end as u64;
    let mut worker_sps = 0usize;
    for (&pc, &(frame, _first, packed)) in &sp_maps {
        if (worker_start..worker_end).contains(&pc) {
            worker_sps += 1;
            let live = (packed >> 22) & 31;
            let pushed = (packed >> 27) & 31;
            assert_eq!(frame & 15, 8);
            assert_ne!(
                pushed & hoist_bit,
                0,
                "loop_gc_worker safepoint must record hoisted {hoist_reg:?} in pushed_callee_mask"
            );
            assert_eq!(
                live & hoist_bit,
                0,
                "loop_gc_worker safepoint MUST NOT mark hoisted {hoist_reg:?} as a live GC root"
            );
        }
    }
    assert!(
        worker_sps >= 2,
        "expected >= 2 safepoints in loop_gc_worker (loop batch + call), got {worker_sps}"
    );

    // Reference `wtime-runtime` oracle.
    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();
    let External::Func(outer_fn) = inst.export(&store, "outer").unwrap() else {
        panic!("expected func");
    };
    let RunOutcome::Returned(expected) = store.invoke(outer_fn, &[Value::I32(6)]).unwrap() else {
        panic!("expected return");
    };

    let ctx = vm.alloc_seg(4096);
    let state = vm.alloc_seg(4096);
    let canon = vm.alloc_seg(32);
    let heap = vm.alloc_seg(8192);
    let int_word = vm.alloc_seg(16);
    let gc_hook = vm.alloc_seg(8);
    vm.write_bytes(canon + 12, &2u32.to_le_bytes()).unwrap();
    for (addr, v) in [
        (ctx + OFF_STORE_PTR as u64, state),
        (ctx + OFF_STORE_CANON_MAP as u64, canon),
        (ctx + OFF_STORE_INTERRUPT_WORD as u64, int_word),
        (state + STORE_OFF_GC_COLLECT_FN as u64, gc_hook),
    ] {
        vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
    }

    let sentinels = [
        0xaa19_0000_0000_0001u64,
        0xaa20_0000_0000_0002,
        0xaa21_0000_0000_0003,
        0xaa22_0000_0000_0004,
        0xaa23_0000_0000_0005,
    ];

    // Run `outer(6)` forcing copying GC on EVERY allocation, walking full 3-deep stack!
    vm.write_bytes(int_word, &0u32.to_le_bytes()).unwrap();
    vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap.to_le_bytes())
        .unwrap();
    vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &heap.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 6;
    for (i, &s) in sentinels.iter().enumerate() {
        vm.x[19 + i] = s;
    }
    vm.x[30] = RET_SENTINEL;
    vm.pc = defs[2];
    let mut moved = Vec::new();
    let mut collects = 0usize;
    let mut max_depth = 0usize;
    let mut saw_outer_all5_live = false;
    for _ in 0..200_000 {
        if vm.pc == RET_SENTINEL {
            break;
        }
        if vm.pc == gc_hook {
            collects += 1;
            let mut ret = vm.x[2];
            let mut save: [u64; 5] = std::array::from_fn(|i| ret - 16 - 8 * i as u64);
            let mut roots = Vec::new();
            let mut depth = 0usize;
            while let Some(&(frame, first, packed)) = sp_maps.get(&vm.read_u64(ret).unwrap()) {
                let sp = ret + 8;
                let live = (packed >> 22) & 31;
                let pushed = (packed >> 27) & 31;
                if depth >= 1 && live == 0b11111 {
                    saw_outer_all5_live = true;
                }
                let count = packed & 0x3f_ffff;
                for i in 0..count {
                    roots.push(
                        sp + u64::from(vm.read_u32(sp_slots + 4 * u64::from(first + i)).unwrap()),
                    );
                }
                ret = sp + u64::from(frame);
                let mut pos = 0u64;
                for (i, addr) in save.iter_mut().enumerate() {
                    if (live & (1 << i)) != 0 {
                        roots.push(*addr);
                    }
                    if (pushed & (1 << i)) != 0 {
                        *addr = ret - 16 - 8 * pos;
                        pos += 1;
                    }
                }
                depth += 1;
            }
            max_depth = max_depth.max(depth);
            let mut fwd = BTreeMap::new();
            for addr in roots {
                let old = vm.read_u64(addr).unwrap();
                assert_ne!(
                    old, int_word,
                    "GC walker MUST NEVER treat hoisted interrupt_ptr as a GC root!"
                );
                if old == 0 {
                    continue;
                }
                let new = *fwd.entry(old).or_insert_with(|| {
                    assert!(!moved.contains(&old), "observed an unforwarded pointer");
                    let bytes = vm.read_bytes(old, 16).unwrap().to_vec();
                    let new = vm.alloc_seg(16);
                    vm.write_bytes(new, &bytes).unwrap();
                    vm.write_bytes(old, &[0; 16]).unwrap();
                    moved.push(old);
                    new
                });
                vm.write_bytes(addr, &new.to_le_bytes()).unwrap();
            }
            let limit = vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap() + vm.x[1];
            vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &limit.to_le_bytes())
                .unwrap();
            vm.x[0] = 0;
            vm.pc = vm.x[30];
        } else {
            vm.step().unwrap();
        }
    }
    assert_eq!(vm.pc, RET_SENTINEL);
    assert_eq!(vm.x[16], 0);
    assert_eq!(expected, &[Value::I32(vm.x[0] as i32)]);
    assert!(collects >= 13, "expected >= 13 forced GCs, got {collects}");
    assert_eq!(
        max_depth, 3,
        "expected 3-deep stack walk (leaf_alloc -> loop_gc_worker -> outer_caller)"
    );
    assert!(
        saw_outer_all5_live,
        "outer_caller's 5 X19..=X23 roots (including hoisted {hoist_reg:?}) must be walked and forwarded"
    );
    for (i, &s) in sentinels.iter().enumerate() {
        assert_eq!(vm.x[19 + i], s, "caller X{} not restored", 19 + i);
    }

    // Also verify flipping interrupt_word to TRAP_STOP_ITER mid-loop after 4 GCs unwinds cleanly!
    vm.write_bytes(int_word, &0u32.to_le_bytes()).unwrap();
    vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &heap.to_le_bytes())
        .unwrap();
    vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &heap.to_le_bytes())
        .unwrap();
    vm.x[28] = ctx;
    vm.x[0] = 100;
    for (i, &s) in sentinels.iter().enumerate() {
        vm.x[19 + i] = s;
    }
    vm.x[30] = RET_SENTINEL;
    vm.pc = defs[2];
    let mut trap_collects = 0usize;
    for _ in 0..200_000 {
        if vm.pc == RET_SENTINEL {
            break;
        }
        if vm.pc == gc_hook {
            trap_collects += 1;
            if trap_collects == 4 {
                vm.write_bytes(int_word, &u32::from(TRAP_STOP_ITER).to_le_bytes())
                    .unwrap();
            }
            let limit = vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap() + vm.x[1];
            vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &limit.to_le_bytes())
                .unwrap();
            vm.x[0] = 0;
            vm.pc = vm.x[30];
        } else {
            vm.step().unwrap();
        }
    }
    assert_eq!(vm.pc, RET_SENTINEL);
    assert_eq!(vm.x[16], u64::from(TRAP_STOP_ITER));
    for (i, &s) in sentinels.iter().enumerate() {
        assert_eq!(
            vm.x[19 + i],
            s,
            "mid-loop interrupt trap clobbered X{}",
            19 + i
        );
    }
}

#[test]
fn aarch64_regalloc_parity_caller_saved_gc_roots_known_young_and_x25_x27_reclaim() {
    use crate::aarch64::asm::Reg;
    use crate::x64::gc_rt::{
        GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR, GC_OFF_FROM_BASE, GC_OFF_TO_BASE, GC_OFF_TO_CAP,
    };
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{OFF_STORE_CANON_MAP, OFF_STORE_PTR, STORE_OFF_GC_COLLECT_FN};
    use std::collections::BTreeMap;

    let encode_raw = |locals: &[u8], body: &[u8]| -> Vec<u8> {
        let mut raw = Vec::with_capacity(locals.len() + body.len() + 1);
        raw.extend_from_slice(locals);
        raw.extend_from_slice(body);
        raw.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, raw.len() as u32);
        out.extend_from_slice(&raw);
        out
    };

    // Type 0: struct { (mut i32), (mut (ref null 0)) }  (24 bytes: hdr8 + i32/pad + ref8)
    // Type 1: func (i32) -> i32
    // Type 2: func ((ref null 0), i32) -> i32
    let ty_sec = section(
        1,
        &[
            3, 0x5f, 2, 0x7f, 1, 0x63, 0, 1, // struct 0
            0x60, 1, 0x7f, 1, 0x7f, // func 1: (i32) -> i32
            0x60, 2, 0x63, 0, 0x7f, 1, 0x7f, // func 2: ((ref null 0), i32) -> i32
        ],
    );
    // Global 0: (mut (ref null 0)) = null (prevents SRA and breaks batching between allocs).
    let glob_sec = section(6, &[1, 0x63, 0, 1, 0xd0, 0, 0x0b]);

    // f0 (`caller_saved_gc_reloc(x)`):
    // Allocates 9 structs sequentially, escaping each to global 0 so batching doesn't fold them,
    // keeping ALL 9 struct refs live across EVERY subsequent allocation (in a call-free function
    // so they live in caller-saved X0..X15 + X19..X23 + X25..X27, exercising BOTH cold GC stubs
    // in Speed mode AND per-function bump helpers in `--opt-size` mode!).
    let mut b0 = Vec::new();
    for k in 0..9u8 {
        b0.extend_from_slice(&[
            0x20,
            0,
            0x41,
            k + 1,
            0x6a, // x + (k + 1)
            0xd0,
            0, // ref.null 0
            0xfb,
            0x00,
            0, // struct.new 0
            0x22,
            1 + k, // local.tee (1+k)
            0x24,
            0, // global.set 0 (side effect -> separates allocations)
        ]);
    }
    // Sum field 0 across all 9 live structs!
    b0.extend_from_slice(&[0x41, 0]);
    for k in 0..9u8 {
        b0.extend_from_slice(&[0x20, 1 + k, 0xfb, 0x02, 0, 0, 0x6a]);
    }
    let f0 = encode_raw(&[1, 9, 0x63, 0], &b0);

    // f1 (`young_set(x)`):
    // Allocates `s0 = struct.new 0 (x, null)` and `s1 = struct.new 0 (x + 1, null)` back-to-back
    // (batched/PreReserved so `s0` stays `known_young`!), then `struct.set 0 1 s0 s1` and
    // `struct.set 0 1 s1 s0` -> BOTH write barriers MUST be statically elided!
    let b1 = vec![
        0x20, 0, 0xd0, 0, 0xfb, 0x00, 0, 0x21, 1, // s0
        0x20, 0, 0x41, 1, 0x6a, 0xd0, 0, 0xfb, 0x00, 0, 0x21, 2, // s1
        0x20, 1, 0x20, 2, 0xfb, 0x05, 0, 1, // s0.f1 = s1 (elided!)
        0x20, 2, 0x20, 1, 0xfb, 0x05, 0, 1, // s1.f1 = s0 (elided!)
        0x20, 1, 0x24, 0, // escape s0
        0x20, 1, 0xfb, 0x02, 0, 1, 0xfb, 0x02, 0, 0, // s0.f1.f0 == x + 1
    ];
    let f1 = encode_raw(&[1, 2, 0x63, 0], &b1);

    // f2 (`old_set(old_obj, x)`):
    // Allocates young `y = struct.new 0 (x, null)` and stores it into parameter `old_obj`
    // (NOT known_young -> MUST emit out-of-line card-mark slow path & dirty exact card byte!).
    let b2 = vec![
        0x20, 1, 0xd0, 0, 0xfb, 0x00, 0, 0x21, 2, // y = struct.new 0 (x, null)
        0x20, 0, 0x20, 2, 0xfb, 0x05, 0, 1, // old_obj.f1 = y
        0x20, 0, 0x20, 2, 0xfb, 0x05, 0, 1, // second site exercises shared card-mark helper
        0x20, 0, 0xfb, 0x02, 0, 1, 0xfb, 0x02, 0, 0, // return old_obj.f1.f0 == x
    ];
    let f2 = encode_raw(&[1, 1, 0x63, 0], &b2);

    let wasm = wasm_module(&[
        ty_sec,
        func_sec(&[1, 1, 2]),
        glob_sec,
        export_sec(&[("reloc", 0, 0), ("young", 0, 1), ("old_set", 0, 2)]),
        code_sec(&[f0, f1, f2]),
    ]);

    let ldr_to_cap_word = encode_single_a64(|a| {
        a.ldr_uimm(true, Reg::X24, Reg::X16, GC_OFF_TO_CAP as u32);
    });

    for opt_size in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: false,
                optimize_for_size: opt_size,
                ..Default::default()
            },
        )
        .unwrap();
        verify_disasm_aarch64(
            if opt_size {
                "a64_gc_parity_size"
            } else {
                "a64_gc_parity_speed"
            },
            &img.elf,
        );

        let mut vm = A64Vm::new(&img);
        let (code_start, _code_end, sp_hdr, defs, ranges) = a64_def_ranges(&mut vm, &img, 3);
        let (sp_maps, sp_slots) = decode_a64_safepoint_map(&vm, code_start, sp_hdr);

        // Verify `young_set` (def 1) elided ALL write barriers (zero `ldr x24, [x16, #GC_OFF_TO_CAP]`)!
        let f1_barriers = img.text[ranges[1].clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|&&w| u32::from_le_bytes(w) == ldr_to_cap_word)
            .count();
        assert_eq!(
            f1_barriers, 0,
            "opt_size={opt_size}: known_young must elide all write barriers in young_set"
        );
        // Verify `old_set` (def 2) emitted out-of-line write barriers.
        let f2_barriers = img.text[ranges[2].clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|&&w| u32::from_le_bytes(w) == ldr_to_cap_word)
            .count();
        assert!(
            f2_barriers >= 2,
            "opt_size={opt_size}: expected >= 2 write barrier checks in old_set"
        );

        let ctx = vm.alloc_seg(4096);
        let state = vm.alloc_seg(4096);
        let canon = vm.alloc_seg(64);
        let gc_hook = vm.alloc_seg(8);
        let card_table = vm.alloc_seg(4096);
        // Align the mock GC cage to 8 GiB so shift-by-1 compressed 32-bit heap refs decompress cleanly.
        vm.align_next_mmap(0x2_0000_0000);
        let old_heap = vm.alloc_seg(8192);
        let nursery = vm.alloc_seg(4096);
        let header_word = 2u32; // type_idx=0, GC_HDR_KIND_STRUCT=2
        vm.write_bytes(canon + 12, &header_word.to_le_bytes())
            .unwrap();
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (state + STORE_OFF_GC_COLLECT_FN as u64, gc_hook),
            (state + GC_OFF_FROM_BASE as u64, old_heap),
            (state + GC_OFF_TO_CAP as u64, nursery), // nursery_base > old_heap
            (state + GC_OFF_TO_BASE as u64, card_table),
            (state + GC_OFF_ALLOC_PTR as u64, nursery),
            (state + GC_OFF_ALLOC_LIMIT as u64, nursery), // force GC on EVERY alloc!
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }

        // 1. Run `reloc(10)` forcing a moving/copying GC on EVERY ONE of the 9 allocations!
        //    Any un-relocated caller-saved GC root would read zeroed dead memory and fail!
        let sentinels = [
            0x1919_1919u64,
            0x2020_2020,
            0x2121_2121,
            0x2222_2222,
            0x2323_2323,
            0x2525_2525,
            0x2626_2626,
            0x2727_2727,
        ];
        vm.x[28] = ctx;
        vm.x[0] = 10;
        for (idx, reg) in [19, 20, 21, 22, 23, 25, 26, 27].into_iter().enumerate() {
            vm.x[reg] = sentinels[idx];
        }
        vm.x[30] = RET_SENTINEL;
        vm.pc = defs[0];
        let mut gcs = 0usize;
        let mut relocated_roots = 0usize;
        for _ in 0..200_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc == gc_hook {
                gcs += 1;
                let mut ret = vm.x[2];
                let mut save: [u64; 5] = std::array::from_fn(|i| ret - 16 - 8 * i as u64);
                let mut root_addrs = Vec::new();
                while let Some(&(frame, first, packed)) = sp_maps.get(&vm.read_u64(ret).unwrap()) {
                    let sp = ret + 8;
                    let live = (packed >> 22) & 31;
                    let pushed = (packed >> 27) & 31;
                    let count = packed & 0x3f_ffff;
                    for i in 0..count {
                        let slot =
                            u64::from(vm.read_u32(sp_slots + 4 * u64::from(first + i)).unwrap());
                        root_addrs.push(sp + slot);
                    }
                    ret = sp + u64::from(frame);
                    let mut pos = 0u64;
                    for (i, addr) in save.iter_mut().enumerate() {
                        if (live & (1 << i)) != 0 {
                            root_addrs.push(*addr);
                        }
                        if (pushed & (1 << i)) != 0 {
                            *addr = ret - 16 - 8 * pos;
                            pos += 1;
                        }
                    }
                }
                // Verify adjusted `frame_caller_ret_off + pad` unwound straight to `RET_SENTINEL`!
                assert_eq!(vm.read_u64(ret).unwrap(), RET_SENTINEL);
                let mut fwd = BTreeMap::new();
                for addr in root_addrs {
                    let old = vm.read_u64(addr).unwrap();
                    if old == 0 {
                        continue;
                    }
                    let new_ptr = *fwd.entry(old).or_insert_with(|| {
                        let bytes = vm.read_bytes(old, 24).unwrap().to_vec();
                        let dst = vm.alloc_seg(24);
                        vm.write_bytes(dst, &bytes).unwrap();
                        vm.write_bytes(old, &[0u8; 24]).unwrap(); // poison old memory!
                        dst
                    });
                    vm.write_bytes(addr, &new_ptr.to_le_bytes()).unwrap();
                    relocated_roots += 1;
                }
                let next_lim = vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap() + vm.x[1];
                vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &next_lim.to_le_bytes())
                    .unwrap();
                vm.x[0] = 0;
                vm.pc = vm.x[30];
            } else {
                vm.step().unwrap();
            }
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], 0);
        // sum_{k=1..=9} (10 + k) = 90 + 45 = 135
        assert_eq!(
            vm.x[0] as i32, 135,
            "opt_size={opt_size}: caller-saved GC root relocation mismatch"
        );
        assert_eq!(gcs, 9, "opt_size={opt_size}: expected 9 forced GCs");
        assert!(
            relocated_roots >= 36,
            "opt_size={opt_size}: expected >= 36 relocated root slots across 9 GCs (got {relocated_roots})"
        );
        for (idx, reg) in [19, 20, 21, 22, 23, 25, 26, 27].into_iter().enumerate() {
            assert_eq!(
                vm.x[reg], sentinels[idx],
                "opt_size={opt_size}: callee-saved X{reg} clobbered"
            );
        }

        // 2. Run `old_set(old_obj, 77)` and verify out-of-line card-mark dirties exact card byte!
        let old_obj = old_heap + 1024; // card index = 1024 >> 9 = 2
        vm.write_bytes(old_obj, &header_word.to_le_bytes()).unwrap();
        vm.write_bytes(state + GC_OFF_ALLOC_PTR as u64, &nursery.to_le_bytes())
            .unwrap();
        vm.write_bytes(
            state + GC_OFF_ALLOC_LIMIT as u64,
            &(nursery + 4096).to_le_bytes(),
        )
        .unwrap();
        vm.write_bytes(card_table, &[0u8; 64]).unwrap();
        vm.x[28] = ctx;
        vm.x[0] = old_obj;
        vm.x[1] = 77;
        vm.run_until_ret(defs[2], 10_000).unwrap();
        assert_eq!(vm.x[16], 0);
        assert_eq!(vm.x[0] as i32, 77);
        assert_eq!(
            vm.read_bytes(card_table + 2, 1).unwrap()[0],
            1,
            "opt_size={opt_size}: out-of-line card-mark stub must dirty card index 2"
        );
        assert_eq!(
            vm.read_bytes(card_table + 1, 1).unwrap()[0],
            0,
            "adjacent card must remain clean"
        );
    }

    // 3. Verify `X25`/`X26`/`X27` reclamation on a memory-free leaf function with high GP pressure.
    let mut b_hi = Vec::new();
    // 23 live i64 locals + param 0 = 24 simultaneously live values (uses X0..X15, X19..X23, X25..X27!).
    for i in 0..23u8 {
        b_hi.extend_from_slice(&[0x20, 0, 0x42, i + 1, 0x7c, 0x21, 1 + i]); // local[1+i] = p0 + (i+1)
    }
    b_hi.extend_from_slice(&[0x20, 0]);
    for i in 0..23u8 {
        b_hi.extend_from_slice(&[0x20, 1 + i, 0x7c]);
    }
    let hi_wasm = wasm_module(&[
        section(1, &[1, 0x60, 1, 0x7e, 1, 0x7e]), // (i64) -> i64
        func_sec(&[0]),
        export_sec(&[("hi", 0, 0)]),
        code_sec(&[enc_body(&[(23, 0x7e)], &b_hi)]),
    ]);
    let val = wtime_validate::validate(&hi_wasm, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let module = crate::x64::module::admit_x64_module_for_target(
        val.decoded(),
        X64Target::StoreCdylib,
        None,
    )
    .unwrap();
    let ir = crate::x64::ir::lower_wasm_to_ir_unopt(val.decoded(), &module, 0).unwrap();
    let alloc = super::regalloc::allocate_with_config(
        &ir,
        super::regalloc::A64AllocConfig {
            is_store: true,
            allow_x25: true,
            allow_x26: true,
            allow_x27: true,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    assert!(
        alloc.used_callee_gp.contains(&Reg::X25)
            && alloc.used_callee_gp.contains(&Reg::X26)
            && alloc.used_callee_gp.contains(&Reg::X27),
        "expected leaf memory-free fn to reclaim X25, X26, X27 (got {:?})",
        alloc.used_callee_gp
    );
    let hi_img = compile_wasm_to_aarch64_for_test(
        &hi_wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: false,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("a64_reclaim_x25_x27", &hi_img.elf);
    let mut hi_vm = A64Vm::new(&hi_img);
    let (_, _, _, hi_defs, _) = a64_def_ranges(&mut hi_vm, &hi_img, 1);
    let ctx = hi_vm.alloc_seg(4096);
    hi_vm.x[28] = ctx;
    hi_vm.x[0] = 10;
    hi_vm.x[25] = 0xaaaa_2525;
    hi_vm.x[26] = 0xbbbb_2626;
    hi_vm.x[27] = 0xcccc_2727;
    hi_vm.run_until_ret(hi_defs[0], 10_000).unwrap();
    assert_eq!(hi_vm.x[16], 0);
    // 10 + sum_{i=1..=23} (10 + i) = 240 + 276 = 516
    assert_eq!(hi_vm.x[0], 516);
    assert_eq!(hi_vm.x[25], 0xaaaa_2525);
    assert_eq!(hi_vm.x[26], 0xbbbb_2626);
    assert_eq!(hi_vm.x[27], 0xcccc_2727);
}

#[test]
fn aarch64_store_cdylib_custom_descriptors_a64vm_oracle_and_inc_parity() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::module::admit_x64_module_for_target;
    use crate::x64::{
        OFF_MEM_RESERVE_BYTES, OFF_STORE_CANON_MAP, OFF_STORE_INTERRUPT_WORD, OFF_STORE_PTR,
        STORE_OFF_TYPE_DESCS_PTR,
    };
    use wtime_types::CompositeType;

    let wasm = crate::x64::tests_oracle::build_custom_descriptors_test_wasm();
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module_for_target(val.decoded(), X64Target::StoreCdylib, None).unwrap();

    // Compile cold + warm through `a64-inc` to verify byte-for-byte cold-vs-warm ELF parity!
    let root = crate::build::create_fresh_test_root("wtime-aot-a64-custom-desc-inc");
    let cache_dir = root.0.join("a64-inc");
    let opts = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        verify: true,
        inc_cache_dir: Some(cache_dir),
        gen_fingerprint: [0x6du8; 32],
        ..Default::default()
    };
    let cold_img = compile_wasm_to_aarch64_for_test(&wasm, &opts)
        .expect("cold AArch64 StoreCdylib custom_descriptors");
    let warm_img = compile_wasm_to_aarch64_for_test(&wasm, &opts)
        .expect("warm AArch64 StoreCdylib custom_descriptors");
    assert_eq!(
        cold_img.elf, warm_img.elf,
        "a64-inc cold vs warm StoreCdylib custom_descriptors ELF must be byte-identical"
    );

    // Verify StoreCdylib descriptor, disassembly, and host-transparent WTST0001 descriptor slot!
    let (meta, flags, _, _, sp_hdr, _) =
        verify_store_elf_and_desc("a64_store_custom_descriptors", &cold_img);
    assert_ne!(flags & 1, 0, "uses_gc flag must be set");
    assert_ne!(sp_hdr, 0, "GC safepoint header must be emitted");
    // First-class WTST0001 custom-descriptor metadata: `descriptor` / `describes` clauses are
    // preserved intact alongside the true user fields so `wtime-aot-host` canonicalization never
    // aliases described structs with plain structs and traces the implicit +8 descriptor slot.
    let rec0 = &meta.raw_type_groups[0].types;
    assert_eq!(rec0.len(), 4);
    for (ti, expected_user_fields, expected_desc_ty) in [(0usize, 1usize, 1u32), (2, 2, 3)] {
        assert_eq!(
            rec0[ti].descriptor,
            Some(wtime_types::TypeIdx(expected_desc_ty))
        );
        assert!(rec0[ti].describes.is_none());
        assert_eq!(
            rec0[expected_desc_ty as usize].describes,
            Some(wtime_types::TypeIdx(ti as u32))
        );
        let CompositeType::Struct(st) = &rec0[ti].composite else {
            panic!("expected struct for type {ti}");
        };
        assert_eq!(st.fields.len(), expected_user_fields);
    }

    // Build reference `wtime-runtime` oracle instance.
    let engine = Engine::new(Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    })
    .unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &engine.compile(&wasm).unwrap())
        .unwrap();

    // Execute every single export and trap case in `A64Vm` (for BOTH opt & unopt images)!
    for optimize in [false, true] {
        let img = if optimize {
            &cold_img
        } else {
            &compile_wasm_to_aarch64_for_test(
                &wasm,
                &A64CompileOptions {
                    target: X64Target::StoreCdylib,
                    optimize: false,
                    verify: true,
                    ..Default::default()
                },
            )
            .expect("unopt AArch64 StoreCdylib custom_descriptors")
        };
        if !optimize {
            verify_disasm_aarch64("a64_store_custom_desc_unopt", &img.elf);
        }

        let mut vm = A64Vm::new(img);
        let desc = vm.alloc_seg(128);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 100).unwrap();
        let ctx_size = vm.read_u64(desc + 8).unwrap() as usize;
        let init_fn = vm.read_u64(desc + 64).unwrap();
        let def_table = vm.read_u64(desc + 72).unwrap();
        let defs: Vec<u64> = (0..7)
            .map(|i| {
                let rel = vm.read_u32(def_table + (i as u64) * 4).unwrap() as i32;
                def_table.wrapping_add_signed(i64::from(rel))
            })
            .collect();

        // Wire minimal StoreState + canon_map + StoreTypeDesc[n_types] + 64 KiB nursery.
        let n_types = module.gc_canon_types.len();
        let ctx = vm.alloc_seg(ctx_size.max(4096));
        let state = vm.alloc_seg(4096);
        let canon = vm.alloc_seg((n_types * 8).max(64));
        let type_descs = vm.alloc_seg((n_types * 64).max(64));
        let heap = vm.alloc_seg(65536);
        let int_word = vm.alloc_seg(16);
        let mem0_desc = vm.alloc_seg(32);
        for (ci, gt) in module.gc_canon_types.iter().enumerate() {
            vm.write_bytes(canon + (ci as u64) * 4, &(ci as u32).to_le_bytes())
                .unwrap();
            vm.write_bytes(
                canon + ((n_types + ci) as u64) * 4,
                &gt.header_word().to_le_bytes(),
            )
            .unwrap();
            let td_base = type_descs + (ci as u64) * 64;
            vm.write_bytes(td_base + 8, &gt.depth.to_le_bytes())
                .unwrap();
            for d in 0..gt.display.len() {
                vm.write_bytes(td_base + 16 + (d as u64) * 4, &gt.display[d].to_le_bytes())
                    .unwrap();
            }
        }
        for (addr, v) in [
            (ctx + OFF_MEM_RESERVE_BYTES as u64, mem0_desc),
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (ctx + OFF_STORE_INTERRUPT_WORD as u64, int_word),
            (state + GC_OFF_ALLOC_PTR as u64, heap),
            (state + GC_OFF_ALLOC_LIMIT as u64, heap + 65536),
            (state + STORE_OFF_TYPE_DESCS_PTR as u64, type_descs),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }

        // Run `wt_store_init_instance(ctx)` to materialize global `struct.new_desc` & `struct.new_default_desc`!
        vm.x[0] = ctx;
        vm.run_until_ret(init_fn, 50_000).unwrap();
        assert_eq!(vm.x[0] as u32, 0, "init_instance failed (opt={optimize})");

        let cases: Vec<(&str, usize, Option<i32>)> = vec![
            ("const_desc_check", 0, None),
            ("new_and_get", 1, Some(12)),
            ("new_and_get", 1, Some(13)),
            ("default_desc_and_traps", 2, Some(0)),
            ("default_desc_and_traps", 2, Some(1)),
            ("default_desc_and_traps", 2, Some(2)),
            ("default_desc_and_traps", 2, Some(3)),
            ("default_desc_and_traps", 2, Some(4)),
            ("cast_desc_eq_matrix", 3, Some(0)),
            ("cast_desc_eq_matrix", 3, Some(1)),
            ("cast_desc_eq_matrix", 3, Some(2)),
            ("cast_desc_eq_matrix", 3, Some(3)),
            ("cast_desc_eq_matrix", 3, Some(4)),
            ("cast_desc_eq_matrix", 3, Some(5)),
            ("cast_desc_eq_matrix", 3, Some(6)),
            ("cast_desc_eq_matrix", 3, Some(7)),
            ("cast_desc_eq_matrix", 3, Some(8)),
            ("br_on_cast_desc_eq_matrix", 4, Some(0)),
            ("br_on_cast_desc_eq_matrix", 4, Some(1)),
            ("br_on_cast_desc_eq_matrix", 4, Some(2)),
            ("br_on_cast_desc_eq_matrix", 4, Some(3)),
            ("br_on_cast_desc_eq_matrix", 4, Some(4)),
            ("br_on_cast_desc_eq_matrix", 4, Some(5)),
            ("br_on_cast_desc_eq_matrix", 4, Some(6)),
            ("br_on_cast_desc_eq_matrix", 4, Some(7)),
            ("br_on_cast_desc_eq_matrix", 4, Some(8)),
            ("exact_heap_cast_matrix", 5, Some(0)),
            ("exact_heap_cast_matrix", 5, Some(1)),
            ("exact_heap_cast_matrix", 5, Some(2)),
            ("exact_heap_cast_matrix", 5, Some(3)),
            ("exact_heap_cast_matrix", 5, Some(4)),
            ("exact_heap_cast_matrix", 5, Some(5)),
            ("gc_relocate_desc_stress", 6, Some(40)),
        ];

        for (name, def_idx, arg) in cases {
            let External::Func(func) = inst.export(&store, name).unwrap() else {
                panic!("missing export {name}");
            };
            let ref_args: Vec<Value> = arg.map(Value::I32).into_iter().collect();
            let oracle = store.invoke(func, &ref_args);

            vm.x[28] = ctx;
            vm.x[16] = 0;
            if let Some(a) = arg {
                vm.x[0] = (a as u32) as u64;
            }
            vm.run_until_ret(defs[def_idx], 200_000).unwrap();
            let trap = vm.x[16] as u32;
            match oracle {
                Ok(RunOutcome::Returned(vals)) => {
                    assert_eq!(
                        trap, 0,
                        "AArch64 unexpected trap {trap} for {name}({arg:?}) (opt={optimize})"
                    );
                    assert_eq!(
                        vals,
                        vec![Value::I32(vm.x[0] as i32)],
                        "AArch64 result mismatch for {name}({arg:?}) (opt={optimize})"
                    );
                }
                Err(_) => {
                    assert_ne!(
                        trap, 0,
                        "AArch64 expected trap for {name}({arg:?}) (opt={optimize}), got {}",
                        vm.x[0] as i32
                    );
                }
                Ok(other) => panic!("unexpected oracle outcome {other:?}"),
            }
        }
    }
}

#[test]
fn aarch64_compact_imports_and_stack_switching_store_emulated_and_inc_parity() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR};
    use crate::x64::store_rt::{STORE_CONT_SUPPORT_BIT, STORE_FLAG_USES_CONTINUATIONS};
    use crate::x64::{
        INTERNAL_EXN_SIGNAL, OFF_STORE_CANON_MAP, OFF_STORE_FUNC_REFS, OFF_STORE_PTR,
        OFF_STORE_TAG_IDS, STORE_CONT_OP_BIND, STORE_CONT_OP_NEW, STORE_CONT_OP_RESUME,
        STORE_CONT_OP_RESUME_THROW, STORE_CONT_OP_RESUME_THROW_REF, STORE_CONT_OP_SUSPEND,
        STORE_CONT_OP_SWITCH, STORE_OFF_CONT_OP_FN, STORE_OFF_EXN_ACTIVE, STORE_STATE_BYTES,
        TRAP_UNREACHABLE,
    };

    assert_eq!(STORE_OFF_CONT_OP_FN, 240);
    assert_eq!(STORE_STATE_BYTES, 248);

    // 1. Compact import section (`0x7e` + `0x7f`) on AArch64 StoreCdylib.
    let compact_wasm = crate::x64::tests_unit::gc_store::build_compact_import_store_fixture();
    let compact_img = compile_wasm_to_aarch64_for_test(
        &compact_wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("AArch64 compact-import StoreCdylib compile");
    let (cmeta, cflags, _, _, _, _) =
        verify_store_elf_and_desc("a64_compact_imports", &compact_img);
    assert_eq!(cflags & STORE_FLAG_USES_CONTINUATIONS, 0);
    assert!(!cmeta.uses_continuations);
    assert_eq!(cmeta.n_imports, 3);
    assert_eq!(
        cmeta.import_order,
        vec![(0, 0), (0, 1), (0, 2), (3, 0), (2, 0)]
    );

    // 2. Stack-switching fixture on AArch64: reject Cdylib/StandaloneExec, admit StoreCdylib.
    let wasm_v1 = crate::x64::tests_unit::gc_store::build_stack_switching_fixture(7);
    let wasm_v2 = crate::x64::tests_unit::gc_store::build_stack_switching_fixture(19);
    for bad_target in [X64Target::Cdylib, X64Target::StandaloneExec] {
        let err = compile_wasm_to_aarch64_for_test(
            &wasm_v1,
            &A64CompileOptions {
                target: bad_target,
                optimize: true,
                verify: true,
                ..Default::default()
            },
        )
        .err()
        .expect("AArch64 non-Store target must reject stack-switching");
        assert!(
            err.to_string()
                .contains("stack-switching requires StoreCdylib host runtime"),
            "unexpected AArch64 error for {bad_target:?}: {err}"
        );
    }

    for optimize in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm_v1,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize,
                verify: true,
                ..Default::default()
            },
        )
        .unwrap_or_else(|e| panic!("AArch64 stack-switching compile (opt={optimize}) failed: {e}"));
        let (meta, flags, code_start, code_end, sp_hdr, _) =
            verify_store_elf_and_desc("a64_stack_switching", &img);
        assert_ne!(flags & STORE_FLAG_USES_CONTINUATIONS, 0);
        assert!(meta.uses_continuations);
        assert!(meta.uses_gc);
        assert!(meta.uses_exceptions);
        assert!(meta.raw_type_groups.iter().any(|tg| {
            tg.types
                .iter()
                .any(|st| matches!(st.composite, wtime_types::CompositeType::Cont(_)))
        }));

        // 3. Execute compiled AArch64 continuation instructions LIVE inside A64Vm with a mock
        //    `StoreContOpFn` at `[store + STORE_OFF_CONT_OP_FN]`!
        let mut vm = A64Vm::new(&img);
        let (_, _, _, defs, _) = a64_def_ranges(&mut vm, &img, meta.n_defs as usize);
        let (sp_maps, sp_slots) = decode_a64_safepoint_map(&vm, code_start, sp_hdr);
        assert!(
            !sp_maps.is_empty(),
            "GC safepoints must be emitted for cont ops"
        );

        let ctx = vm.alloc_seg(meta.ctx_total_bytes.max(512) as usize);
        // Allocate StoreState + 8 bytes for `cont_op_fn` at `STORE_OFF_CONT_OP_FN` (240..248)!
        let state = vm.alloc_seg(STORE_STATE_BYTES + 16);
        let canon = vm.alloc_seg((meta.n_local_canon as usize * 2 + 8) * 4);
        let func_refs = vm.alloc_seg(64);
        let tag_ids = vm.alloc_seg(32);
        let nursery = vm.alloc_seg(4096);
        let relocated_heap = vm.alloc_seg(4096);
        let cont_hook = vm.alloc_seg(8);

        // Populate global tag IDs: local 0 -> 100 ($yield), local 1 -> 200 ($boom), local 2 -> 300 ($sw).
        vm.write_bytes(tag_ids, &100u32.to_le_bytes()).unwrap();
        vm.write_bytes(tag_ids + 4, &200u32.to_le_bytes()).unwrap();
        vm.write_bytes(tag_ids + 8, &300u32.to_le_bytes()).unwrap();
        // Populate StoreFuncRef pointers for funcs 0..3.
        for f in 0u64..3 {
            vm.write_bytes(func_refs + f * 8, &(0x7000 + f).to_le_bytes())
                .unwrap();
        }
        // Populate canonical header word table for struct type 9.
        let c9 = meta.type_canon[9] as u64;
        let hdr9 = ((c9 as u32) << 3) | 2;
        vm.write_bytes(
            canon + (meta.n_local_canon as u64 + c9) * 4,
            &hdr9.to_le_bytes(),
        )
        .unwrap();
        // Bind Ctx & StoreState fields (with `cont_op_fn` initially NULL to test null trap!).
        for (addr, val) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (ctx + OFF_STORE_FUNC_REFS as u64, func_refs),
            (ctx + OFF_STORE_TAG_IDS as u64, tag_ids),
            (state + GC_OFF_ALLOC_PTR as u64, nursery),
            (state + GC_OFF_ALLOC_LIMIT as u64, nursery + 4096),
            (state + STORE_OFF_CONT_OP_FN as u64, 0u64),
        ] {
            vm.write_bytes(addr, &val.to_le_bytes()).unwrap();
        }

        // 3a. With `cont_op_fn == NULL`, `drive_all(5)` MUST trap `TRAP_UNREACHABLE`!
        vm.x[28] = ctx;
        vm.x[16] = 0;
        vm.x[0] = 5;
        vm.run_until_ret(defs[3], 50_000).unwrap();
        assert_eq!(vm.x[16] as u32, u32::from(TRAP_UNREACHABLE));

        // 3b. Install mock `cont_op_fn` at `STORE_OFF_CONT_OP_FN` and run `drive_all(5)`,
        //     `worker_suspend(42)` (both normal resume AND caught `$boom` exception!), and
        //     `worker_switch(9, 0)`!
        vm.write_bytes(
            state + STORE_OFF_CONT_OP_FN as u64,
            &cont_hook.to_le_bytes(),
        )
        .unwrap();

        let mut observed_ops: Vec<u32> = Vec::new();
        let mut relocated_once = false;
        let run_with_hook = |vm: &mut A64Vm,
                             entry: u64,
                             a0: u64,
                             a1: u64,
                             suspend_throws_boom: bool,
                             observed_ops: &mut Vec<u32>,
                             relocated_once: &mut bool|
         -> (u32, i32) {
            vm.x[28] = ctx;
            vm.x[16] = 0;
            vm.x[0] = a0;
            vm.x[1] = a1;
            vm.x[30] = RET_SENTINEL;
            vm.pc = entry;
            for _ in 0..200_000 {
                if vm.pc == RET_SENTINEL {
                    return (vm.x[16] as u32, vm.x[0] as i32);
                }
                if vm.pc == cont_hook {
                    let s_ptr = vm.x[0];
                    let c_ptr = vm.x[1];
                    let op_kind = vm.x[2] as u32;
                    let type_or_tag = vm.x[3];
                    let buf = vm.x[4];
                    let len = vm.x[5];
                    assert_eq!(s_ptr, state);
                    assert_eq!(c_ptr, ctx);
                    let caller_ret_rsp = vm.read_u64(buf).unwrap();
                    let ret_pc = vm.read_u64(caller_ret_rsp).unwrap();
                    assert!(
                        ret_pc >= code_start && ret_pc < code_end,
                        "caller_ret_rsp must point at guest return PC"
                    );
                    // Verify EVERY continuation call has an exact GC safepoint entry!
                    let &(frame_off, first, packed) = sp_maps.get(&ret_pc).unwrap_or_else(|| {
                        panic!("missing GC safepoint at cont_op_fn return PC {ret_pc:#x}")
                    });
                    // On the first `cont.bind` in `drive_all`, simulate a Cheney GC copy moving
                    // the live GC struct (type 9) from `nursery` to `relocated_heap` and rewriting
                    // its safepoint root slot/reg to prove GC-across-continuation relocation works!
                    if op_kind == STORE_CONT_OP_BIND && !*relocated_once {
                        let sp = caller_ret_rsp + 8;
                        let count = packed & 0x3f_ffff;
                        let live_callee = (packed >> 22) & 31;
                        let mut root_addrs = Vec::new();
                        for i in 0..count {
                            root_addrs.push(
                                sp + u64::from(
                                    vm.read_u32(sp_slots + 4 * u64::from(first + i)).unwrap(),
                                ),
                            );
                        }
                        for reg_i in 0..5u64 {
                            if (live_callee & (1 << reg_i)) != 0 {
                                root_addrs.push(caller_ret_rsp - 16 - 8 * reg_i);
                            }
                        }
                        assert!(
                            !root_addrs.is_empty(),
                            "live GC struct must appear in cont.bind safepoint root map"
                        );
                        let _ = frame_off;
                        for ra in root_addrs {
                            let old_ptr = vm.read_u64(ra).unwrap();
                            if old_ptr >= nursery && old_ptr < nursery + 4096 {
                                let bytes = vm.read_bytes(old_ptr, 16).unwrap().to_vec();
                                vm.write_bytes(relocated_heap, &bytes).unwrap();
                                // Poison old copy to ensure guest reads relocated copy!
                                vm.write_bytes(old_ptr + 8, &(-999i32).to_le_bytes())
                                    .unwrap();
                                vm.write_bytes(ra, &relocated_heap.to_le_bytes()).unwrap();
                                *relocated_once = true;
                            }
                        }
                    }

                    observed_ops.push(op_kind);
                    let ret_u64: u64 = match op_kind {
                        STORE_CONT_OP_NEW => {
                            assert_eq!(len, 2);
                            let fref = vm.read_u64(buf + 8).unwrap();
                            let handle = 0xc000_0000 | (type_or_tag << 16) | (fref & 0xff);
                            vm.write_bytes(buf + 8, &handle.to_le_bytes()).unwrap();
                            0 // trap=0, status=0
                        }
                        STORE_CONT_OP_BIND => {
                            assert_eq!(len, 3);
                            let bound = 0xb000_0000 | (vm.read_u64(buf + 16).unwrap() & 0xffff);
                            vm.write_bytes(buf + 8, &bound.to_le_bytes()).unwrap();
                            0
                        }
                        STORE_CONT_OP_RESUME => {
                            let n_handlers = vm.read_u64(buf + 16).unwrap();
                            if n_handlers == 2 {
                                // `resume 1 (on 0 label=0) (on 2 switch)`
                                assert_eq!(vm.read_u64(buf + 24).unwrap(), 100); // global tag 0
                                assert_eq!(vm.read_u64(buf + 32).unwrap(), 0); // is_switch = false
                                assert_eq!(vm.read_u64(buf + 40).unwrap(), 300); // global tag 2
                                assert_eq!(vm.read_u64(buf + 48).unwrap(), 1); // is_switch = true
                                let arg_x = vm.read_u64(buf + 56).unwrap() as i32;
                                // Trigger handler 0 (status = 1): output [1]=yielded_i32=arg_x*2, [2]=rem_cont
                                vm.write_bytes(
                                    buf + 8,
                                    &(u64::from((arg_x * 2) as u32)).to_le_bytes(),
                                )
                                .unwrap();
                                vm.write_bytes(buf + 16, &0xd000_0001u64.to_le_bytes())
                                    .unwrap();
                                1u64 << 32 // status=1, trap=0
                            } else {
                                // `resume 13` (0 handlers): receives i64 = yielded + 1, returns i32 = arg + 100
                                assert_eq!(n_handlers, 0);
                                let v = vm.read_u64(buf + 24).unwrap() as i64;
                                let out = (v as i32) + 100;
                                vm.write_bytes(buf + 8, &(u64::from(out as u32)).to_le_bytes())
                                    .unwrap();
                                0 // status=0, trap=0
                            }
                        }
                        STORE_CONT_OP_RESUME_THROW => {
                            // type_or_tag = cont_ty(1) | (global_exn_tag(200) << 32)
                            assert_eq!(type_or_tag & 0xffff_ffff, 1);
                            assert_eq!(type_or_tag >> 32, 200);
                            let payload = vm.read_u64(buf + 24).unwrap() as i32;
                            vm.write_bytes(
                                buf + 8,
                                &(u64::from((payload + 50) as u32)).to_le_bytes(),
                            )
                            .unwrap();
                            0
                        }
                        STORE_CONT_OP_RESUME_THROW_REF => {
                            assert_eq!(type_or_tag, 1);
                            vm.write_bytes(buf + 8, &7u64.to_le_bytes()).unwrap();
                            0
                        }
                        STORE_CONT_OP_SUSPEND => {
                            assert_eq!(type_or_tag, 100); // global tag 0 ($yield)
                            let arg = vm.read_u64(buf + 8).unwrap() as i32;
                            if suspend_throws_boom {
                                // Allocate mock exception object with global tag 200 ($boom) and payload 777!
                                let exn = vm.alloc_seg(16);
                                vm.write_bytes(exn, &200u32.to_le_bytes()).unwrap();
                                vm.write_bytes(exn + 8, &777u64.to_le_bytes()).unwrap();
                                vm.write_bytes(
                                    state + STORE_OFF_EXN_ACTIVE as u64,
                                    &exn.to_le_bytes(),
                                )
                                .unwrap();
                                u64::from(INTERNAL_EXN_SIGNAL)
                            } else {
                                vm.write_bytes(buf + 8, &((arg as i64) * 3).to_le_bytes())
                                    .unwrap();
                                0
                            }
                        }
                        STORE_CONT_OP_SWITCH => {
                            assert_eq!(type_or_tag & 0xffff_ffff, 8);
                            assert_eq!(type_or_tag >> 32, 300); // global tag 2 ($sw)
                            let arg = vm.read_u64(buf + 16).unwrap() as i32;
                            vm.write_bytes(
                                buf + 8,
                                &(u64::from((arg + 1000) as u32)).to_le_bytes(),
                            )
                            .unwrap();
                            0
                        }
                        other => panic!("unexpected cont op_kind {other}"),
                    };
                    vm.x[0] = ret_u64;
                    vm.pc = vm.x[30];
                    continue;
                }
                vm.step().unwrap();
            }
            panic!("A64Vm timed out");
        };

        // drive_all(5):
        //   struct field = 5 + 10 = 15 (relocated by Cheney GC during cont.bind!)
        //   resume 1 triggers handler 0 -> yielded = 10, resume 13(11) -> 111, acc = 111 + 10 = 121
        //   resume_throw -> 5 + 50 = 55 -> acc = 176
        //   resume_throw_ref -> 7 -> acc = 183
        //   + struct.get(15) = 198!
        let (trap, res) = run_with_hook(
            &mut vm,
            defs[3],
            5,
            0,
            false,
            &mut observed_ops,
            &mut relocated_once,
        );
        assert_eq!(trap, 0, "drive_all must not trap (opt={optimize})");
        assert_eq!(res, 198, "drive_all exact result mismatch (opt={optimize})");
        assert!(
            relocated_once,
            "GC relocation across cont.bind must have fired"
        );

        // worker_suspend(42) normal -> 42*3 + 7 = 133!
        let (trap, res) = run_with_hook(
            &mut vm,
            defs[0],
            42,
            0,
            false,
            &mut observed_ops,
            &mut relocated_once,
        );
        assert_eq!(trap, 0);
        assert_eq!(res, 133);

        // worker_suspend(42) with caught `$boom` exception -> 777!
        let (trap, res) = run_with_hook(
            &mut vm,
            defs[0],
            42,
            0,
            true,
            &mut observed_ops,
            &mut relocated_once,
        );
        assert_eq!(
            trap, 0,
            "try_table must catch exception thrown out of suspend"
        );
        assert_eq!(res, 777);

        // worker_switch(9, 0) -> 9 + 1000 = 1009!
        let (trap, res) = run_with_hook(
            &mut vm,
            defs[2],
            9,
            0,
            false,
            &mut observed_ops,
            &mut relocated_once,
        );
        assert_eq!(trap, 0);
        assert_eq!(res, 1009);

        // Verify ALL 7 continuation op_kinds (`0..=6`) were exercised live!
        for k in 0..=6u32 {
            assert!(
                observed_ops.contains(&k),
                "expected cont op_kind {k} to execute (observed={observed_ops:?})"
            );
        }
    }

    // 4. Verify `a64-inc` cold vs 1-fn warm rebuild produces 100% byte-identical AArch64 ELF!
    let tmp =
        std::env::temp_dir().join(format!("wtime_a64_stack_switch_inc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let opts_inc = A64CompileOptions {
        target: X64Target::StoreCdylib,
        optimize: true,
        verify: true,
        inc_cache_dir: Some(tmp.clone()),
        ..Default::default()
    };
    let _ = compile_wasm_to_aarch64_for_test(&wasm_v1, &opts_inc).expect("a64 warm seed");
    let warm_v2 = compile_wasm_to_aarch64_for_test(&wasm_v2, &opts_inc).expect("a64 warm v2");
    let cold_v2 = compile_wasm_to_aarch64_for_test(
        &wasm_v2,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("a64 cold v2");
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(
        warm_v2.elf, cold_v2.elf,
        "a64-inc 1-fn warm rebuild on stack-switching StoreCdylib must be byte-identical to cold"
    );
    let _ = STORE_CONT_SUPPORT_BIT;
}

#[test]
fn a64_cont_only_module_emits_unwindable_safepoints_and_traces_externref() {
    use crate::x64::store_rt::{
        STORE_ABI_VERSION, STORE_CALLEE_SAFEPOINT_BIT, STORE_CONT_SUPPORT_BIT,
        STORE_FLAG_USES_CONTINUATIONS, STORE_HEADER_TABLE_BIT,
    };
    use crate::x64::tests_unit::{code_sec, enc_body, export_sec, func_sec, section, wasm_module};

    // Continuation-only StoreCdylib (`uses_gc == false`, `uses_continuations == true`) holding
    // a live `externref` across `cont.new` + an imported `call` (cannot be inlined).
    let types = section(
        1,
        &[
            2, // 2 types
            0x60, 1, 0x6f, 1, 0x6f, // type 0: (externref) -> externref
            0x5d, 0, // type 1: (cont 0)
        ],
    );
    let imps = section(
        2,
        &[1, 3, b'e', b'n', b'v', 4, b's', b'i', b'n', b'k', 0x00, 0],
    );
    let funcs = func_sec(&[0]);
    let exps = export_sec(&[("driver", 0, 1)]);
    let elems = section(9, &[1, 0x03, 0x00, 1, 0]);
    let f1 = enc_body(
        &[],
        &[
            0xd2, 0, // ref.func 0
            0xe0, 1,    // cont.new $c
            0x1a, // drop
            0x20, 0, // local.get 0 (live externref across cont.new!)
            0x10, 0, // call 0 (imported func — never inlined!)
        ],
    );
    let wasm = wasm_module(&[types, imps, funcs, exps, elems, code_sec(&[f1])]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("aarch64 compile cont-only StoreCdylib");

    let mut vm = A64Vm::new(&img);
    let desc_addr = vm.alloc_seg(128);
    let get_desc = img
        .export_vaddrs
        .iter()
        .find(|(n, _)| n == "wt_store_get_desc")
        .expect("wt_store_get_desc export")
        .1;
    vm.x[0] = desc_addr;
    vm.run_until_ret(get_desc, 10_000).unwrap();

    let desc_abi = vm.read_u32(desc_addr).unwrap();
    let desc_flags = vm.read_u32(desc_addr + 4).unwrap();
    let code_start = vm.read_u64(desc_addr + 16).unwrap();
    let sp_hdr = vm.read_u64(desc_addr + 32).unwrap();

    let expected_abi = STORE_ABI_VERSION
        | STORE_HEADER_TABLE_BIT
        | STORE_CALLEE_SAFEPOINT_BIT
        | STORE_CONT_SUPPORT_BIT;
    assert_eq!(
        desc_abi, expected_abi,
        "AArch64 cont-only ABI word mismatch"
    );
    assert_eq!(
        desc_flags, STORE_FLAG_USES_CONTINUATIONS,
        "AArch64 cont-only flags must keep uses_gc == 0 and uses_continuations == 1"
    );
    assert_ne!(
        sp_hdr, 0,
        "AArch64 cont-only StoreCdylib must emit a non-null SafepointHeader"
    );

    let (sp_maps, sp_slots) = decode_a64_safepoint_map(&vm, code_start, sp_hdr);
    assert!(
        sp_maps.len() >= 2,
        "expected >= 2 AArch64 safepoints (cont.new + call), got {}",
        sp_maps.len()
    );
    // At least one safepoint (the `cont.new` call site) must trace the live `externref`
    // in either a stack slot or a callee-saved register (`live_callee_mask != 0`).
    let has_traced_externref = sp_maps.values().any(|&(_frame, _first, packed)| {
        let n_slots = (packed & ((1 << 22) - 1)) as usize;
        let live_callee = (packed >> 22) & 0x1f;
        n_slots > 0 || live_callee != 0
    });
    assert!(
        has_traced_externref,
        "AArch64 cont-only safepoint at cont.new must trace live externref (slots={sp_slots:?})"
    );
}

#[test]
fn aarch64_neon_gc_array_fill_and_copy_bulk_ops_and_register_preservation() {
    use crate::aarch64::compile_wasm_to_aarch64_for_test;
    use crate::aarch64::store_rt::{
        emit_a64_gc_array_copy, emit_a64_gc_array_fill, emit_a64_gc_array_fill_raw,
    };
    use crate::x64::tests_unit::{export_sec, func_sec, leb_u32, section, wasm_module};
    use crate::x64::{TRAP_INDIRECT_CALL, TRAP_OOB};

    let fill_raw = emit_a64_gc_array_fill_raw().unwrap();
    let fill = emit_a64_gc_array_fill().unwrap();
    let copy = emit_a64_gc_array_copy().unwrap();

    // Structural encoding checks: verify NEON `dup v30.*` + `stp q30, q30, [x9], #32` in fills
    // and `subs x3, x0, x1` + `ldp q30, q31, [x1], #32` / `stp q30, q31, [x0], #32` in copy.
    let to_words = |bytes: &[u8]| -> Vec<u32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect()
    };
    let fill_raw_words = to_words(&fill_raw.code);
    let fill_words = to_words(&fill.code);
    let copy_words = to_words(&copy.code);

    // `stp q30, q30, [x9], #32` == 0xac81_793e
    assert!(
        fill_raw_words.contains(&0xac81_793e),
        "emit_a64_gc_array_fill_raw must emit 32B NEON `stp q30, q30, [x9], #32`"
    );
    assert!(
        fill_words.contains(&0xac81_793e),
        "emit_a64_gc_array_fill must emit 32B NEON `stp q30, q30, [x9], #32`"
    );
    // `dup v30.16b/8h/4s/2d, x2`: 0x4e00_0c00 | (1<<size << 16) | (2 << 5) | 30
    for sz in 0u32..=3 {
        let dup_insn = 0x4e00_0c00 | ((1u32 << sz) << 16) | (2 << 5) | 30;
        assert!(
            fill_raw_words.contains(&dup_insn),
            "fill_raw missing dup_gp_128(size={sz})"
        );
        assert!(
            fill_words.contains(&dup_insn),
            "fill missing dup_gp_128(size={sz})"
        );
    }
    // `subs x3, x0, x1` == 0xeb01_0003, `ldp q30, q31, [x1], #32` == 0xacc1_7c3e,
    // `stp q30, q31, [x0], #32` == 0xac81_7c1e, `ldp q30, q31, [x1, #-32]!` == 0xadff_7c3e
    assert!(
        copy_words.contains(&0xeb01_0003),
        "array.copy must emit `subs x3, x0, x1` for exact overlap distance check"
    );
    assert!(
        copy_words.contains(&0xacc1_7c3e) && copy_words.contains(&0xac81_7c1e),
        "array.copy must emit fast forward 32B NEON `ldp/stp q30, q31`"
    );
    assert!(
        copy_words.contains(&0xadff_7c3e),
        "array.copy must emit backward overlapping 32B NEON `ldp q30, q31, [x1, #-32]!`"
    );

    // Helper to execute a standalone AArch64 helper function inside A64Vm and verify
    // ALL callee-saved GP (x19..x30) and ALL allocatable FP/NEON (v0..v29) are preserved!
    const RET_SENTINEL: u64 = 0xdead_beef_0000_0000;
    let init_canary_regs = |vm: &mut A64Vm| -> ([u64; 12], [[u8; 16]; 30]) {
        let mut gp_saved = [0u64; 12];
        for (i, slot) in gp_saved.iter_mut().enumerate() {
            let v = 0x9100_0000_0000_0000u64 ^ ((i as u64 + 1) * 0x0123_4567_89ab_cdef);
            vm.x[19 + i] = v;
            *slot = v;
        }
        vm.x[30] = RET_SENTINEL;
        gp_saved[11] = RET_SENTINEL;
        let mut fp_saved = [[0u8; 16]; 30];
        for (r, slot) in fp_saved.iter_mut().enumerate() {
            for (b, dst) in slot.iter_mut().enumerate() {
                *dst = ((r as u8).wrapping_mul(17))
                    .wrapping_add(b as u8)
                    .wrapping_add(3);
            }
            vm.v[r] = *slot;
        }
        (gp_saved, fp_saved)
    };
    let assert_canaries = |vm: &A64Vm, gp_saved: &[u64; 12], fp_saved: &[[u8; 16]; 30]| {
        for (i, &exp) in gp_saved.iter().enumerate() {
            assert_eq!(
                vm.x[19 + i],
                exp,
                "helper clobbered callee-saved GP x{}",
                19 + i
            );
        }
        for (r, exp) in fp_saved.iter().enumerate() {
            assert_eq!(
                &vm.v[r], exp,
                "helper clobbered allocatable FP/NEON register v{r}"
            );
        }
    };
    let run_helper = |vm: &mut A64Vm, entry: u64| {
        vm.pc = entry;
        for _ in 0..200_000 {
            if vm.pc == RET_SENTINEL {
                return;
            }
            vm.step().unwrap();
        }
        panic!("A64Vm helper timed out");
    };

    // Compile a StoreCdylib GC module with i8/i16/i32/i64 array.fill + array.copy first so we both
    // verify StoreCdylib compilation/disassembly AND initialize an A64Vm instance.
    let mut rec = vec![5]; // 5 types: 4 array types + 1 func
    for storage in [0x78u8, 0x77, 0x7f, 0x7e] {
        // (array (mut i8/i16/i32/i64))
        rec.extend_from_slice(&[0x5e, storage, 0x01]);
    }
    rec.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]); // (func (param i32) (result i32))
    let mut body = Vec::new();
    body.extend_from_slice(&[0x41, 42, 0x20, 0, 0xfb, 0x06, 1]); // array.new 1
    body.extend_from_slice(&[0x22, 1]); // local.tee 1
    body.extend_from_slice(&[0x41, 0, 0x41, 99, 0x20, 0, 0xfb, 0x10, 1]); // array.fill 1
    body.extend_from_slice(&[0x20, 0, 0xfb, 0x07, 1]); // array.new_default 1
    body.extend_from_slice(&[0x22, 2]); // local.tee 2
    body.extend_from_slice(&[0x41, 0, 0x20, 1, 0x41, 0, 0x20, 0, 0xfb, 0x11, 1, 1]); // array.copy 1 1
    body.extend_from_slice(&[0x20, 2, 0x41, 0, 0xfb, 0x0d, 1]); // array.get_u 1
    let mut locals = vec![1u8, 2u8, 0x63, 0x01]; // 2 locals of `(ref null 1)`
    locals.extend_from_slice(&body);
    locals.push(0x0b);
    let mut code = vec![1u8];
    leb_u32(&mut code, locals.len() as u32);
    code.extend_from_slice(&locals);
    let wasm = wasm_module(&[
        section(1, &rec),
        func_sec(&[4]),
        export_sec(&[("test_bulk", 0, 0)]),
        section(10, &code),
    ]);
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::StoreCdylib,
            ..Default::default()
        },
    )
    .expect("AArch64 StoreCdylib compile for vectorized GC array bulk ops failed");
    verify_disasm_aarch64("gc_array_bulk_neon", &img.elf);

    let mut vm = A64Vm::new(&img);
    let raw_pc = vm.alloc_seg(fill_raw.code.len().max(64));
    vm.write_bytes(raw_pc, &fill_raw.code).unwrap();
    let fill_pc = vm.alloc_seg(fill.code.len().max(64));
    vm.write_bytes(fill_pc, &fill.code).unwrap();
    let copy_pc = vm.alloc_seg(copy.code.len().max(64));
    vm.write_bytes(copy_pc, &copy.code).unwrap();

    // 1. Exhaustive `HELPER_GC_ARRAY_FILL_RAW` and `HELPER_GC_ARRAY_FILL` across elem_sz 1/2/4/8/16.
    let buf = vm.alloc_seg(4096);
    for &elem_sz in &[1u32, 2, 4, 8, 16] {
        let val_u64: u64 = 0xfedc_ba98_7654_3210;
        let val_v128: [u8; 16] = [
            0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ];
        let elem_bytes: &[u8] = if elem_sz == 16 {
            &val_v128
        } else {
            &val_u64.to_le_bytes()[..elem_sz as usize]
        };
        let max_len = if elem_sz == 16 { 11 } else { 67 };
        for len in 0u32..=max_len {
            let total_bytes = 8 + (len as usize) * (elem_sz as usize);
            let guard = 64usize;
            let init_mem = vec![0xA5u8; total_bytes + guard];
            vm.write_bytes(buf, &init_mem).unwrap();
            vm.write_bytes(buf, &0x1234_5678u32.to_le_bytes()).unwrap();
            vm.write_bytes(buf + 4, &len.to_le_bytes()).unwrap();

            let (gp_c, fp_c) = init_canary_regs(&mut vm);
            vm.x[0] = buf;
            vm.x[1] = u64::from(len);
            vm.x[2] = val_u64;
            vm.x[3] = u64::from(elem_sz);
            if elem_sz == 16 {
                vm.v[30] = val_v128;
            }
            run_helper(&mut vm, raw_pc);
            assert_eq!(vm.x[0], buf, "fill_raw must return arr_ptr in X0");
            assert_canaries(&vm, &gp_c, &fp_c);

            let got = vm.read_bytes(buf, total_bytes + guard).unwrap();
            assert_eq!(&got[0..4], &0x1234_5678u32.to_le_bytes());
            assert_eq!(&got[4..8], &len.to_le_bytes());
            for i in 0..len as usize {
                let s = 8 + i * elem_sz as usize;
                assert_eq!(
                    &got[s..s + elem_sz as usize],
                    elem_bytes,
                    "fill_raw elem mismatch elem_sz={elem_sz} len={len} i={i}"
                );
            }
            assert!(
                got[total_bytes..].iter().all(|&b| b == 0xA5),
                "fill_raw overwrote past array end! elem_sz={elem_sz} len={len}"
            );
        }

        // `HELPER_GC_ARRAY_FILL` with non-zero offsets & sentinel bytes before/after slice!
        let arr_len = if elem_sz == 16 { 12u32 } else { 75u32 };
        let total_bytes = 8 + (arr_len as usize) * (elem_sz as usize);
        for &dst_off in &[0u32, 1, 3, 5] {
            for &fill_len in &[0u32, 1, 2, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 65] {
                if dst_off + fill_len > arr_len {
                    continue;
                }
                let mut init_mem = vec![0x5Au8; total_bytes + 64];
                init_mem[0..4].copy_from_slice(&0xCAFE_BABEu32.to_le_bytes());
                init_mem[4..8].copy_from_slice(&arr_len.to_le_bytes());
                vm.write_bytes(buf, &init_mem).unwrap();

                let (gp_c, fp_c) = init_canary_regs(&mut vm);
                vm.x[0] = buf;
                vm.x[1] = u64::from(dst_off);
                vm.x[2] = val_u64;
                vm.x[3] = u64::from(fill_len);
                vm.x[4] = u64::from(elem_sz);
                if elem_sz == 16 {
                    vm.v[30] = val_v128;
                }
                run_helper(&mut vm, fill_pc);
                assert_eq!(vm.x[16] as u32, 0);
                assert_canaries(&vm, &gp_c, &fp_c);

                let got = vm.read_bytes(buf, total_bytes + 64).unwrap();
                let mut expected = init_mem.clone();
                for i in dst_off as usize..(dst_off + fill_len) as usize {
                    let s = 8 + i * elem_sz as usize;
                    expected[s..s + elem_sz as usize].copy_from_slice(elem_bytes);
                }
                assert_eq!(
                    got, expected,
                    "array.fill mismatch elem_sz={elem_sz} dst_off={dst_off} fill_len={fill_len}"
                );
            }
        }
        // OOB and null trap checks for `HELPER_GC_ARRAY_FILL`.
        let (gp_c, fp_c) = init_canary_regs(&mut vm);
        vm.x[0] = 0;
        vm.x[1] = 0;
        vm.x[2] = val_u64;
        vm.x[3] = 1;
        vm.x[4] = u64::from(elem_sz);
        run_helper(&mut vm, fill_pc);
        assert_eq!(vm.x[16] as u32, u32::from(TRAP_INDIRECT_CALL));
        assert_canaries(&vm, &gp_c, &fp_c);

        let (gp_c, fp_c) = init_canary_regs(&mut vm);
        vm.x[0] = buf;
        vm.x[1] = u64::from(arr_len);
        vm.x[2] = val_u64;
        vm.x[3] = 1;
        vm.x[4] = u64::from(elem_sz);
        run_helper(&mut vm, fill_pc);
        assert_eq!(vm.x[16] as u32, u32::from(TRAP_OOB));
        assert_canaries(&vm, &gp_c, &fp_c);
    }

    // 2. Exhaustive `HELPER_GC_ARRAY_COPY` overlap + non-overlap matrix across elem_sz 1/2/4/8/16.
    let copy_arena = vm.alloc_seg(8192);
    for &elem_sz in &[1u32, 2, 4, 8, 16] {
        let n_elems = if elem_sz == 16 { 16usize } else { 80usize };
        let byte_cap = n_elems * elem_sz as usize;
        // (a) Same-array overlap matrix (dst_off < src_off, dst_off == src_off, dst_off > src_off
        // both overlapping and non-overlapping!).
        let lengths: &[usize] = if elem_sz == 16 {
            &[0, 1, 2, 3, 4, 5, 7]
        } else {
            &[0, 1, 2, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 48, 63, 64, 65]
        };
        for &len in lengths {
            let pairs: &[(usize, usize)] = &[
                (0, 0),
                (1, 0),
                (0, 1),
                (3, 1),
                (1, 3),
                (len, 0),     // exact touching non-overlap dst > src
                (len + 1, 0), // disjoint dst > src
                (0, len),     // exact touching non-overlap dst < src
            ];
            for &(dst_off, src_off) in pairs {
                if dst_off + len > n_elems || src_off + len > n_elems {
                    continue;
                }
                let mut mem = vec![0u8; 8 + byte_cap + 64];
                mem[0..4].copy_from_slice(&0x1111_2222u32.to_le_bytes());
                mem[4..8].copy_from_slice(&(n_elems as u32).to_le_bytes());
                for (i, b) in mem[8..8 + byte_cap].iter_mut().enumerate() {
                    *b = ((i * 73 + 19) & 0xff) as u8;
                }
                mem[8 + byte_cap..].fill(0xCC);
                vm.write_bytes(copy_arena, &mem).unwrap();

                let mut expected = mem.clone();
                let b_len = len * elem_sz as usize;
                let s_start = 8 + src_off * elem_sz as usize;
                let d_start = 8 + dst_off * elem_sz as usize;
                expected.copy_within(s_start..s_start + b_len, d_start);

                let (gp_c, fp_c) = init_canary_regs(&mut vm);
                vm.x[0] = copy_arena;
                vm.x[1] = dst_off as u64;
                vm.x[2] = copy_arena;
                vm.x[3] = src_off as u64;
                vm.x[4] = len as u64;
                vm.x[5] = u64::from(elem_sz);
                run_helper(&mut vm, copy_pc);
                assert_eq!(vm.x[16] as u32, 0);
                assert_canaries(&vm, &gp_c, &fp_c);

                let got = vm.read_bytes(copy_arena, mem.len()).unwrap();
                assert_eq!(
                    got, expected,
                    "array.copy overlap mismatch elem_sz={elem_sz} dst={dst_off} src={src_off} len={len}"
                );
            }
        }

        // (b) Distinct nursery-allocated arrays where `dst_arr > src_arr` (must route to fast forward!).
        let src_arr = copy_arena;
        let dst_arr = copy_arena + 4096;
        for &len in lengths {
            if len > n_elems {
                continue;
            }
            let mut src_mem = vec![0u8; 8 + byte_cap + 32];
            src_mem[4..8].copy_from_slice(&(n_elems as u32).to_le_bytes());
            for (i, b) in src_mem[8..8 + byte_cap].iter_mut().enumerate() {
                *b = ((i * 37 + 11) & 0xff) as u8;
            }
            let mut dst_mem = vec![0xE7u8; 8 + byte_cap + 32];
            dst_mem[4..8].copy_from_slice(&(n_elems as u32).to_le_bytes());
            vm.write_bytes(src_arr, &src_mem).unwrap();
            vm.write_bytes(dst_arr, &dst_mem).unwrap();

            let (gp_c, fp_c) = init_canary_regs(&mut vm);
            vm.x[0] = dst_arr;
            vm.x[1] = 0;
            vm.x[2] = src_arr;
            vm.x[3] = 0;
            vm.x[4] = len as u64;
            vm.x[5] = u64::from(elem_sz);
            run_helper(&mut vm, copy_pc);
            assert_eq!(vm.x[16] as u32, 0);
            assert_canaries(&vm, &gp_c, &fp_c);

            let mut expected = dst_mem.clone();
            let b_len = len * elem_sz as usize;
            expected[8..8 + b_len].copy_from_slice(&src_mem[8..8 + b_len]);
            let got = vm.read_bytes(dst_arr, dst_mem.len()).unwrap();
            assert_eq!(
                got, expected,
                "disjoint nursery array.copy mismatch elem_sz={elem_sz} len={len}"
            );
        }
    }
}

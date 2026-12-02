use std::collections::BTreeMap;

use super::emulator::{A64Vm, RET_SENTINEL};
use crate::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_for_test};
use crate::x64::OFF_MEM_BASE;
use crate::x64::module::X64Target;

const COPY_DIRS: [(u8, u8); 7] = [(0, 0), (0, 1), (0, 2), (2, 0), (2, 1), (2, 2), (3, 2)];

fn host_views_module() -> Vec<u8> {
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let mut imports = vec![2];
    for (module, name) in [("env", "inspect"), ("squid:par", "dispatch")] {
        enc_str(&mut imports, module);
        enc_str(&mut imports, name);
        imports.extend([0, 0]);
    }
    let mut exports = vec![
        ("memory".to_owned(), 2, 0),
        ("squid:host_ro".into(), 2, 1),
        ("squid:host_rw".into(), 2, 2),
        ("squid:host_rw_second".into(), 2, 3),
        ("squid:host_ro_second".into(), 2, 4),
    ];
    // Wasm index 2 is the real four-argument worker installed in table slot 0.
    let mut bodies = vec![enc_body(&[], &[0x20, 0])];
    let mut add = |name: &str, body: &[u8]| {
        exports.push((name.into(), 0, bodies.len() as u32 + 2));
        bodies.push(enc_body(
            if name == "sum" { &[(1, 0x7f)] } else { &[] },
            body,
        ));
    };
    add("inspect", &[0x20, 0, 0x10, 0]);
    add("dispatch", &[0x20, 0, 0x10, 1]);
    // The host supplies dst/src offsets in mem0 words 0 and 1, and length as an argument.
    let offsets = [0x41, 0, 0x28, 2, 0, 0x41, 4, 0x28, 2, 0];
    for (dst, src) in COPY_DIRS {
        let mut op = offsets.to_vec();
        op.extend([0x20, 0, 0xfc, 10, dst, src, 0x20, 0]);
        add(&format!("copy{dst}{src}"), &op);
    }
    add(
        "fill",
        &[0x41, 0, 0x28, 2, 0, 0x41, 33, 0x20, 0, 0xfc, 11, 2, 0x20, 0],
    );
    // Write and read back 32 bits at the requested byte offset in RW.
    add(
        "scalar",
        &[
            0x20, 0, 0x41, 42, 0x36, 0x42, 2, 0, 0x20, 0, 0x28, 0x42, 2, 0,
        ],
    );
    add(
        "vector",
        &[
            0x20, 0, 0x41, 0, 0xfd, 0, 0x40, 1, 0, 0xfd, 11, 0x40, 2, 0, 0x20, 0, 0xfd, 0, 0x40, 2,
            0, 0xfd, 0x16, 15,
        ],
    );
    // Replace lane 3 with RO[1], store just that lane to RW, read it back.
    add(
        "lane",
        &[
            0x20, 0, 0x41, 1, 0x41, 0, 0xfd, 0, 0x40, 2, 0, 0xfd, 0x54, 0x40, 1, 0, 3, 0xfd, 0x58,
            0x40, 2, 0, 3, 0x20, 0, 0x2d, 0x40, 2, 0,
        ],
    );
    // Sum a descending prefix of RO bytes. The view can be rebound between calls.
    add(
        "sum",
        &[
            0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0x41, 1,
            0x6b, 0x22, 0, 0x2d, 0x40, 1, 0, 0x20, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 1,
        ],
    );
    add("size", &[0x3f, 2]);
    let mut types = vec![0; bodies.len()];
    types[0] = 1;
    let exports: Vec<_> = exports
        .iter()
        .map(|(n, k, i)| (n.as_str(), *k, *i))
        .collect();
    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f; 4], &[0x7f])]),
        section(2, &imports),
        func_sec(&types),
        section(4, &[1, 0x70, 1, 1, 1]),
        section(5, &[5, 1, 1, 3, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1]),
        export_sec(&exports),
        section(9, &[1, 0, 0x41, 0, 0x0b, 1, 2]),
        code_sec(&bodies),
    ])
}

#[test]
fn aarch64_host_view_bind_access_and_dispatch() {
    use crate::x64::{OFF_IN_CALL, TRAP_HOST, TRAP_OOB};
    let wasm = host_views_module();
    for hardened in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                spectre_mitigations: hardened,
                ..Default::default()
            },
        )
        .unwrap();
        let mut indexed_byte = super::asm::A64Asm::new();
        indexed_byte.ldrb_reg(
            super::asm::Reg::X0,
            super::asm::Reg::X22,
            super::asm::Reg::X16,
            false,
        );
        let load = u32::from_le_bytes(indexed_byte.code.try_into().unwrap());
        assert!(
            img.text
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&word| u32::from_le_bytes(word) & !31 == load),
            "RO byte loop must use its cached base and checked index"
        );
        let exp: BTreeMap<_, _> = img.export_vaddrs.iter().cloned().collect();
        let mut vm = A64Vm::new(&img);
        let trap = vm.alloc_seg(8);
        let result = vm.alloc_seg(8);
        let name_buf = vm.alloc_seg(32);
        let ac = vm.alloc_seg(32);
        let call = |vm: &mut A64Vm, name: &str, args: &[u64]| {
            vm.x[..args.len()].copy_from_slice(args);
            vm.run_until_ret(exp[name], 500_000)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            vm.x[0]
        };
        let callback = vm.alloc_seg(16);
        let mut stub = super::asm::A64Asm::new();
        stub.movz(false, super::asm::Reg::X0, 0, 0);
        stub.ret();
        vm.write_bytes(callback, &stub.code).unwrap();
        let ctx = call(&mut vm, "wtime_aot_new", &[0, callback, 0, trap]);
        assert_ne!(ctx, 0);
        let mem = vm.read_u64(ctx + OFF_MEM_BASE as u64).unwrap();
        let buf = vm.alloc_seg(128);
        let ro = "wtime_aot_bind_ro_memory";
        let rw = "wtime_aot_bind_rw_memory";
        for (api, i) in [(ro, 1), (rw, 2)] {
            assert_eq!(call(&mut vm, api, &[ctx, i, mem + 65536, 1]), 1);
            assert_eq!(call(&mut vm, api, &[ctx, i, u64::MAX - 1, 4]), 1);
        }
        assert_eq!(call(&mut vm, ro, &[ctx, 1, buf, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 32, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 3, buf + 64, 32]), 0);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 31, 4]), 1);
        assert_eq!(call(&mut vm, rw, &[ctx, 2, buf + 63, 4]), 1);
        assert_eq!(call(&mut vm, ro, &[ctx, 1, buf + 31, 4]), 1);
        vm.write_bytes(ac, &ctx.to_le_bytes()).unwrap();
        let guest = |vm: &mut A64Vm, name: &str, arg| {
            vm.write_bytes(name_buf, name.as_bytes()).unwrap();
            vm.x[..6].copy_from_slice(&[ctx, name_buf, name.len() as u64, arg, result, trap]);
            vm.run_until_ret(exp["wtime_aot_call_export"], 500_000)
                .unwrap();
            (vm.x[0], vm.read_u64(result).unwrap())
        };
        let bases = [mem, buf, buf + 32, buf + 64];
        for (dst, src) in COPY_DIRS {
            let from = bases[src as usize] + 8;
            let to = bases[dst as usize] + 10;
            let data: Vec<u8> = (0..20).collect();
            vm.write_bytes(from, &data).unwrap();
            vm.write_bytes(mem, &[10, 0, 0, 0, 8, 0, 0, 0]).unwrap();
            let name = format!("copy{dst}{src}");
            assert_eq!(guest(&mut vm, &name, 20).0, 0);
            assert_eq!(vm.read_bytes(to, 20).unwrap(), data);
            vm.write_bytes(mem + 4, &u32::MAX.to_le_bytes()).unwrap();
            assert_eq!(guest(&mut vm, &name, 20).0, 1);
            assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_OOB]);
            assert_eq!(vm.read_bytes(to, 20).unwrap(), data);
        }
        vm.write_bytes(mem, &0u32.to_le_bytes()).unwrap();
        assert_eq!(guest(&mut vm, "fill", 32).0, 0);
        assert_eq!(vm.read_bytes(buf + 32, 32).unwrap(), [33; 32]);
        assert_eq!(guest(&mut vm, "fill", 33).0, 1);
        assert_eq!(guest(&mut vm, "scalar", 28), (0, 42));
        assert_eq!(guest(&mut vm, "scalar", 29).0, 1);
        vm.write_bytes(buf, &[7; 32]).unwrap();
        assert_eq!(guest(&mut vm, "vector", 16), (0, 7));
        assert_eq!(guest(&mut vm, "lane", 31), (0, 7));
        assert_eq!(guest(&mut vm, "sum", 32), (0, 224));
        assert_eq!(guest(&mut vm, "sum", 33).0, 1);
        assert_eq!(guest(&mut vm, "dispatch", 0).0, 2);
        assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_HOST]);
        for i in [2, 3] {
            assert_eq!(call(&mut vm, "wtime_aot_unbind_rw_memory", &[ctx, i]), 0);
        }
        assert_eq!(call(&mut vm, rw, &[ctx, 2, 0, 0]), 0);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[1]).unwrap();
        assert_eq!(
            call(
                &mut vm,
                "wtime_aot_call_pure_worker",
                &[ac, 0, buf, result, trap]
            ),
            2
        );
        assert_eq!(vm.read_bytes(trap, 1).unwrap(), [TRAP_HOST]);
        assert_eq!(call(&mut vm, "wtime_aot_unbind_rw_memory", &[ctx, 2]), 1);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[0]).unwrap();
        assert_eq!(call(&mut vm, "wtime_aot_unbind_rw_memory", &[ctx, 2]), 0);
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[1]).unwrap();
        assert_eq!(
            call(
                &mut vm,
                "wtime_aot_call_pure_worker",
                &[ac, 0, buf, result, trap]
            ),
            0
        );
        vm.write_bytes(ctx + OFF_IN_CALL as u64, &[0]).unwrap();
        assert_eq!(call(&mut vm, "wtime_aot_unbind_ro_memory", &[ctx, 1]), 0);
        assert_eq!(guest(&mut vm, "dispatch", 0).0, 0);
        assert_eq!(guest(&mut vm, "sum", 1).0, 1);
    }
}

#[test]
fn aarch64_nested_forwarding_allocation_size_and_context_restore() {
    use crate::x64::gc_rt::{GC_OFF_ALLOC_LIMIT, GC_OFF_ALLOC_PTR, GC_OFF_STACK_CHAIN};
    use crate::x64::tests_unit::{
        code_sec, enc_str, export_sec, func_sec, leb_u32, section, wasm_module,
    };
    use crate::x64::{
        OFF_MEM_RESERVE_BYTES, OFF_STORE_CANON_MAP, OFF_STORE_FUNC_REFS, OFF_STORE_PTR,
        STORE_OFF_GC_COLLECT_FN, STORE_OFF_HOST_CALL_FN, StoreContextRestore,
    };
    fn body(n: u8, target: u8, calls: usize, interleave: bool) -> Vec<u8> {
        let mut b = vec![1, n, 0x63, 0]; // n locals of type (ref null 0)
        b.extend([0x41, 0]);
        let mut emitted_calls = 0usize;
        for i in 0..n {
            b.extend([0x41, i + 1, 0xfb, 0, 0, 0x21, i]); // local[i] = struct.new(i+1)
            if interleave && emitted_calls < calls {
                b.extend([0x10, target, 0x6a]);
                emitted_calls += 1;
            }
        }
        while emitted_calls < calls {
            b.extend([0x10, target, 0x6a]);
            emitted_calls += 1;
        }
        for i in 0..n {
            b.extend([0x20, i, 0xfb, 2, 0, 0, 0x6a]);
        }
        b.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, b.len() as u32);
        out.extend(b);
        out
    }
    let mut imports = vec![1];
    enc_str(&mut imports, "env");
    enc_str(&mut imports, "collect");
    imports.extend([0, 1]);
    let mut secs = vec![
        section(1, &[2, 0x5f, 1, 0x7f, 0, 0x60, 0, 1, 0x7f]),
        section(2, &imports),
        func_sec(&[1, 1]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[body(6, 2, 1, false), body(5, 0, 8, true)]),
    ];
    let wasm = wasm_module(&secs);
    let mut hint = Vec::new();
    enc_str(&mut hint, "squid:cold");
    hint.extend([1, 2, 1, 2]);
    secs.push(section(0, &hint));
    let cold = wasm_module(&secs);
    let mut sizes = Vec::new();
    for (input, size, restore) in [
        (&wasm, false, StoreContextRestore::Inline),
        (&wasm, true, StoreContextRestore::Inline),
        (&cold, false, StoreContextRestore::Inline),
        (&wasm, true, StoreContextRestore::Shared),
    ] {
        let img = compile_wasm_to_aarch64_for_test(
            input,
            &A64CompileOptions {
                target: X64Target::StoreCdylib,
                optimize: false,
                optimize_for_size: size,
                store_context_restore: restore,
                ..Default::default()
            },
        )
        .unwrap();
        sizes.push(img.text.len());
        let mut vm = A64Vm::new(&img);
        let desc = vm.alloc_seg(96);
        vm.x[0] = desc;
        vm.run_until_ret(img.export_vaddrs[0].1, 1000).unwrap();
        let code = vm.read_u64(desc + 16).unwrap();
        let hdr = vm.read_u64(desc + 32).unwrap();
        assert_eq!(vm.read_u32(hdr + 4).unwrap(), 3);
        let mut maps = BTreeMap::new();
        for i in 0..vm.read_u32(hdr).unwrap() {
            let at = hdr + 16 + 16 * u64::from(i);
            let pc = code + u64::from(vm.read_u32(at).unwrap());
            maps.insert(
                pc,
                (
                    vm.read_u32(at + 4).unwrap(),
                    vm.read_u32(at + 8).unwrap(),
                    vm.read_u32(at + 12).unwrap(),
                ),
            );
        }
        let slots = hdr + u64::from(vm.read_u32(hdr + 12).unwrap());
        let target = |vm: &A64Vm, off| {
            let table = vm.read_u64(desc + off).unwrap();
            table.wrapping_add_signed(i64::from(vm.read_u32(table).unwrap() as i32))
        };
        let entry = target(&vm, 72);
        let tramp = target(&vm, 80);
        let state = vm.alloc_seg(4096);
        let ctx = vm.alloc_seg(4096);
        let host_ctx = vm.alloc_seg(64);
        let refs = vm.alloc_seg(32);
        let funcref = vm.alloc_seg(32);
        let mem_desc = vm.alloc_seg(32);
        let canon = vm.alloc_seg(16);
        let heap = vm.alloc_seg(4096);
        let gc = vm.alloc_seg(8);
        let host = vm.alloc_seg(8);
        for (addr, v) in [
            (ctx + OFF_STORE_PTR as u64, state),
            (ctx + OFF_STORE_CANON_MAP as u64, canon),
            (ctx + OFF_STORE_FUNC_REFS as u64, refs),
            (refs, funcref),
            (funcref, tramp),
            (funcref + 8, host_ctx),
            (ctx + OFF_MEM_RESERVE_BYTES as u64, mem_desc),
            (host_ctx + 16, state),
            (host_ctx + 24, mem_desc),
            (state + GC_OFF_ALLOC_PTR as u64, heap),
            (state + GC_OFF_ALLOC_LIMIT as u64, heap),
            (state + STORE_OFF_HOST_CALL_FN as u64, host),
            (state + STORE_OFF_GC_COLLECT_FN as u64, gc),
        ] {
            vm.write_bytes(addr, &v.to_le_bytes()).unwrap();
        }
        let mut moved = Vec::new();
        let mut host_calls = 0;
        let mut nested_bits = 0;
        let mut spill_roots = 0;
        vm.x[18] = 0x1234_5678;
        vm.x[28] = ctx;
        vm.x[30] = RET_SENTINEL;
        vm.pc = entry;
        for _ in 0..50_000 {
            if vm.pc == RET_SENTINEL {
                break;
            }
            if vm.pc != gc && vm.pc != host {
                vm.step().unwrap();
                continue;
            }
            let mut ret = if vm.pc == gc {
                vm.x[2]
            } else {
                host_calls += 1;
                let chain = vm.read_u64(state + GC_OFF_STACK_CHAIN as u64).unwrap();
                vm.read_u64(chain + 16).unwrap()
            };
            let mut save: [u64; 5] = std::array::from_fn(|i| ret - 16 - 8 * i as u64);
            let mut roots = Vec::new();
            let mut depth = 0;
            while let Some(&(frame, first, packed)) = maps.get(&vm.read_u64(ret).unwrap()) {
                let sp = ret + 8;
                let live = (packed >> 22) & 31;
                if depth > 0 {
                    nested_bits |= live;
                }
                let count = packed & 0x3f_ffff;
                spill_roots += count;
                for i in 0..count {
                    roots.push(
                        sp + u64::from(vm.read_u32(slots + 4 * u64::from(first + i)).unwrap()),
                    );
                }
                ret = sp + u64::from(frame);
                let mut pos = 0;
                for (i, addr) in save.iter_mut().enumerate() {
                    if live & (1 << i) != 0 {
                        roots.push(*addr);
                    }
                    if (packed >> 27) & (1 << i) != 0 {
                        *addr = ret - 16 - 8 * pos;
                        pos += 1;
                    }
                }
                depth += 1;
            }
            if vm.pc == host {
                assert_eq!(depth, 2);
            }
            let mut forwarding = BTreeMap::new();
            for addr in roots {
                let old = vm.read_u64(addr).unwrap();
                if old == 0 {
                    continue;
                }
                let new = *forwarding.entry(old).or_insert_with(|| {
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
            if vm.pc == gc {
                let limit = vm.read_u64(state + GC_OFF_ALLOC_PTR as u64).unwrap() + vm.x[1];
                vm.write_bytes(state + GC_OFF_ALLOC_LIMIT as u64, &limit.to_le_bytes())
                    .unwrap();
            } else {
                vm.write_bytes(vm.x[3], &1u64.to_le_bytes()).unwrap();
            }
            vm.x[0] = 0;
            vm.pc = vm.x[30];
        }
        assert_eq!(vm.pc, RET_SENTINEL);
        assert_eq!(vm.x[16], 0);
        assert_eq!(vm.x[0], 21 + 15 + 8);
        assert_eq!(host_calls, 8);
        assert_eq!(nested_bits, 31);
        assert!(spill_roots > 0);
        assert_eq!(vm.x[18], 0x1234_5678);
    }
    eprintln!(
        "AArch64 nested fixture .text bytes (inline, size, cold, size+shared restore): {sizes:?}"
    );
    assert!(sizes[1] < sizes[0]);
    assert!(sizes[2] < sizes[0] && sizes[1] <= sizes[2]);
    assert!(sizes[3] < sizes[1]);
}

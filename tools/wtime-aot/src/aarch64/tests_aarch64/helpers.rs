use std::collections::BTreeMap;
use std::process::Command;

use wtime_runtime::{Config, Engine, External, Linker, RunOutcome, Store, Value};

use super::emulator::A64Vm;
use crate::aarch64::{A64CompileOptions, A64CompiledImage, compile_wasm_to_aarch64_for_test};
use crate::x64::module::{X64Target, x64_validate_features, x64_validate_limits};
use crate::x64::{HELPER_INITIALIZE, OFF_MEM_BASE, OFF_MEM_MAX_PAGES, OFF_STACK_FLOOR};

pub(super) fn verify_disasm_aarch64(label: &str, elf_bytes: &[u8]) {
    let dir = std::env::temp_dir().join(format!("wtime-a64-test-{}-{}", std::process::id(), label));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.elf");
    std::fs::write(&path, elf_bytes).unwrap();
    let out = Command::new("llvm-objdump")
        .args(["--triple=aarch64", "-d", "-h", path.to_str().unwrap()])
        .output()
        .expect("llvm-objdump must be installed to verify AArch64 encodings");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "llvm-objdump failed on {label}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("elf64-littleaarch64"),
        "expected elf64-littleaarch64 header for {label}, got:\n{}",
        &stdout[..stdout.len().min(400)]
    );
    for line in stdout.lines() {
        assert!(
            !line.contains("<unknown>") && !line.contains(".word"),
            "invalid AArch64 encoding in {label}: {line}"
        );
    }
}

/// Runs `(name, arg)` through both `wtime-runtime` and the compiled AArch64 ELF64 binary
/// (via `wtime_aot_new` + `wtime_aot_call_export` inside `A64Vm`) and asserts bit-exact parity!
pub(super) fn assert_aarch64_oracle(
    label: &str,
    wasm: &[u8],
    calls: &[(&str, Value)],
    mem_check_len: usize,
) {
    let img = compile_wasm_to_aarch64_for_test(
        wasm,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 0,
            deadline: None,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("aarch64 compile failed for {label}: {e:?}"));
    verify_disasm_aarch64(label, &img.elf);
    assert_aarch64_image_matches_oracle(label, wasm, calls, mem_check_len, &img);
}

pub(super) fn assert_aarch64_image_matches_oracle(
    label: &str,
    wasm: &[u8],
    calls: &[(&str, Value)],
    mem_check_len: usize,
    img: &A64CompiledImage,
) {
    // 1. Reference `wtime-runtime` instance.
    let cfg = Config {
        features: x64_validate_features(),
        limits: x64_validate_limits(),
    };
    let engine = Engine::new(cfg).unwrap();
    let compiled = engine.compile(wasm).unwrap();
    let mut store = Store::new(&engine);
    let linker = Linker::new(&engine);
    let inst = linker.instantiate(&mut store, &compiled).unwrap();

    // 2. Emulated AArch64 instance calling real `wtime_aot_new` & `wtime_aot_call_export`!
    let mut vm = A64Vm::new(img);
    let exp_map: BTreeMap<String, u64> = img.export_vaddrs.iter().cloned().collect();
    let fn_new = exp_map["wtime_aot_new"];
    let fn_call = exp_map["wtime_aot_call_export"];
    let fn_ver = exp_map["wtime_aot_abi_version"];

    vm.run_until_ret(fn_ver, 100).unwrap();
    assert_eq!(vm.x[0], 1, "{label}: wtime_aot_abi_version must return 1");

    let scratch_page = vm.alloc_seg(4096);
    let trap_ptr = scratch_page;
    let res_ptr = scratch_page + 16;
    let name_buf = scratch_page + 64;

    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = trap_ptr;
    vm.run_until_ret(fn_new, 10_000_000).unwrap();
    let ctx_ptr = vm.x[0];
    assert_ne!(ctx_ptr, 0, "{label}: wtime_aot_new returned NULL");

    for &(fname, ref arg) in calls {
        let External::Func(fhandle) = inst.export(&store, fname).unwrap() else {
            panic!("export {fname} is not a func");
        };
        let ref_res = store.invoke(fhandle, std::slice::from_ref(arg));
        let arg_bits: u64 = match *arg {
            Value::I32(v) => u64::from(v as u32),
            Value::I64(v) => v as u64,
            Value::F32(b) => u64::from(b),
            Value::F64(b) => b,
            _ => panic!("unsupported oracle arg {arg:?}"),
        };
        vm.write_bytes(name_buf, fname.as_bytes()).unwrap();
        vm.write_bytes(trap_ptr, &[0u8]).unwrap();
        vm.write_bytes(res_ptr, &0u64.to_le_bytes()).unwrap();
        vm.x[0] = ctx_ptr;
        vm.x[1] = name_buf;
        vm.x[2] = fname.len() as u64;
        vm.x[3] = arg_bits;
        vm.x[4] = res_ptr;
        vm.x[5] = trap_ptr;
        vm.run_until_ret(fn_call, 50_000_000).unwrap();
        let rc = vm.x[0] as u32;
        let a64_trap = vm.read_bytes(trap_ptr, 1).unwrap()[0];
        let a64_res = vm.read_u64(res_ptr).unwrap();
        match ref_res {
            Ok(RunOutcome::Returned(vals)) => {
                assert_eq!(
                    rc, 0,
                    "{label}/{fname}({arg:?}): expected ok, got rc={rc} trap={a64_trap}"
                );
                let expected_bits: u64 = match vals.first() {
                    None => 0,
                    Some(Value::I32(v)) => u64::from(*v as u32),
                    Some(Value::I64(v)) => *v as u64,
                    Some(Value::F32(b)) => u64::from(*b),
                    Some(Value::F64(b)) => *b,
                    other => panic!("unexpected ret {other:?}"),
                };
                assert_eq!(
                    a64_res, expected_bits,
                    "{label}/{fname}({arg:?}): AArch64={a64_res:#x} != wtime-runtime={expected_bits:#x}"
                );
            }
            Ok(RunOutcome::Exception(_)) | Err(_) => {
                assert_eq!(
                    rc, 1,
                    "{label}/{fname}({arg:?}): expected guest trap rc=1, got rc={rc}"
                );
                assert_ne!(
                    a64_trap, 0,
                    "{label}/{fname}({arg:?}): trap code must be non-zero"
                );
            }
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    if mem_check_len > 0 {
        let External::Memory(mhandle) = inst
            .export(&store, "wtime:memory")
            .or_else(|_| inst.export(&store, "memory"))
            .unwrap()
        else {
            panic!("missing exported memory");
        };
        let ref_mem = store.read_memory(mhandle, 0, mem_check_len).unwrap();
        let a64_mem_base = vm.read_u64(ctx_ptr + OFF_MEM_BASE as u64).unwrap();
        let a64_slice = vm.read_bytes(a64_mem_base, mem_check_len).unwrap();
        assert_eq!(
            a64_slice,
            ref_mem.as_slice(),
            "{label}: memory content mismatch"
        );
    }
    let _ = (HELPER_INITIALIZE, OFF_MEM_MAX_PAGES, OFF_STACK_FLOOR);
}

pub(super) fn verify_store_elf_and_desc(
    label: &str,
    img: &A64CompiledImage,
) -> (
    crate::x64::store_rt::StoreModuleMeta,
    u32,
    u64,
    u64,
    u64,
    u64,
) {
    // 1. Validate ELF64 EM_AARCH64 (183) ET_DYN (3) header.
    assert!(img.elf.len() >= 64, "{label}: ELF truncated");
    assert_eq!(&img.elf[0..4], b"\x7fELF", "{label}: bad ELF magic");
    assert_eq!(img.elf[4], 2, "{label}: expected ELFCLASS64");
    assert_eq!(img.elf[5], 1, "{label}: expected little-endian ELF");
    let e_type = u16::from_le_bytes(img.elf[16..18].try_into().unwrap());
    let e_machine = u16::from_le_bytes(img.elf[18..20].try_into().unwrap());
    assert_eq!(e_type, 3, "{label}: expected ET_DYN");
    assert_eq!(e_machine, 183, "{label}: expected EM_AARCH64");

    // 2. Verify every instruction disassembles cleanly with llvm-objdump.
    verify_disasm_aarch64(label, &img.elf);

    // 3. Execute `wt_store_get_desc` inside A64Vm and validate all 13 StoreModuleDesc fields!
    assert_eq!(img.export_vaddrs.len(), 1);
    assert_eq!(img.export_vaddrs[0].0, "wt_store_get_desc");
    let get_desc_va = img.export_vaddrs[0].1;

    let mut vm = A64Vm::new(img);
    let desc_ptr = vm.alloc_seg(96);
    vm.x[0] = desc_ptr;
    vm.run_until_ret(get_desc_va, 10_000)
        .unwrap_or_else(|e| panic!("{label}: wt_store_get_desc failed in A64Vm: {e}"));

    let abi_version = vm.read_u32(desc_ptr).unwrap();
    let flags = vm.read_u32(desc_ptr + 4).unwrap();
    let ctx_total_bytes = vm.read_u64(desc_ptr + 8).unwrap();
    let code_start = vm.read_u64(desc_ptr + 16).unwrap();
    let code_end = vm.read_u64(desc_ptr + 24).unwrap();
    let safepoint_hdr = vm.read_u64(desc_ptr + 32).unwrap();
    let rodata_base = vm.read_u64(desc_ptr + 40).unwrap();
    let meta_ptr = vm.read_u64(desc_ptr + 48).unwrap();
    let meta_len = vm.read_u64(desc_ptr + 56).unwrap();
    let init_fn = vm.read_u64(desc_ptr + 64).unwrap();
    let def_fn_tbl = vm.read_u64(desc_ptr + 72).unwrap();
    let host_tramp_tbl = vm.read_u64(desc_ptr + 80).unwrap();
    let export_tramp_tbl = vm.read_u64(desc_ptr + 88).unwrap();

    let expected_abi = (if (flags & 1) != 0 {
        crate::x64::store_rt::STORE_ABI_VERSION
            | crate::x64::store_rt::STORE_HEADER_TABLE_BIT
            | crate::x64::store_rt::STORE_CALLEE_SAFEPOINT_BIT
    } else {
        crate::x64::store_rt::STORE_ABI_VERSION
    }) | if (flags & crate::x64::store_rt::STORE_FLAG_USES_CONTINUATIONS) != 0 {
        crate::x64::store_rt::STORE_CONT_SUPPORT_BIT
    } else {
        0
    };
    assert_eq!(abi_version, expected_abi);
    assert_eq!(rodata_base, img.rodata_vaddr);
    assert!(code_start >= img.text_vaddr && code_start <= code_end);
    assert_eq!(code_end, img.text_vaddr + img.text.len() as u64);
    assert!(init_fn >= img.text_vaddr && init_fn < code_end);
    assert_eq!(init_fn & 15, 0, "{label}: init_instance_fn 16B aligned");

    let meta_bytes = vm.read_bytes(meta_ptr, meta_len as usize).unwrap();
    let meta = crate::x64::store_rt::decode_store_metadata(meta_bytes)
        .unwrap_or_else(|e| panic!("{label}: decode_store_metadata failed: {e}"));
    assert_eq!(meta.abi_version, crate::x64::store_rt::STORE_ABI_VERSION);
    assert_eq!(meta.ctx_total_bytes, ctx_total_bytes);

    // Verify all rel32 table entries resolve inside `.text` on 16-byte boundaries.
    for i in 0..meta.n_defs as u64 {
        let rel = vm.read_u32(def_fn_tbl + i * 4).unwrap() as i32;
        let target = (def_fn_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= code_start && target < code_end && (target & 15) == 0,
            "{label}: bad def_fn[{i}] target 0x{target:x}"
        );
    }
    for i in 0..meta.host_tramp_sigs.len() as u64 {
        let rel = vm.read_u32(host_tramp_tbl + i * 4).unwrap() as i32;
        let target = (host_tramp_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= img.text_vaddr && target < code_start && (target & 15) == 0,
            "{label}: bad host_tramp[{i}] target 0x{target:x}"
        );
    }
    for i in 0..meta.export_tramp_sigs.len() as u64 {
        let rel = vm.read_u32(export_tramp_tbl + i * 4).unwrap() as i32;
        let target = (export_tramp_tbl as i64 + i64::from(rel)) as u64;
        assert!(
            target >= img.text_vaddr && target < code_start && (target & 15) == 0,
            "{label}: bad export_tramp[{i}] target 0x{target:x}"
        );
    }

    (meta, flags, code_start, code_end, safepoint_hdr, init_fn)
}

pub(super) fn elf_section_range(elf: &[u8], name: &[u8]) -> std::ops::Range<usize> {
    let u16_at = |at| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
    let u32_at = |at| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap()) as usize;
    let u64_at = |at| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize;
    let header = |i| u64_at(40) + i * u16_at(58);
    let strings = u64_at(header(u16_at(62)) + 24);
    let section = (0..u16_at(60))
        .map(header)
        .find(|&at| {
            elf[strings + u32_at(at)..]
                .strip_prefix(name)
                .is_some_and(|s| s.first() == Some(&0))
        })
        .unwrap();
    let start = u64_at(section + 24);
    start..start + u64_at(section + 32)
}

pub(super) fn elf_section_vaddr(elf: &[u8], name: &[u8]) -> u64 {
    let u16_at = |at| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
    let u32_at = |at| u32::from_le_bytes(elf[at..at + 4].try_into().unwrap()) as usize;
    let u64_at = |at| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize;
    let header = |i| u64_at(40) + i * u16_at(58);
    let strings = u64_at(header(u16_at(62)) + 24);
    let section = (0..u16_at(60))
        .map(header)
        .find(|&at| {
            elf[strings + u32_at(at)..]
                .strip_prefix(name)
                .is_some_and(|s| s.first() == Some(&0))
        })
        .unwrap();
    u64_at(section + 16) as u64
}

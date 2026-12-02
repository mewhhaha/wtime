//! Stage 1 unit tests: byte-level `asm.rs` encodings, `elf.rs` hash collisions,
//! `CtxLayout` 16 MiB cap, `CompileBudget` liveness contention, `verify_ir`/`verify_alloc`
//! soundness, `emit_parallel_moves`, ISA resolution, and Stage 1 admission acceptance/rejection.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use wtime_types::{FuncType, ValType};

use super::asm::{Asm, Cond, Gp, Mem, Xmm};
use super::elf::{ElfLayout, ExportDef};
use super::ir::{
    Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange, lower_wasm_to_ir,
    lower_wasm_to_ir_unopt,
};
use super::lower::{MoveLoc, TargetIsa, emit_parallel_moves};
use super::module::{
    CompileBudget, MAX_CTX_BYTES, MAX_LIVENESS_BYTES, X64ConstVal, X64Module, admit_x64_module,
    x64_validate_features, x64_validate_limits,
};
use super::regalloc::{Loc, allocate};
use super::{
    CtxLayout, X64CompileError, X64CompileOptions, compile_wasm_to_x64_so,
    parse_x64_target_cpu_syntax, resolve_x64_isa, verify_alloc, verify_ir,
};

// ---- Minimal Wasm binary encoder helpers (shared by tests_oracle & tests_abi_faults) ----

pub fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

pub fn leb_i32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}

pub fn leb_i64(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}

pub fn section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

pub fn enc_str(out: &mut Vec<u8>, s: &str) {
    leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

pub fn enc_body(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    leb_u32(&mut b, locals.len() as u32);
    for &(cnt, ty) in locals {
        leb_u32(&mut b, cnt);
        b.push(ty);
    }
    b.extend_from_slice(code);
    b.push(0x0b);
    let mut out = Vec::new();
    leb_u32(&mut out, b.len() as u32);
    out.extend_from_slice(&b);
    out
}

pub fn wasm_module(sections: &[Vec<u8>]) -> Vec<u8> {
    let mut w = b"\0asm\x01\0\0\0".to_vec();
    for s in sections {
        w.extend_from_slice(s);
    }
    w
}

pub fn type_sec(sigs: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, sigs.len() as u32);
    for &(params, results) in sigs {
        p.push(0x60);
        leb_u32(&mut p, params.len() as u32);
        p.extend_from_slice(params);
        leb_u32(&mut p, results.len() as u32);
        p.extend_from_slice(results);
    }
    section(1, &p)
}

pub fn func_sec(type_idxs: &[u32]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, type_idxs.len() as u32);
    for &t in type_idxs {
        leb_u32(&mut p, t);
    }
    section(3, &p)
}

pub fn export_sec(exports: &[(&str, u8, u32)]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, exports.len() as u32);
    for &(name, kind, idx) in exports {
        enc_str(&mut p, name);
        p.push(kind);
        leb_u32(&mut p, idx);
    }
    section(7, &p)
}

pub fn code_sec(bodies: &[Vec<u8>]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, bodies.len() as u32);
    for b in bodies {
        p.extend_from_slice(b);
    }
    section(10, &p)
}

pub(crate) fn spectre_mitigations_wasm() -> Vec<u8> {
    wasm_module(&[
        type_sec(&[(&[], &[0x7f]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 1]),
        section(4, &[2, 0x70, 1, 6, 6, 0x6f, 1, 7, 7]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 1), ("memory", 2, 0)]),
        section(9, &[1, 0, 0x41, 0, 0x0b, 5, 0, 0, 0, 0, 0]),
        code_sec(&[
            enc_body(&[], &[0x41, 7]),
            enc_body(
                &[],
                &[
                    0x20, 0, 0x41, 42, 0x36, 2, 8, // store 42 at arg + 8
                    0x02, 0x40, 0x02, 0x40, // nested blocks
                    0x20, 0, 0x0e, 2, 0, 1, 1, // br_table inner, outer, default outer
                    0x0b, 0x20, 0, 0x28, 2, 0, 0x0f, // inner: return mem[arg]
                    0x0b, // outer: read memory, test externref for null and call through table 0
                    0x20, 0, 0x28, 2, 0, 0x20, 0, 0x25, 1, 0xd1, 0x6a, 0x20, 0, 0x11, 0, 0, 0x6a,
                ],
            ),
        ]),
    ])
}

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
        if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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

pub(crate) fn spectre_bulk_and_scrub_wasm() -> Vec<u8> {
    let mut run_body = Vec::new();
    let push_i32 = |out: &mut Vec<u8>, v: i32| {
        out.push(0x41);
        leb_i32(out, v);
    };
    let push_i64 = |out: &mut Vec<u8>, v: i64| {
        out.push(0x42);
        leb_i64(out, v);
    };
    // mode == 0: exercise bulk mem/table helpers, extra memory, and mutable global, return 337.
    run_body.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]); // if (mode == 0)
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 0x5a);
    push_i32(&mut run_body, 16);
    run_body.extend_from_slice(&[0xfc, 11, 0]); // memory.fill 0
    push_i32(&mut run_body, 8);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 16);
    run_body.extend_from_slice(&[0xfc, 10, 0, 0]); // memory.copy 0 <- 0 (overlap bwd)
    push_i32(&mut run_body, 32);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 16);
    run_body.extend_from_slice(&[0xfc, 10, 0, 0]); // memory.copy 0 <- 0 (fwd)
    push_i32(&mut run_body, 64);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 4);
    run_body.extend_from_slice(&[0xfc, 8, 0, 0]); // memory.init seg=0 mem=0
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 0x7c);
    push_i32(&mut run_body, 16);
    run_body.extend_from_slice(&[0xfc, 11, 1]); // memory.fill 1
    push_i32(&mut run_body, 80);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 8);
    run_body.extend_from_slice(&[0xfc, 10, 0, 1]); // memory.copy 0 <- 1
    run_body.extend_from_slice(&[0xd2, 0, 0x41, 2, 0xfc, 15, 0, 0x1a]); // table.grow 0 +2
    run_body.extend_from_slice(&[0x41, 0, 0x41, 0, 0x41, 2, 0xfc, 12, 0, 0]); // table.init 0 0
    run_body.extend_from_slice(&[0x41, 1, 0x41, 0, 0x41, 2, 0xfc, 14, 0, 0]); // table.copy 0 0
    run_body.extend_from_slice(&[0x41, 4, 0xd2, 1, 0x41, 2, 0xfc, 17, 0]); // table.fill 0
    push_i64(&mut run_body, 0x1122_3344_5566_7788u64 as i64);
    run_body.extend_from_slice(&[0x24, 0]); // global.set 0
    push_i32(&mut run_body, 8);
    run_body.extend_from_slice(&[0x2d, 0, 0]); // i32.load8_u mem0[8] == 0x5a (90)
    push_i32(&mut run_body, 64);
    run_body.extend_from_slice(&[0x2d, 0, 0, 0x6a]); // + mem0[64] == 'A' (65)
    push_i32(&mut run_body, 80);
    run_body.extend_from_slice(&[0x2d, 0, 0, 0x6a]); // + mem0[80] == 0x7c (124)
    run_body.extend_from_slice(&[0x41, 2, 0x11, 0, 0, 0x6a]); // + call_indirect(2) == 29
    run_body.extend_from_slice(&[0x41, 5, 0x11, 0, 0, 0x6a]); // + call_indirect(5) == 29
    run_body.extend_from_slice(&[0x0f, 0x0b]); // return; end

    // mode == 1: valid len == 0 at end of memory 0 -> 99.
    run_body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 65536);
    push_i32(&mut run_body, 65536);
    push_i32(&mut run_body, 0);
    run_body.extend_from_slice(&[0xfc, 10, 0, 0]);
    push_i32(&mut run_body, 65536);
    push_i32(&mut run_body, 1);
    push_i32(&mut run_body, 0);
    run_body.extend_from_slice(&[0xfc, 11, 0]);
    push_i32(&mut run_body, 99);
    run_body.extend_from_slice(&[0x0f, 0x0b]);

    // mode == 2: OOB memory.copy -> TRAP_OOB
    run_body.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 65530);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 10);
    run_body.extend_from_slice(&[0xfc, 10, 0, 0, 0x0b]);

    // mode == 3: OOB memory.fill -> TRAP_OOB
    run_body.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 65530);
    push_i32(&mut run_body, 1);
    push_i32(&mut run_body, 10);
    run_body.extend_from_slice(&[0xfc, 11, 0, 0x0b]);

    // mode == 4: OOB table.copy -> TRAP_TABLE_OOB
    run_body.extend_from_slice(&[0x20, 0, 0x41, 4, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 5);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 4);
    run_body.extend_from_slice(&[0xfc, 14, 0, 0, 0x0b]);

    // mode == 5: OOB memory.init -> TRAP_OOB
    run_body.extend_from_slice(&[0x20, 0, 0x41, 5, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 2);
    push_i32(&mut run_body, 4);
    run_body.extend_from_slice(&[0xfc, 8, 0, 0, 0x0b]);

    // mode == 6: OOB table.init -> TRAP_TABLE_OOB
    run_body.extend_from_slice(&[0x20, 0, 0x41, 6, 0x46, 0x04, 0x40]);
    push_i32(&mut run_body, 0);
    push_i32(&mut run_body, 1);
    push_i32(&mut run_body, 4);
    run_body.extend_from_slice(&[0xfc, 12, 0, 0, 0x0b]);

    run_body.extend_from_slice(&[0x41, 0]);

    wasm_module(&[
        type_sec(&[(&[], &[0x7f]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 1]),
        section(4, &[1, 0x70, 1, 4, 8]),
        section(5, &[2, 1, 1, 2, 1, 1, 2]),
        section(6, &[1, 0x7e, 1, 0x42, 0, 0x0b]),
        export_sec(&[("run", 0, 2), ("memory", 2, 0)]),
        section(9, &[1, 1, 0x00, 2, 0, 1]),
        section(12, &[1]),
        code_sec(&[
            enc_body(&[], &[0x41, 13]),
            enc_body(&[], &[0x41, 29]),
            enc_body(&[], &run_body),
        ]),
        section(11, &[1, 1, 4, b'A', b'B', b'C', b'D']),
    ])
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
        let mc = super::runtime::emit_helper_mem_copy(false, false, spectre).unwrap();
        let mf = super::runtime::emit_helper_mem_fill(false, false, spectre).unwrap();
        assert_eq!(has_lfence(&mc.code), spectre);
        assert_eq!(has_lfence(&mf.code), spectre);
    }

    // Check full module helpers + blot_aot_drop scrub codegen + native Linux x86_64 execution.
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(validated.decoded()).unwrap();
    for spectre in [false, true] {
        let layout = CtxLayout::compute(&module, Vec::new())
            .unwrap()
            .with_spectre_mitigations(spectre);
        let ro = super::RodataConsts::default();
        let tables = super::runtime::RuntimeTables::default();
        let helpers = super::runtime::emit_all_helpers(
            &module,
            &layout,
            &ro,
            &tables,
            super::runtime::RuntimeTestHooks::default(),
        )
        .unwrap();
        for id in [
            super::HELPER_MEM_COPY,
            super::HELPER_MEM_FILL,
            super::HELPER_EXTRA_MEM_COPY,
            super::HELPER_EXTRA_MEM_FILL,
            super::HELPER_MEM_INIT,
            super::HELPER_TABLE_INIT,
            super::HELPER_TABLE_COPY,
            super::HELPER_TABLE_GROW,
            super::HELPER_TABLE_FILL,
        ] {
            assert_eq!(
                has_lfence(&helpers[id as usize].code),
                spectre,
                "helper {id} lfence mismatch for spectre={spectre}"
            );
        }
        let exports = super::runtime::emit_all_exports(
            &module,
            &layout,
            &ro,
            &tables,
            TargetIsa::default(),
            super::runtime::RuntimeTestHooks::default(),
        )
        .unwrap();
        // EXPORT_NAMES[5] == "blot_aot_drop", EXPORT_NAMES[4] == "blot_aot_new"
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
        if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
    let elf = super::elf::ElfExecLayout::plan(0)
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
        uses_threads: false,
        type_canon: Vec::new(),
        gc_canon_types: Vec::new(),
        type_kinds: Vec::new(),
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
        target: super::module::X64Target::BlotCdylib,
        standalone_start: None,
        standalone_goose_reserve: None,
    };

    // Exact boundary: CTX_HEADER_BYTES header + remaining 16-byte V128 globals = exactly 16 MiB.
    let max_v128 = (MAX_CTX_BYTES - super::CTX_HEADER_BYTES) / 16;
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
    let n_fill = super::module::MAX_CONCURRENT_LIVENESS_BYTES / MAX_LIVENESS_BYTES;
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

// ---- 6. `verify_ir` and `verify_alloc` negative & real-module tests (§4.3.1) ----

#[test]
fn verifiers_catch_invalid_ir_and_alloc() {
    let empty_mod = X64Module {
        imports: Vec::new(),
        func_type_idx: vec![0],
        func_canon_sig: vec![0],
        module_types: vec![FuncType {
            params: vec![ValType::I32],
            results: vec![ValType::I32],
        }],
        globals: Vec::new(),
        global_inits: Vec::new(),
        global_consts: Vec::new(),
        pinned_global: None,
        pinned_global_2: None,
        exported_globals: Vec::new(),
        exported_funcs: Vec::new(),
        ci_index: Default::default(),
        ci_sigs: Vec::new(),
        uses_dyn_ci: false,
        uses_call_ref: false,
        table_lens: Vec::new(),
        table_is64: Vec::new(),
        mut_extern_tables: Default::default(),
        dyn_tables: Default::default(),
        memory: None,
        memory64: false,
        memory_shared: false,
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
        uses_threads: false,
        type_canon: Vec::new(),
        gc_canon_types: Vec::new(),
        type_kinds: Vec::new(),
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
        target: super::module::X64Target::BlotCdylib,
        standalone_start: None,
        standalone_goose_reserve: None,
    };

    // Valid simple IR: bb0(v0: I32) -> v1 = v0 + v0 -> Return(v1).
    let good_ir = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![Inst {
                res: Some(Val(1)),
                op: Op::I32Bin(IntBinOp::Add, Val(0), Val(0)),
            }],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    verify_ir(&good_ir, &empty_mod).unwrap();
    let good_alloc = allocate(&good_ir).unwrap();
    verify_alloc(&good_ir, &good_alloc).unwrap();

    // Negative 1: Type mismatch (I64 op on I32 value).
    let mut bad_ty = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![Inst {
                res: Some(Val(1)),
                op: Op::I64Eqz(Val(0)),
            }],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    assert!(verify_ir(&bad_ty, &empty_mod).is_err());

    // Negative 2: Use-before-def in same block.
    bad_ty.blocks[0].insts = vec![Inst {
        res: Some(Val(1)),
        op: Op::I32Eqz(Val(1)),
    }];
    assert!(verify_ir(&bad_ty, &empty_mod).is_err());

    // Negative 3: Non-dominating cross-block use (bb0 branches to bb1/bb2; bb2 uses val defined in bb1).
    let bad_dom = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32],
        blocks: vec![
            Block {
                params: vec![Val(0)],
                insts: vec![],
                term: Term::BranchIf {
                    cond: Val(0),
                    then_bb: BlockId(1),
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(2),
                    else_args: ValRange::EMPTY,
                },
                is_loop_header: false,
                preds: 0,
            },
            Block {
                params: vec![],
                insts: vec![Inst {
                    res: Some(Val(1)),
                    op: Op::ConstI32(7),
                }],
                term: Term::Return {
                    vals: ValRange { start: 0, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange { start: 0, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
        ],
        val_pool: vec![Val(1)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    assert!(verify_ir(&bad_dom, &empty_mod).is_err());

    // Negative 4: verify_alloc catches two simultaneously live values sharing one GP register,
    // and catches non-allocatable scratch register assignment.
    let two_live_ir = IrFunc {
        func_index: 0,
        params: vec![Val(0)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32, Ty::I32, Ty::I32],
        blocks: vec![Block {
            params: vec![Val(0)],
            insts: vec![
                Inst {
                    res: Some(Val(1)),
                    op: Op::ConstI32(10),
                },
                Inst {
                    res: Some(Val(2)),
                    op: Op::I32Bin(IntBinOp::Add, Val(0), Val(1)),
                },
            ],
            term: Term::Return {
                vals: ValRange { start: 0, len: 1 },
            },
            is_loop_header: false,
            preds: 0,
        }],
        val_pool: vec![Val(2)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    verify_ir(&two_live_ir, &empty_mod).unwrap();
    let mut bad_alloc = allocate(&two_live_ir).unwrap();
    verify_alloc(&two_live_ir, &bad_alloc).unwrap();
    bad_alloc.locs[0] = Loc::Gp(Gp::Rax);
    bad_alloc.locs[1] = Loc::Gp(Gp::Rax);
    assert!(verify_alloc(&two_live_ir, &bad_alloc).is_err());
    bad_alloc.locs[1] = Loc::Gp(Gp::R11); // non-allocatable scratch!
    assert!(verify_alloc(&two_live_ir, &bad_alloc).is_err());
}

// ---- 7. ISA profile syntax & resolution tests (§2.1 / §4.2) ----

#[test]
fn isa_profile_syntax_matches_pen_contract() {
    assert_eq!(parse_x64_target_cpu_syntax("native").unwrap(), None);
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v2").unwrap(),
        Some("x64-v2")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("generic").unwrap(),
        Some("x64-v2")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v3").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("x86-64-v4").unwrap(),
        Some("x64-v4")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("znver4").unwrap(),
        Some("x64-v4")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("znver3").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("haswell").unwrap(),
        Some("x64-v3")
    );
    assert_eq!(
        parse_x64_target_cpu_syntax("graniterapids").unwrap(),
        Some("x64-v4")
    );
    assert!(parse_x64_target_cpu_syntax("znver").is_err());
    assert!(parse_x64_target_cpu_syntax("znver4a").is_err());
    assert!(parse_x64_target_cpu_syntax("pentium4").is_err());
    assert!(parse_x64_target_cpu_syntax("").is_err());
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        let (tag, isa) = resolve_x64_isa("x86-64-v2").unwrap();
        assert_eq!(tag, "x64-v2");
        assert!(!isa.has_abm_bmi1);
        assert!(!isa.has_bmi2);
        let (tag3, isa3) = resolve_x64_isa("znver3").unwrap();
        assert_eq!(tag3, "x64-v3");
        assert!(isa3.has_abm_bmi1);
        assert!(isa3.has_bmi2);
        assert!(isa3.has_avx2);
        assert!(!isa3.has_avx512);
        let (tag4, isa4) = resolve_x64_isa("znver4").unwrap();
        assert_eq!(tag4, "x64-v4");
        assert!(isa4.has_abm_bmi1);
        assert!(isa4.has_bmi2);
        assert!(isa4.has_avx2);
        assert!(isa4.has_avx512);
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        assert!(resolve_x64_isa("x86-64-v2").is_err());
        assert!(resolve_x64_isa("znver4").is_err());
    }
}

// ---- 8. Admission acceptance vs rejection suite (§4.3.3) ----

fn compile_admit_only(wasm: &[u8]) -> Result<Vec<u8>, X64CompileError> {
    compile_wasm_to_x64_so(
        wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            jobs: 1,
            deadline: None,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
}

#[test]
fn admission_accepts_stage1_features_and_rejects_disallowed_ones() {
    // 1. Accepted: single-value blocks (-1..-5 | -17), default-null funcref & externref tables,
    //    `blot:memory` export, equivalent plain final Func types in call_indirect, imported start.
    let mut imp_p = vec![1]; // 1 import: env::init () -> ()
    enc_str(&mut imp_p, "env");
    enc_str(&mut imp_p, "init");
    imp_p.push(0x00); // func
    leb_u32(&mut imp_p, 0);
    // Table 0: funcref 2; Table 1: externref min=2 max=2
    let tbl_p = vec![2, 0x70, 0x00, 2, 0x6f, 0x01, 2, 2];
    let mem_p = vec![1, 0x01, 1, 2];
    // Elem: active table 0 offset 0 -> func 1
    let elem_p = vec![1, 0x00, 0x41, 0x00, 0x0b, 1, 1];
    // Body of func 1 (type 1: (i32)->(i32)): exercises blocks -1,-2,-3,-4,-5,-17 and call_indirect with equivalent type 2!
    let mut b1 = Vec::new();
    // block (result i32) i32.const 1 end drop
    b1.extend_from_slice(&[0x02, 0x7f, 0x41, 1, 0x0b, 0x1a]);
    // block (result i64) i64.const 1 end drop
    b1.extend_from_slice(&[0x02, 0x7e, 0x42, 1, 0x0b, 0x1a]);
    // block (result f32) f32.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7d, 0x43, 0, 0, 0, 0, 0x0b, 0x1a]);
    // block (result f64) f64.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7c, 0x44, 0, 0, 0, 0, 0, 0, 0, 0, 0x0b, 0x1a]);
    // block (result v128) v128.const 0 end drop
    b1.extend_from_slice(&[0x02, 0x7b, 0xfd, 0x0c]);
    b1.extend_from_slice(&[0u8; 16]);
    b1.extend_from_slice(&[0x0b, 0x1a]);
    // block (result externref) ref.null extern end drop
    b1.extend_from_slice(&[0x02, 0x6f, 0xd0, 0x6f, 0x0b, 0x1a]);
    // call_indirect type 2 (structurally identical to type 1!)
    b1.extend_from_slice(&[0x20, 0, 0x41, 0, 0x11, 2, 0]);
    let accepted = wasm_module(&[
        type_sec(&[(&[], &[]), (&[0x7f], &[0x7f]), (&[0x7f], &[0x7f])]),
        section(2, &imp_p),
        func_sec(&[1]),
        section(4, &tbl_p),
        section(5, &mem_p),
        export_sec(&[("blot:memory", 2, 0), ("run", 0, 1)]),
        section(8, &[0]), // start = imported func 0!
        section(9, &elem_p),
        code_sec(&[enc_body(&[], &b1)]),
    ]);
    assert!(
        compile_admit_only(&accepted).is_ok(),
        "Stage 1 accepted module must compile cleanly"
    );

    // 2. Rejected: funcref block type (-16 / 0x70) in LIVE code AND in DEAD (unreachable) code.
    // 2-3. Admitted: funcref blocks and `ref.null func` (0xd0 0x70) in live and dead code.
    let dead_funcref_block = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0x02, 0x70, 0x00, 0x0b, 0x1a])]), // unreachable; block funcref; unreachable; end; drop
    ]);
    assert!(compile_admit_only(&dead_funcref_block).is_ok());
    let live_funcref_block = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x02, 0x70, 0xd0, 0x70, 0x0b, 0x1a])]),
    ]);
    assert!(compile_admit_only(&live_funcref_block).is_ok());

    let dead_ref_null_func = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xd0, 0x70, 0x1a])]),
    ]);
    assert!(compile_admit_only(&dead_ref_null_func).is_ok());

    // 4. Admitted: Wasm 3.0 `function-references` (explicit table initializer `0x40 0x00`,
    //    `call_ref`) and `table64` (`0x04` / `0x05` limits).
    let explicit_tbl_init = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        // table with 0x40 0x00 initializer: (table 1 funcref (ref.null func))
        section(4, &[1, 0x40, 0x00, 0x70, 0x00, 1, 0xd0, 0x70, 0x0b]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    assert!(compile_admit_only(&explicit_tbl_init).is_ok());
    let tbl64_and_call_ref = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(4, &[1, 0x40, 0x00, 0x64, 0x00, 0x05, 2, 4, 0xd2, 0, 0x0b]),
        section(9, &[1, 0x03, 0x00, 1, 0]),
        code_sec(&[enc_body(
            &[],
            &[0x20, 0, 0x42, 0, 0x25, 0, 0x14, 0], // (call_ref 0 (local.get 0) (table.get 0 (i64.const 0)))
        )]),
    ]);
    assert!(compile_admit_only(&tbl64_and_call_ref).is_ok());

    // 5. Admitted on x64, rejected on aarch64: Wasm GC non-final `(sub (func))` (`0x50 0x00 0x60 0x00 0x00`).
    let gc_sub_func = wasm_module(&[
        section(1, &[1, 0x50, 0x00, 0x60, 0x00, 0x00]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    assert!(compile_admit_only(&gc_sub_func).is_ok());
    assert!(matches!(
        crate::aarch64::compile_wasm_to_aarch64(
            &gc_sub_func,
            &crate::aarch64::A64CompileOptions::default()
        ),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 6. Rejected: exported table.
    let exp_tbl = wasm_module(&[section(4, &[1, 0x70, 0x00, 1]), export_sec(&[("t", 1, 0)])]);
    assert!(matches!(
        compile_admit_only(&exp_tbl),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 7. Admitted: growable externref table (min != max) backed by dynamic table descriptor.
    let unb_ext = wasm_module(&[section(4, &[1, 0x6f, 0x00, 4])]);
    assert!(compile_admit_only(&unb_ext).is_ok());

    // 8. Admitted: passive data segment.
    let passive_data = wasm_module(&[
        section(5, &[1, 0x00, 1]),
        section(12, &[1]),
        section(11, &[1, 0x01, 2, 0xaa, 0xbb]),
    ]);
    assert!(compile_admit_only(&passive_data).is_ok());

    // 9. Admitted: full 128-bit Wasm SIMD (e.g. i32x4.add = 0xfd 0xae 0x01) and memory64!
    let simd_mod = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xfd, 0xae, 0x01, 0x1a])]),
    ]);
    assert!(compile_admit_only(&simd_mod).is_ok());

    let mem64 = wasm_module(&[section(5, &[1, 0x04, 1])]);
    assert!(compile_admit_only(&mem64).is_ok());

    // 10. Admitted: relaxed SIMD (0xfd 0x80 0x02 = i8x16.relaxed_swizzle) and tail_call (0x12).
    let relaxed_simd = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x00, 0xfd, 0x80, 0x02, 0x1a])]),
    ]);
    assert!(compile_admit_only(&relaxed_simd).is_ok());

    let tail_call_mod = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        code_sec(&[enc_body(&[], &[0x12, 0])]),
    ]);
    assert!(compile_admit_only(&tail_call_mod).is_ok());

    // 11. Admitted on x64: multi-memory (`multi-memory`) and shared memory (`threads`, rejected on aarch64).
    let multi_mem = wasm_module(&[section(5, &[2, 0x00, 1, 0x00, 1])]);
    assert!(compile_admit_only(&multi_mem).is_ok());
    let shared_mem = wasm_module(&[section(5, &[1, 0x03, 1, 2])]);
    assert!(compile_admit_only(&shared_mem).is_ok());
    assert!(matches!(
        crate::aarch64::compile_wasm_to_aarch64(
            &shared_mem,
            &crate::aarch64::A64CompileOptions::default()
        ),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 12. Rejected: Blot import with unsupported signature (e.g. (i32, i32) -> (i32)).
    let mut bad_imp = vec![1];
    enc_str(&mut bad_imp, "blot:host/1");
    enc_str(&mut bad_imp, "bad");
    bad_imp.push(0x00);
    leb_u32(&mut bad_imp, 0);
    let bad_imp_mod = wasm_module(&[type_sec(&[(&[0x7f, 0x7f], &[0x7f])]), section(2, &bad_imp)]);
    assert!(matches!(
        compile_admit_only(&bad_imp_mod),
        Err(X64CompileError::AdmissionRejected(_))
    ));

    // 13. Rejected: malformed Wasm -> Failed (NOT AdmissionRejected, so CLI exits 1 not 4!).
    assert!(matches!(
        compile_admit_only(b"not-wasm"),
        Err(X64CompileError::Failed(_))
    ));

    // 14. Synthetic `DecodedModule` defense-in-depth admission rejections (§4.3.3):
    //     descriptor types, ImportKind::ExactFunc, MAX_TOTAL_SIG_ARITY expansion,
    //     > MAX_EXPORTS, malformed `start` signature, MAX_AGGREGATE_BR_TABLE_ENTRIES,
    //     and MAX_BLOCKS_PER_FN.
    let base_empty = || {
        wtime_validate::validate(
            &wasm_module(&[]),
            &x64_validate_features(),
            &x64_validate_limits(),
        )
        .unwrap()
        .decoded()
        .clone()
    };

    // (a) Descriptor type (`st.descriptor.is_some()` / `st.describes.is_some()`).
    let mut dm_desc = base_empty();
    dm_desc.type_groups.push(wtime_types::TypeGroup {
        explicit: false,
        types: vec![wtime_types::SubType {
            final_: true,
            supertype: None,
            descriptor: Some(wtime_types::TypeIdx(0)),
            describes: None,
            composite: wtime_types::CompositeType::Func(FuncType {
                params: vec![],
                results: vec![],
            }),
        }],
    });
    assert!(
        admit_x64_module(&dm_desc).is_err(),
        "descriptor type must be rejected"
    );

    // (b) `ImportKind::ExactFunc`.
    let mut dm_exact = base_empty();
    dm_exact.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_exact.imports.push(wtime_validate::Import {
        module: "env".into(),
        name: "exact".into(),
        kind: wtime_validate::ImportKind::ExactFunc(wtime_types::TypeIdx(0)),
    });
    assert!(
        admit_x64_module(&dm_exact).is_err(),
        "ImportKind::ExactFunc must be rejected"
    );

    // (c) `MAX_TOTAL_SIG_ARITY` via wide-result signature expansion across call sites.
    let mut dm_arity = base_empty();
    dm_arity.types.push(FuncType {
        params: vec![],
        results: vec![ValType::I32; 1000],
    });
    dm_arity.functions.push(wtime_types::TypeIdx(0));
    dm_arity.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![
            wtime_validate::Instruction {
                opcode: 0x10,
                immediate: wtime_validate::Immediate::Index(0)
            };
            1005
        ],
        offsets: vec![0; 1005],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    assert!(
        admit_x64_module(&dm_arity).is_err(),
        "MAX_TOTAL_SIG_ARITY expansion must be rejected"
    );

    // (d) Export count > MAX_EXPORTS.
    let mut dm_exps = base_empty();
    dm_exps.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_exps.functions.push(wtime_types::TypeIdx(0));
    dm_exps.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![],
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    dm_exps.exports = (0..=super::module::MAX_EXPORTS)
        .map(|i| wtime_validate::Export {
            name: format!("e{i}"),
            kind: wtime_validate::ExternalKind::Func,
            index: 0,
        })
        .collect();
    assert!(
        admit_x64_module(&dm_exps).is_err(),
        "> MAX_EXPORTS must be rejected"
    );

    // (e) Malformed `start` function signature (`(i32)->()` instead of `()->()`).
    let mut dm_start = base_empty();
    dm_start.types.push(FuncType {
        params: vec![ValType::I32],
        results: vec![],
    });
    dm_start.functions.push(wtime_types::TypeIdx(0));
    dm_start.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![],
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    dm_start.start = Some(wtime_types::FuncIdx(0));
    assert!(
        admit_x64_module(&dm_start).is_err(),
        "malformed start signature must be rejected"
    );

    // (f) Aggregate `br_table` entries > MAX_AGGREGATE_BR_TABLE_ENTRIES.
    let mut dm_brt = base_empty();
    dm_brt.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_brt.functions.push(wtime_types::TypeIdx(0));
    let big_targets: Box<[u32]> = vec![0u32; 1_000_000].into_boxed_slice();
    dm_brt.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: vec![
            wtime_validate::Instruction {
                opcode: 0x0e,
                immediate: wtime_validate::Immediate::BrTable(big_targets, 0),
            };
            5
        ],
        offsets: vec![0; 5],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    assert!(
        admit_x64_module(&dm_brt).is_err(),
        "MAX_AGGREGATE_BR_TABLE_ENTRIES overflow must be rejected"
    );

    // (g) `MAX_BLOCKS_PER_FN` cap enforced by IR lowering.
    let mut dm_blks = base_empty();
    dm_blks.types.push(FuncType {
        params: vec![],
        results: vec![],
    });
    dm_blks.functions.push(wtime_types::TypeIdx(0));
    let n_blocks = super::module::MAX_BLOCKS_PER_FN + 2;
    let mut insns = Vec::with_capacity(n_blocks * 2 + 1);
    for _ in 0..n_blocks {
        insns.push(wtime_validate::Instruction {
            opcode: 0x02,
            immediate: wtime_validate::Immediate::Block(-64),
        });
        insns.push(wtime_validate::Instruction {
            opcode: 0x0b,
            immediate: wtime_validate::Immediate::None,
        });
    }
    insns.push(wtime_validate::Instruction {
        opcode: 0x0b,
        immediate: wtime_validate::Immediate::None,
    });
    dm_blks.code.push(wtime_validate::FunctionBody {
        locals: vec![],
        instructions: insns,
        offsets: vec![],
        span: wtime_types::Span { start: 0, end: 0 },
    });
    let mod_blks = admit_x64_module(&dm_blks).unwrap();
    assert!(
        lower_wasm_to_ir(&dm_blks, &mod_blks, 0).is_err(),
        "MAX_BLOCKS_PER_FN overflow must be rejected"
    );
}

#[test]
#[ignore = "requires external gdev game.wasm"]
fn verify_ir_and_alloc_pass_on_unopt_and_opt_for_gdev_if_present() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../gdev/.pen/runtime/game.wasm");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let validated =
        wtime_validate::validate(&bytes, &x64_validate_features(), &x64_validate_limits())
            .expect("gdev game.wasm should validate under Stage 1 features");
    let decoded = validated.decoded();
    let module = admit_x64_module(decoded).expect("gdev game.wasm should pass Stage 1 admission");
    // Verify a deterministic sample of >600 real gdev functions in BOTH raw unopt AND full Stage 2 opt
    // (including inlining, effect analysis, LICM, GVN/BCE, diamond if-conversion, and Step 8a/8b elision)!
    let mut stage2_irs: Vec<IrFunc> = (0..decoded.code.len())
        .map(|bi| lower_wasm_to_ir(decoded, &module, module.imports.len() + bi).unwrap())
        .collect();
    super::opt::inline_small_helpers(&mut stage2_irs, &module, None).unwrap();
    let effects = super::opt::compute_module_effects(&stage2_irs, &module, None).unwrap();
    for bi in (0..decoded.code.len()).step_by(8) {
        let fi = module.imports.len() + bi;
        let ir_u = lower_wasm_to_ir_unopt(decoded, &module, fi).unwrap();
        verify_ir(&ir_u, &module).unwrap();
        let alloc_u = allocate(&ir_u).unwrap();
        verify_alloc(&ir_u, &alloc_u).unwrap();

        super::opt::optimize_func_stage2(&mut stage2_irs[bi], &module, &effects, None).unwrap();
        verify_ir(&stage2_irs[bi], &module).unwrap();
        let alloc_o = allocate(&stage2_irs[bi]).unwrap();
        verify_alloc(&stage2_irs[bi], &alloc_o).unwrap();
    }
    // Full parallel build determinism check: `--jobs 1` vs `--jobs 8` MUST emit byte-identical `.so`!
    let so_j1 = compile_wasm_to_x64_so(
        &bytes,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 1,
            deadline: None,
            opt: true,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    let so_j8 = compile_wasm_to_x64_so(
        &bytes,
        &X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 8,
            deadline: None,
            opt: true,
            verify: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        so_j1, so_j8,
        "x64 parallel compilation must produce 100% deterministic ELF bytes"
    );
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
        let (m, sh, add) = super::lower::magic_u(32, u64::from(d));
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
        let (m, sh, add) = super::lower::magic_u(64, d);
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
        let (m, sh, add_sub) = super::lower::magic_s(32, i64::from(d));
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
        let (m, sh, add_sub) = super::lower::magic_s(64, d);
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

#[test]
fn stage2_opt_inlining_licm_wrap_bce_diamond_and_stack_trap_elision() {
    use super::opt;

    // Module 1 (bounded 1-page memory):
    //   g0 = mut i32 (10, pinned), g1 = mut i32 (20, read-only inside licm_fn)
    //   f0: small_leaf(x) = x * 3 + 7 (internal, pure, inlined into f2, elided stack + !fn_can_trap)
    //   f1: medium_pure(x) = >144 pure adds/xors (internal, NOT inlined due to >144 insts, still elided stack + !fn_can_trap!)
    //   f2: entry_caller(x) = calls f0(x) + f1(x) + diamond if(x > 5){x+1}else{x-1} (exported -> retains stack check + elided_callee_stack_bytes > 0!)
    //   f3: rec_fn(x) = if x <= 0 { 0 } else { rec_fn(x-1) + 1 } (recursive -> MUST retain stack check!)
    //   f4: tbl_fn(x) = x + 2 (in call_indirect table -> MUST retain stack check!)
    //   f5: licm_fn(n) = loop reading g1 (pure -> hoisted!) and conditionally loading mem[n] + dividing by n (trapping -> NEVER hoisted!)
    //   f6: wrap_bce(p) = load(p) + load(p + 8) -> in 1-page memory, p + 8 MUST fold to (p, offset=8)!
    let mut glob_p = vec![2];
    glob_p.extend_from_slice(&[0x7f, 1, 0x41, 10, 0x0b]); // g0
    glob_p.extend_from_slice(&[0x7f, 1, 0x41, 20, 0x0b]); // g1

    let b0 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 7, 0x6a]; // small_leaf
    let mut b1 = vec![0x20, 0];
    for k in 1..=160i32 {
        // Alternate add & xor so local folding doesn't collapse below the single-caller 144-inst cap.
        b1.push(0x41);
        leb_i32(&mut b1, k);
        b1.push(if k % 2 == 0 { 0x6a } else { 0x73 });
    }
    // f2: call f0(x) + call f1(x) + if(x >s 5){x+1}else{x-1} + write g0 so g0 is pinned, write g1 in f2 only
    let b2 = vec![
        0x23, 0, 0x20, 0, 0x6a, 0x24, 0, // g0 += x (makes g0 hottest -> pinned!)
        0x20, 0, 0x24, 1, // g1 = x (makes g1 mutable/unfolded!)
        0x20, 0, 0x10, 0, // call f0
        0x20, 0, 0x10, 1, // call f1
        0x6a, 0x20, 0, 0x41, 5, 0x4a, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6a, 0x05, 0x20, 0, 0x41, 1,
        0x6b, 0x0b, 0x6a, 0x20, 0, 0x10, 3, 0x6a, // call rec_fn
        0x20, 0, 0x41, 0, 0x11, 0, 0, 0x6a, // call_indirect tbl_fn
    ];
    let b3 = vec![
        0x20, 0, 0x41, 0, 0x4c, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x10, 3, 0x41,
        1, 0x6a, 0x0b,
    ];
    let b4 = vec![0x20, 0, 0x41, 2, 0x6a];
    // f5(n): local i=0, sum=0; loop { br_if(i >=u n); sum += global.get g1 + memory.size; if (i > 0) { sum += load(n) + (100 / n); } i += 1; br loop; }
    let b5 = vec![
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 2, 0x23, 1, 0x3f, 0, 0x6a,
        0x6a, 0x21, 2, // sum += g1 + mem.size
        0x20, 1, 0x41, 0, 0x4a, 0x04, 0x40, 0x20, 2, 0x20, 0, 0x28, 2, 0, 0x41, 100, 0x20, 0, 0x6d,
        0x6a, 0x6a, 0x21, 2, 0x0b, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];
    // f6(p): load(p) + load(p + 8)
    let b6 = vec![
        0x20, 0, 0x28, 2, 0, 0x20, 0, 0x41, 8, 0x6a, 0x28, 2, 0, 0x6a,
    ];

    let build_mod = |mem_sec: &[u8]| {
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0, 0, 0, 0, 0]),
            section(4, &[1, 0x70, 0x00, 1]), // funcref table len=1
            section(5, mem_sec),
            section(6, &glob_p),
            export_sec(&[
                ("entry_caller", 0, 2),
                ("licm_fn", 0, 5),
                ("wrap_bce", 0, 6),
            ]),
            section(9, &[1, 0x00, 0x41, 0, 0x0b, 1, 4]), // table[0] = f4
            code_sec(&[
                enc_body(&[], &b0),
                enc_body(&[], &b1),
                enc_body(&[], &b2),
                enc_body(&[], &b3),
                enc_body(&[], &b4),
                enc_body(&[(2, 0x7f)], &b5),
                enc_body(&[], &b6),
            ]),
        ])
    };

    // Bounded growable 4-page memory (`min=1, max=4` -> 256 KiB < 4 GiB, non-fixed so MemSize is NOT const-folded):
    let wasm_1p = build_mod(&[1, 0x01, 1, 4]);
    let val = wtime_validate::validate(&wasm_1p, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }
    let allocs: Vec<_> = irs.iter().map(|ir| allocate(ir).unwrap()).collect();
    for (ir, al) in irs.iter().zip(&allocs) {
        verify_alloc(ir, al).unwrap();
    }
    let fn_can_trap = opt::run_stack_and_trap_elision(&mut irs, &allocs, &module, None).unwrap();

    // 1. Small leaf f0 was inlined into f2 (no Op::Call { func: 0 } left in f2!), while f1 was NOT inlined.
    let f2_calls: Vec<u32> = irs[2]
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter_map(|i| {
            if let Op::Call { func, .. } = i.op {
                Some(func)
            } else {
                None
            }
        })
        .collect();
    assert!(
        !f2_calls.contains(&0),
        "small_leaf f0 must be inlined into f2"
    );
    assert!(
        f2_calls.contains(&1),
        "medium_pure f1 (>144 insts) must remain a direct call"
    );

    // 2. Diamond if/else in f2 converted to branchless Op::CmpSelect!
    assert!(
        irs[2]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::CmpSelect { .. }))),
        "trivial pure diamond in f2 must lower to Op::CmpSelect"
    );

    // 3. Step 8a + 8b invariants:
    assert!(
        !irs[0].needs_stack_check && !fn_can_trap[0],
        "internal pure leaf f0 elides stack + trap check"
    );
    assert!(
        !irs[1].needs_stack_check && !fn_can_trap[1],
        "internal pure medium f1 elides stack + trap check"
    );
    assert!(
        irs[2].needs_stack_check && fn_can_trap[2],
        "exported f2 MUST retain stack check"
    );
    assert!(
        irs[2].elided_callee_stack_bytes > 0,
        "retaining caller f2 MUST reserve elided callee f1 stack bytes"
    );
    assert!(
        irs[3].needs_stack_check && fn_can_trap[3],
        "recursive f3 MUST retain stack check"
    );
    assert!(
        irs[4].needs_stack_check && fn_can_trap[4],
        "call_indirect target f4 MUST retain stack check"
    );

    // 4. LICM legality in f5: pure GlobalGet(1) & MemSize hoisted into preheader bb0, while trapping Load/Div stay inside loop!
    assert!(
        irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::GlobalGet(1))),
        "loop-invariant GlobalGet(1) must hoist to preheader bb0"
    );
    assert!(
        irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::MemSize)),
        "loop-invariant MemSize must hoist to preheader bb0"
    );
    assert!(
        !irs[5].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { .. } | Op::I32Bin(IntBinOp::DivS, _, _))),
        "trapping Load/Div inside loop must NEVER hoist to preheader bb0!"
    );

    // 5. Wrap-safe addressing-mode folding in bounded 1-page memory: f6's second load folds to (p, offset=8)!
    assert!(
        irs[6].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { offset: 8, .. })),
        "bounded 1-page memory must fold load(p + 8) to offset=8"
    );

    // 6. Unbounded 4 GiB memory (`min=1, no max`): load(p + 8) MUST NOT fold (can wrap at 0xffff_fff8)!
    let wasm_4g = build_mod(&[1, 0x00, 1]);
    let val4 = wtime_validate::validate(&wasm_4g, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let dec4 = val4.decoded();
    let mod4 = admit_x64_module(dec4).unwrap();
    let mut irs4: Vec<IrFunc> = (0..dec4.code.len())
        .map(|bi| lower_wasm_to_ir(dec4, &mod4, bi).unwrap())
        .collect();
    let eff4 = opt::compute_module_effects(&irs4, &mod4, None).unwrap();
    opt::optimize_func_stage2(&mut irs4[6], &mod4, &eff4, None).unwrap();
    verify_ir(&irs4[6], &mod4).unwrap();
    assert!(
        !irs4[6].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Load { offset: 8, .. })),
        "unbounded 4 GiB memory MUST NOT wrap-fold load(p + 8)!"
    );
}

#[test]
fn stage2_audit_br_table_not_inlined_and_val_pool_cap_atomic() {
    use super::opt;
    // Callee f0 has 0 instructions + a br_table with 64 targets; caller f1 calls f0 twice.
    // `inline_small_helpers` MUST skip f0 (no br_table duplication DoS) and leave f1 valid!
    let mut b0 = vec![0x02, 0x40, 0x20, 0, 0x0e, 64];
    b0.extend(std::iter::repeat_n(0u8, 64));
    b0.push(0); // default
    b0.push(0x0b); // end block
    let b1 = vec![0x20, 0, 0x10, 0, 0x20, 0, 0x10, 0];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[])]),
        func_sec(&[0, 0]),
        export_sec(&[("caller", 0, 1)]),
        code_sec(&[enc_body(&[], &b0), enc_body(&[], &b1)]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    assert!(
        irs[1].br_tables.is_empty(),
        "callee with br_table must not be inlined"
    );
    verify_ir(&irs[1], &module).unwrap();

    // Atomic val_pool rejection: pad caller.val_pool near MAX_VAL_POOL_PER_FN and verify
    // `inline_small_helpers` leaves caller completely intact (no Term::Unreachable corruption!).
    let b_leaf = vec![0x20, 0, 0x41, 1, 0x6a];
    let b_call = vec![0x20, 0, 0x10, 0];
    let wasm2 = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        export_sec(&[("call_leaf", 0, 1)]),
        code_sec(&[enc_body(&[], &b_leaf), enc_body(&[], &b_call)]),
    ]);
    let val2 =
        wtime_validate::validate(&wasm2, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec2 = val2.decoded();
    let mod2 = admit_x64_module(dec2).unwrap();
    let mut irs2: Vec<IrFunc> = (0..dec2.code.len())
        .map(|bi| lower_wasm_to_ir(dec2, &mod2, bi).unwrap())
        .collect();
    // Fill caller's val_pool to MAX_VAL_POOL_PER_FN so cloning callee's return val_range exceeds cap.
    irs2[1]
        .val_pool
        .resize(super::module::MAX_VAL_POOL_PER_FN, super::ir::Val(0));
    opt::inline_small_helpers(&mut irs2, &mod2, None).unwrap();
    verify_ir(&irs2[1], &mod2).unwrap();
    assert!(
        irs2[1].blocks[0]
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 0, .. })),
        "rejected inline due to val_pool cap must leave original Op::Call untouched"
    );
}

#[test]
fn stage25_prune_block_params_const_fold_and_short_jump_relaxation() {
    use super::asm::RelocTarget;
    use super::opt;
    use super::regalloc::AllocConfig;

    // 1. Short-jump relaxation (`rel8` 2B vs `rel32` 5-6B) + exact reloc & jump-table offset shifting:
    let mut a = Asm::new();
    let l_short = a.new_label();
    let l_far = a.new_label();
    a.jmp(l_short);
    a.jcc(Cond::Ne, l_short);
    a.jmp(l_far);
    a.bind(l_short);
    // Emit a local rodata reloc AFTER a relaxed short jump to prove reloc.at shifts accurately.
    let loff = a.intern_f32(1.5f32.to_bits());
    let loff_dup = a.intern_f32(1.5f32.to_bits());
    assert_eq!(
        loff, loff_dup,
        "intern_f32 must deduplicate identical bit patterns"
    );
    a.movss_rip(Xmm::Xmm0, RelocTarget::LocalRodata(loff));
    let jt = a.add_jump_table(&[l_short, l_far]);
    a.lea_rip(Gp::Rax, RelocTarget::LocalRodata(jt));
    // Pad >130 bytes so `l_far` stays rel32 while `l_short` relaxes to rel8.
    for _ in 0..40 {
        a.add_ri(true, Gp::Rax, 1);
    }
    a.bind(l_far);
    a.ret();
    let pre_len = a.code.len();
    a.finish_labels().unwrap();
    // Relaxing `jmp l_short` (-3 B) + `jne l_short` (-4 B) must shrink code by exactly 7 bytes.
    assert_eq!(
        a.code.len(),
        pre_len - 7,
        "short-jump relaxation must shrink rel8 branches accurately"
    );
    assert_eq!(a.code[0], 0xeb, "first jmp must relax to short rel8 (0xeb)");
    assert_eq!(
        a.code[2], 0x75,
        "jcc Cond::Ne must relax to short rel8 (0x75)"
    );
    assert_eq!(a.code[4], 0xe9, "far jmp >127B must stay rel32 (0xe9)");
    assert_eq!(a.relocs.len(), 2);
    assert_eq!(
        a.relocs[0].patch_off,
        4 + 5 + 4,
        "movss_rip reloc patch_off must shift cleanly after rel8 relaxation"
    );
    assert_eq!(
        a.relocs[0].next_ip_off,
        4 + 5 + 8,
        "movss_rip reloc next_ip_off must shift cleanly after rel8 relaxation"
    );

    // 2. Dead loop-carried phi cycle pruning + post-inlining const32 folding:
    // f0: inlineable helper(x): `(x + 15) & -16`
    let mut b0 = vec![0x20, 0, 0x41, 15, 0x6a, 0x41];
    leb_i32(&mut b0, -16);
    b0.push(0x71);
    // f1(n): loop `i` from 0..n, modifying 20 loop-local temporaries (l2..l21) that are OVERWRITTEN
    // before being read in every iteration + calling f0(136) (must const-fold to 144!).
    let mut b1 = Vec::new();
    // l1 = i = 0; l2..l21 = dead/loop-local f32/i32 temporaries
    b1.extend_from_slice(&[0x41, 0, 0x21, 1]);
    b1.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block; loop
    b1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // br_if done (i >=u n)
    for lx in 2u32..22 {
        // lx = i + lx (overwritten every iter, read inside same iter, never loop-carried!)
        b1.push(0x20);
        b1.push(1);
        b1.push(0x41);
        leb_i32(&mut b1, lx as i32);
        b1.push(0x6a);
        b1.push(0x21);
        leb_u32(&mut b1, lx);
    }
    // Use l2 once inside loop, leave l3..l21 unused (dead phi cycles across loop if unpruned!)
    b1.extend_from_slice(&[0x20, 2, 0x1a]); // drop(l2)
    b1.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    // Return f0(136) + i
    b1.push(0x41);
    leb_i32(&mut b1, 136);
    b1.extend_from_slice(&[0x10, 0, 0x20, 1, 0x6a]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]), // fixed 1-page memory -> frees R13!
        export_sec(&[("test_fn", 0, 1)]),
        code_sec(&[enc_body(&[], &b0), enc_body(&[(21, 0x7f)], &b1)]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    assert_eq!(module.fixed32, Some(65_536), "min==max==1 must set fixed32");
    assert_eq!(module.pinned_global, None, "no globals -> R12 freed");

    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| {
            let mut ir = lower_wasm_to_ir(dec, &module, bi).unwrap();
            opt::prune_early_block_params(&mut ir, None).unwrap();
            ir
        })
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    opt::optimize_func_stage2(&mut irs[1], &module, &eff, None).unwrap();
    verify_ir(&irs[1], &module).unwrap();

    // Every single one of the 20 loop-local temporaries must have been pruned from the loop header!
    let max_params = irs[1]
        .blocks
        .iter()
        .skip(1)
        .map(|b| b.params.len())
        .max()
        .unwrap_or(0);
    assert!(
        max_params <= 2,
        "dead loop-carried local cycles must be pruned (got {max_params} params on loop/merge block)"
    );
    // Inlined `f0(136)` -> `(136 + 15) & -16` must constant-fold to `144` (either as `ConstI32(144)`
    // or further folded directly into `I32BinImm(Add, i, 144)`!).
    let has_144 = irs[1].blocks.iter().any(|b| {
        b.insts.iter().any(|i| {
            matches!(
                i.op,
                Op::ConstI32(144) | Op::I32BinImm(super::ir::IntBinOp::Add, _, 144)
            )
        })
    });
    assert!(
        has_144,
        "post-inlining const32 folding must fold f0(136) -> 144 (ConstI32 or I32BinImm)"
    );

    // Dynamic R12 + R13 allocation verifier check:
    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: true,
        has_bmi2: false,
        allow_xmm16_31: false,
        ..Default::default()
    };
    let alloc = super::regalloc::allocate_with_config(&irs[1], cfg, None).unwrap();
    super::verify::verify_alloc_with_config(&irs[1], &alloc, cfg).unwrap();
}

#[test]
fn stage3_bmi2_encodings_zero_byte_jmp_and_live_range_holes() {
    use super::asm::RelocTarget;
    use super::ir::{
        Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
    };
    use super::regalloc::{AllocConfig, Loc, allocate_with_config};
    use super::verify::verify_alloc_with_config;

    // 1. BMI2 VEX3 encodings verified byte-for-byte against Intel SDM / objdump.
    let mut a = Asm::new();
    a.shlx(false, Gp::Rax, Gp::Rdi, Gp::Rsi);
    assert_eq!(a.code, [0xc4, 0xe2, 0x49, 0xf7, 0xc7]);

    let mut a = Asm::new();
    a.shrx(true, Gp::R8, Gp::R9, Gp::R10);
    assert_eq!(a.code, [0xc4, 0x42, 0xab, 0xf7, 0xc1]);

    let mut a = Asm::new();
    a.sarx(true, Gp::R11, Gp::Rax, Gp::Rcx);
    assert_eq!(a.code, [0xc4, 0x62, 0xf2, 0xf7, 0xd8]);

    let mut a = Asm::new();
    a.rorx(false, Gp::Rdx, Gp::R8, 7);
    assert_eq!(a.code, [0xc4, 0xc3, 0x7b, 0xf0, 0xd0, 0x07]);

    // 2. 0-byte fallthrough `jmp` elimination in `finish_labels()`, shifting labels & relocs accurately.
    let mut a = Asm::new();
    let l_skip = a.new_label();
    let l_next = a.new_label();
    a.jcc(Cond::E, l_skip);
    a.jmp(l_next); // lands directly on l_next -> 5 B -> 0 B!
    a.bind(l_next);
    a.call_reloc(RelocTarget::Func(3));
    a.bind(l_skip);
    a.ret();
    a.finish_labels().unwrap();
    // Expect: 2-byte `je +5` (0x74, 0x05), 5-byte `call rel32`, 1-byte `ret` -> 8 bytes total!
    assert_eq!(a.code.len(), 8);
    assert_eq!(&a.code[0..2], &[0x74, 0x05]);
    assert_eq!(a.code[2], 0xe8);
    assert_eq!(a.code[7], 0xc3);
    assert_eq!(a.relocs.len(), 1);
    assert_eq!(a.relocs[0].patch_off, 3);
    assert_eq!(a.relocs[0].next_ip_off, 7);

    // 3. Exact per-block live-range holes: loop header param `acc` used in latch AND in `exit`
    //    (ordered AFTER latch in RPO!). `acc_next` (computed in latch after `acc`'s last use) must
    //    coalesce into `acc`'s exact register despite `exit` extending `acc`'s hull past latch!
    let mut ir = IrFunc {
        func_index: 0,
        params: vec![Val(0), Val(1)],
        result_tys: vec![Ty::I32],
        val_tys: vec![Ty::I32; 7],
        val_pool: vec![
            Val(1), // 0: init i = param1
            Val(0), // 1: init acc = param0
            Val(5), // 2: next i = i_next
            Val(4), // 3: next acc = acc_next
            Val(3), // 4: return acc
        ],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        blocks: vec![
            // bb0: Jump bb1(v1, v0)
            Block {
                params: vec![Val(0), Val(1)],
                insts: vec![],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 0, len: 2 },
                },
                is_loop_header: false,
                preds: 0,
            },
            // bb1 (loop header): params (v2=i, v3=acc); if i <u param0 goto bb2 else goto bb3
            Block {
                params: vec![Val(2), Val(3)],
                insts: vec![],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: Val(2),
                    b: Val(0),
                    then_bb: BlockId(2),
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(3),
                    else_args: ValRange::EMPTY,
                },
                is_loop_header: true,
                preds: 2,
            },
            // bb2 (latch): v4 = acc + i; v5 = i + 1; v6 = v4 ^ 7; Jump bb1(v5, v4)
            // Note: v3 dies at inst 0, v4 is live from inst 0 to term; v3 is live again in bb3!
            Block {
                params: vec![],
                insts: vec![
                    Inst {
                        res: Some(Val(4)),
                        op: Op::I32Bin(IntBinOp::Add, Val(3), Val(2)),
                    },
                    Inst {
                        res: Some(Val(5)),
                        op: Op::I32BinImm(IntBinOp::Add, Val(2), 1),
                    },
                    Inst {
                        res: Some(Val(6)),
                        op: Op::I32BinImm(IntBinOp::Xor, Val(4), 7),
                    },
                ],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 2, len: 2 },
                },
                is_loop_header: false,
                preds: 1,
            },
            // bb3 (exit, ordered AFTER bb2 in RPO): return v3 (acc)
            Block {
                params: vec![],
                insts: vec![],
                term: Term::Return {
                    vals: ValRange { start: 4, len: 1 },
                },
                is_loop_header: false,
                preds: 1,
            },
        ],
        needs_stack_check: false,
        elided_callee_stack_bytes: 0,
        memory64: false,
        context_switching_funcs: None,
        uses_gc: false,
        val_ref_kinds: Vec::new(),
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
    };
    let alloc = allocate_with_config(&ir, AllocConfig::default(), None).unwrap();
    verify_alloc_with_config(&ir, &alloc, AllocConfig::default()).unwrap();
    assert_eq!(
        alloc.locs[3], alloc.locs[4],
        "live-range holes must let latch update v4 coalesce into loop header param v3"
    );

    // 4. BMI2 `has_bmi2 = true` allows a value to stay in RCX across `Shl`, while `has_bmi2 = false` rejects it!
    ir.blocks[2].insts[0].op = Op::I32Bin(IntBinOp::Shl, Val(3), Val(2));
    let mut forced = allocate_with_config(
        &ir,
        AllocConfig {
            allow_r12: false,
            allow_r13: false,
            has_bmi2: true,
            allow_xmm16_31: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Place loop-invariant `v0` (live across `Shl` in bb2!) explicitly in RCX if not already there.
    let v0_orig = forced.locs[0];
    let rcx_owner = forced.locs.iter().position(|&l| l == Loc::Gp(Gp::Rcx));
    if let Some(oi) = rcx_owner {
        forced.locs[oi] = v0_orig;
    }
    forced.locs[0] = Loc::Gp(Gp::Rcx);
    verify_alloc_with_config(
        &ir,
        &forced,
        AllocConfig {
            allow_r12: false,
            allow_r13: false,
            has_bmi2: true,
            allow_xmm16_31: false,
            ..Default::default()
        },
    )
    .expect("BMI2 mode must allow RCX live across Shl");
    assert!(
        verify_alloc_with_config(
            &ir,
            &forced,
            AllocConfig {
                allow_r12: false,
                allow_r13: false,
                has_bmi2: false,
                allow_xmm16_31: false,
                ..Default::default()
            },
        )
        .is_err(),
        "non-BMI2 mode must reject RCX live across Shl"
    );
}

#[test]
fn stage3_undo_log_if_nesting_and_inc_cache_parity() {
    // 1. Deeply nested `if`s (40 levels) with 500 locals mutating only 1 local per level:
    //    old full-locals snapshot cloning would exceed caps or blow up; undo-log handles it cleanly.
    let mut deep_body = Vec::new();
    for depth in 0..40u32 {
        deep_body.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut deep_body, depth as i32);
        deep_body.extend_from_slice(&[0x4a, 0x04, 0x40]); // if (arg > depth)
        deep_body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1]); // local 1 += 1
    }
    deep_body.extend(std::iter::repeat_n(0x0b, 40)); // end
    deep_body.extend_from_slice(&[0x20, 1]);
    let deep_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("deep_if", 0, 0)]),
        code_sec(&[enc_body(&[(500, 0x7f)], &deep_body)]),
    ]);
    let deep_so = compile_wasm_to_x64_so(&deep_wasm, &X64CompileOptions::default()).unwrap();
    assert!(!deep_so.is_empty());

    // 2. Per-function incremental cache bit-for-bit parity across leaf edit, inlineable callee edit,
    //    effect cascade, trap/elision cascade, single-caller flip, and corrupted cache recovery.
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-parity");
    let build_variant = |leaf_body: &[u8], caller_body: &[u8], helper_body: &[u8]| -> Vec<u8> {
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0, 0, 0]),
            section(5, &[1, 0x01, 1, 2]),
            section(6, &[1, 0x7f, 1, 0x41, 10, 0x0b]), // mut i32 global 0
            export_sec(&[("entry", 0, 2), ("other", 0, 3)]),
            code_sec(&[
                enc_body(&[], leaf_body),                 // f0: internal leaf
                enc_body(&[], helper_body),               // f1: internal helper
                enc_body(&[], caller_body),               // f2: exported entry calling f0 & f1
                enc_body(&[], &[0x20, 0, 0x41, 9, 0x6a]), // f3: untouched leaf
            ]),
        ])
    };
    let make_large_leaf = |k: i32, write_g: bool, add_trap: bool| -> Vec<u8> {
        let mut b = vec![0x20, 0];
        if write_g {
            b.extend_from_slice(&[0x20, 0, 0x24, 0]);
        }
        if add_trap {
            b.extend_from_slice(&[0x41, 100, 0x20, 0, 0x6e, 0x6a]); // div_u(100, x) -> traps!
        }
        for i in 1..=120i32 {
            b.push(0x41);
            leb_i32(&mut b, i + k);
            b.push(if i % 2 == 0 { 0x6a } else { 0x73 });
        }
        b
    };
    let helper_v1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    let helper_v2 = vec![0x20, 0, 0x41, 5, 0x6c, 0x41, 2, 0x6a];
    let caller_1x = vec![
        0x23, 0, 0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a, 0x6a, 0x23, 0, 0x6a,
    ];
    let caller_2x = vec![
        0x23, 0, 0x20, 0, 0x10, 0, 0x20, 0, 0x10, 1, 0x6a, 0x20, 0, 0x10, 1, 0x6a, 0x6a, 0x23, 0,
        0x6a,
    ];

    let variants = [
        (
            "v0_base",
            build_variant(&make_large_leaf(0, false, false), &caller_1x, &helper_v1),
        ),
        (
            "v1_leaf_edit",
            build_variant(&make_large_leaf(1, false, false), &caller_1x, &helper_v1),
        ),
        (
            "v2_inline_callee_edit",
            build_variant(&make_large_leaf(1, false, false), &caller_1x, &helper_v2),
        ),
        (
            "v3_effect_cascade",
            build_variant(&make_large_leaf(1, true, false), &caller_1x, &helper_v2),
        ),
        (
            "v4_trap_elide_cascade",
            build_variant(&make_large_leaf(1, true, true), &caller_1x, &helper_v2),
        ),
        (
            "v5_single_caller_flip",
            build_variant(&make_large_leaf(1, true, true), &caller_2x, &helper_v2),
        ),
    ];
    let salt = [0x42u8; 32];
    let inc_opts = X64CompileOptions {
        isa: TargetIsa {
            has_abm_bmi1: true,
            has_bmi2: true,
            has_avx2: true,
            has_avx512: false,
        },
        jobs: 2,
        opt: true,
        verify: true,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some(salt),
        ..Default::default()
    };
    let cold_opts = X64CompileOptions {
        inc_cache_dir: None,
        ..inc_opts.clone()
    };

    for (tag, wasm) in &variants {
        let so_inc = compile_wasm_to_x64_so(wasm, &inc_opts).unwrap();
        let so_cold = compile_wasm_to_x64_so(wasm, &cold_opts).unwrap();
        assert_eq!(
            so_inc, so_cold,
            "incremental cache output diverged from cold build on {tag}"
        );
    }

    // Corrupt the on-disk incremental cache file and verify silent fallback produces identical bytes.
    let inc_dir = root.0.join("x64-inc");
    let mut corrupted = 0usize;
    for entry in std::fs::read_dir(&inc_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "bin") {
            let mut raw = std::fs::read(&p).unwrap();
            let mid = raw.len() / 2;
            raw[mid] ^= 0xff;
            std::fs::write(&p, &raw).unwrap();
            corrupted += 1;
        }
    }
    assert!(corrupted >= 1, "expected at least one x64-inc cache file");
    let so_recovered = compile_wasm_to_x64_so(&variants[5].1, &inc_opts).unwrap();
    let so_cold = compile_wasm_to_x64_so(&variants[5].1, &cold_opts).unwrap();
    assert_eq!(
        so_recovered, so_cold,
        "corrupted incremental cache must recover cleanly to exact cold bytes"
    );
}

#[test]
fn stage3_store_to_load_forwarding_guarded_licm_and_triangle_if() {
    use super::ir::{IntBinOp, LoadKind, Op};
    use super::opt;

    // f0(p, v, w): store i32 [p+0]=v; store i32 [p+4]=w; load i32 [p+0] -> forwarded (0 loads left!)
    let b0 = vec![
        0x20, 0, 0x20, 1, 0x36, 2, 0, // store [p+0] = v
        0x20, 0, 0x20, 2, 0x36, 2, 4, // store [p+4] = w (disjoint!)
        0x20, 0, 0x28, 2, 0, // load [p+0] -> forwarded to v!
    ];
    // f1(p, v, w): store i32 [p+0]=v; store i32 [p+2]=w; load i32 [p+0] -> overlaps! load MUST remain!
    let b1 = vec![
        0x20, 0, 0x20, 1, 0x36, 2, 0, 0x20, 0, 0x20, 2, 0x36, 2, 2, 0x20, 0, 0x28, 2, 0,
    ];
    // f2(d): local i=0, sum=0; loop { br_if(i >=u d); sum += 100u / d; i += 1; br loop; } -> guarded LICM hoists DivU!
    let b2 = vec![
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if(i >=u d) exit
        0x20, 2, 0x41, 0xe4, 0x00, 0x20, 0, 0x6e, 0x6a, 0x21, 2, // sum += 100u / d
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];
    // f3(x): local y = 0; if x != 0 { y = x - 1 }; return y -> triangle if-conversion to CmpSelect!
    let b3 = vec![
        0x20, 0, 0x41, 0, 0x47, 0x04, 0x40, 0x20, 0, 0x41, 1, 0x6b, 0x21, 1, 0x0b, 0x20, 1,
    ];
    // f4(dst, src): load [src+0] + load [src+12] (proves src+16 checked), then memory.copy(dst, src, 16) -> src_checked == true!
    let b4 = vec![
        0x20, 1, 0x28, 2, 0, 0x1a, 0x20, 1, 0x28, 2, 12, 0x1a, 0x20, 0, 0x20, 1, 0x41, 16, 0xfc,
        0x0a, 0x00, 0x00, 0x41, 0,
    ];

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f, 0x7f], &[0x7f]),
            (&[0x7f], &[0x7f]),
            (&[0x7f, 0x7f], &[0x7f]),
        ]),
        func_sec(&[0, 0, 1, 1, 2]),
        section(5, &[1, 0x01, 1, 4]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[(2, 0x7f)], &b2),
            enc_body(&[(1, 0x7f)], &b3),
            enc_body(&[], &b4),
        ]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    assert!(
        !irs[0]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::Load { .. }))),
        "disjoint store [p+4] must not kill store-to-load forwarding of [p+0]"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::Load {
                    kind: LoadKind::I32,
                    ..
                }
            ))),
        "overlapping store [p+2] MUST kill forwarding of [p+0]"
    );
    // In f2, `DivU` must be hoisted out of the loop body into a non-loop guarded preheader!
    let loop_hdrs: Vec<usize> = irs[2]
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(bi, b)| b.is_loop_header.then_some(bi))
        .collect();
    assert!(!loop_hdrs.is_empty());
    let div_in_non_loop = irs[2].blocks.iter().any(|b| {
        !b.is_loop_header
            && b.preds == 1
            && b.insts
                .iter()
                .any(|i| matches!(i.op, Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, _, _)))
    });
    assert!(
        div_in_non_loop,
        "guarded LICM must hoist divisor-guarded DivU into a non-loop preheader"
    );
    assert!(
        irs[3]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::CmpSelect { .. }))),
        "triangle if without else must convert to Op::CmpSelect"
    );
    assert!(
        irs[4]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::MemCopyConst {
                    len: 16,
                    src_checked: true,
                    dst_checked: false,
                    ..
                }
            ))),
        "MemCopyConst BCE must elide dominated src bounds check while retaining unchecked dst"
    );
}

#[test]
fn stage3_council_round1_regressions() {
    use super::asm::Asm;
    use super::build_shared_rodata;
    use super::ir::{IntBinOp, LoadKind, Op};
    use super::lower::lower_ir_to_x64;
    use super::opt;

    // 1. Self-loop (`L: jmp L`) and empty mutual jump cycle (`L1: jmp L2; L2: jmp L1`) must
    //    NEVER be erased by 0-byte fallthrough `jmp` elimination.
    {
        let mut a = Asm::new();
        let l = a.new_label();
        a.bind(l);
        a.jmp(l);
        a.finish_labels().unwrap();
        assert_eq!(a.code, vec![0xeb, 0xfe], "self-loop jmp must remain eb fe");

        let mut b = Asm::new();
        let l1 = b.new_label();
        let l2 = b.new_label();
        b.bind(l1);
        b.jmp(l2);
        b.bind(l2);
        b.jmp(l1);
        b.finish_labels().unwrap();
        assert_eq!(
            b.code,
            vec![0xeb, 0xfe],
            "empty mutual jump cycle must collapse to eb fe, not empty fallthrough"
        );

        // End-to-end Wasm `(if (local.get 0) (then (loop $l (br $l)))) (i32.const 42)`:
        let spin_body = vec![
            0x20, 0, 0x04, 0x40, 0x03, 0x40, 0x0c, 0, 0x0b, 0x0b, 0x41, 42,
        ];
        let spin_wasm = wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0]),
            export_sec(&[("spin", 0, 0)]),
            code_sec(&[enc_body(&[], &spin_body)]),
        ]);
        let val =
            wtime_validate::validate(&spin_wasm, &x64_validate_features(), &x64_validate_limits())
                .unwrap();
        let dec = val.decoded();
        let module = admit_x64_module(dec).unwrap();
        let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
        let budget = CompileBudget::new(None);
        let shared = build_shared_rodata(dec, &module, &layout, None, &budget).unwrap();
        let mut ir = lower_wasm_to_ir(dec, &module, 0).unwrap();
        let effects =
            opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
        opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
        verify_ir(&ir, &module).unwrap();
        let alloc = allocate(&ir).unwrap();
        verify_alloc(&ir, &alloc).unwrap();
        let asm = lower_ir_to_x64(
            &ir,
            &alloc,
            &module,
            &layout,
            &shared.consts,
            TargetIsa::default(),
        )
        .unwrap();
        assert!(
            asm.code.windows(2).any(|w| w == [0xeb, 0xfe]),
            "emitted spin loop must preserve eb fe self-jump: {:02x?}",
            asm.code
        );
    }

    // 2. `i64.store32 -> i32.load` must NOT forward `Ty::I64` as `Ty::I32`, and
    //    guarded-preheader LICM must preserve SSA dominance when `exit_bb` uses `hdr.params`
    //    and never panic on nested loops.
    {
        // f0(addr: i32, v64: i64) -> i32: i64.store32 [addr], v64; i32.load [addr]
        let f0 = vec![0x20, 0, 0x20, 1, 0x3e, 2, 0, 0x20, 0, 0x28, 2, 0];
        // f1(d: i32) -> i32: x = d*7+3; i = 0x1234; while i <u d { x += 1000u / d; i += 1 }; return i*1000 + x
        let mut f1 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x21, 2];
        f1.push(0x41);
        leb_i32(&mut f1, 0x1234);
        f1.extend_from_slice(&[0x21, 1, 0x02, 0x40, 0x03, 0x40]);
        f1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // br_if(i >=u d) exit
        f1.extend_from_slice(&[0x20, 2, 0x41]);
        leb_i32(&mut f1, 1000);
        f1.extend_from_slice(&[0x20, 0, 0x6e, 0x6a, 0x21, 2]);
        f1.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
        f1.extend_from_slice(&[0x20, 1, 0x41]);
        leb_i32(&mut f1, 1000);
        f1.extend_from_slice(&[0x6c, 0x20, 2, 0x6a]);
        // f2(d1: i32, d2: i32) -> i32: nested unsigned-guarded loops where inner hoists `v1 = 10000u /u d1`
        // and outer computes `v1 /u d2` inside the inner loop (triggers stale `dom` if unchecked!).
        let mut f2 = Vec::new();
        // local 2 = i2, local 3 = i1, local 4 = acc
        f2.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // outer block/loop
        f2.extend_from_slice(&[0x20, 2, 0x20, 1, 0x4f, 0x0d, 1]); // if i2 >=u d2 break outer
        f2.extend_from_slice(&[0x41, 0, 0x21, 3]); // i1 = 0
        f2.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // inner block/loop
        f2.extend_from_slice(&[0x20, 3, 0x20, 0, 0x4f, 0x0d, 1]); // if i1 >=u d1 break inner
        f2.extend_from_slice(&[0x20, 4, 0x41]);
        leb_i32(&mut f2, 10000);
        f2.extend_from_slice(&[0x20, 0, 0x6e, 0x20, 1, 0x6e, 0x6a, 0x21, 4]); // acc += (10000u / d1) / d2
        f2.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b]); // end inner
        f2.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6a, 0x21, 2, 0x0c, 0, 0x0b, 0x0b]); // end outer
        f2.extend_from_slice(&[0x20, 4]);

        let wasm = wasm_module(&[
            type_sec(&[
                (&[0x7f, 0x7e], &[0x7f]),
                (&[0x7f], &[0x7f]),
                (&[0x7f, 0x7f], &[0x7f]),
            ]),
            func_sec(&[0, 1, 2]),
            section(5, &[1, 0x01, 1, 2]),
            code_sec(&[
                enc_body(&[], &f0),
                enc_body(&[(2, 0x7f)], &f1),
                enc_body(&[(3, 0x7f)], &f2),
            ]),
        ]);
        let val = wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
        let dec = val.decoded();
        let module = admit_x64_module(dec).unwrap();
        let mut irs: Vec<IrFunc> = (0..dec.code.len())
            .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
            .collect();
        let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
        for ir in &mut irs {
            opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
            verify_ir(ir, &module).unwrap();
        }
        assert!(
            irs[0]
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(
                    i.op,
                    Op::Load {
                        kind: LoadKind::I32,
                        ..
                    }
                ))),
            "i64.store32 must NOT forward I64 Val to i32.load"
        );
        assert!(
            irs[1].blocks.iter().any(|b| !b.is_loop_header
                && b.preds == 1
                && b.insts.iter().any(|i| {
                    matches!(i.op, Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, _, _))
                })),
            "guarded LICM must still hoist DivU when exit_bb promotes escaping hdr.params"
        );
    }

    // 3. Incremental cache parity on SCC cycle break + two-table `call_indirect` reorder +
    //    hardened handling of symlinked cache directories/files and crafted out-of-range indices.
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-r1-reg");
        let opts_inc = X64CompileOptions {
            isa: TargetIsa {
                has_abm_bmi1: true,
                has_bmi2: true,
                has_avx2: true,
                has_avx512: false,
            },
            jobs: 2,
            opt: true,
            verify: true,
            inc_cache_dir: Some(root.0.clone()),
            cache_key_salt: Some([0x77u8; 32]),
            ..Default::default()
        };
        let opts_cold = X64CompileOptions {
            inc_cache_dir: None,
            ..opts_inc.clone()
        };

        // 3a. SCC cycle break: f0 (small) calls f1; f1 calls f0 in v1 (cycle!) and does not in v2 (breaks cycle!);
        //     f2 (exported caller) calls f0. Build v1 then v2 incrementally and assert exact cold parity.
        let build_cycle = |f1_calls_f0: bool| -> Vec<u8> {
            let f0 = vec![0x20, 0, 0x41, 1, 0x6a, 0x10, 1]; // f1(x + 1)
            let f1 = if f1_calls_f0 {
                // if x > 0 { f0(x - 1) } else { 7 }
                vec![
                    0x20, 0, 0x41, 0, 0x4a, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x05,
                    0x41, 7, 0x0b,
                ]
            } else {
                // x * 3 + 7 (no call to f0 -> breaks cycle!)
                vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 7, 0x6a]
            };
            let f2 = vec![0x20, 0, 0x10, 0, 0x41, 5, 0x6a]; // f0(x) + 5
            let f3 = vec![0x20, 0, 0x41, 9, 0x73]; // untouched padding fn
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&[0, 0, 0, 0]),
                export_sec(&[("entry", 0, 2), ("other", 0, 3)]),
                code_sec(&[
                    enc_body(&[], &f0),
                    enc_body(&[], &f1),
                    enc_body(&[], &f2),
                    enc_body(&[], &f3),
                ]),
            ])
        };
        let w_cyc = build_cycle(true);
        let w_brk = build_cycle(false);
        assert_eq!(
            compile_wasm_to_x64_so(&w_cyc, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_cyc, &opts_cold).unwrap(),
            "cycle v1 inc vs cold"
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_brk, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_brk, &opts_cold).unwrap(),
            "cycle-break v2 inc must match cold bit-for-bit"
        );

        // 3b. Two funcref tables with identical slots where encounter order of `(tbl, type)` swaps.
        let build_two_tables = |swap_order: bool| -> Vec<u8> {
            let (t_first, t_second) = if swap_order { (1u8, 0u8) } else { (0u8, 1u8) };
            let f0 = vec![0x20, 0, 0x41, 1, 0x6a];
            let f1 = vec![0x20, 0, 0x20, 0, 0x11, 0, t_first]; // call_indirect type 0 table t_first
            let f2 = vec![0x20, 0, 0x20, 0, 0x11, 0, t_second]; // call_indirect type 0 table t_second
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&[0, 0, 0]),
                // Table section: 2 funcref tables of min=1, max=1
                section(4, &[2, 0x70, 0x01, 1, 1, 0x70, 0x01, 1, 1]),
                export_sec(&[("a", 0, 1), ("b", 0, 2)]),
                // Elem section: table 0 slot 0 = f0; table 1 slot 0 = f0
                section(
                    9,
                    &[
                        2, // 2 elem segments
                        0x00, 0x41, 0, 0x0b, 1, 0, // active tbl 0 offset 0 -> [f0]
                        0x02, 1, 0x41, 0, 0x0b, 0x00, 1, 0, // active tbl 1 offset 0 -> [f0]
                    ],
                ),
                code_sec(&[enc_body(&[], &f0), enc_body(&[], &f1), enc_body(&[], &f2)]),
            ])
        };
        let w_t1 = build_two_tables(false);
        let w_t2 = build_two_tables(true);
        assert_eq!(
            compile_wasm_to_x64_so(&w_t1, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_t1, &opts_cold).unwrap()
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_t2, &opts_inc).unwrap(),
            compile_wasm_to_x64_so(&w_t2, &opts_cold).unwrap(),
            "swapped two-table ci_index must not collide in abi_hash"
        );

        // 3c. Crafted cache file with valid Merkle trailer + out-of-range `eff_callees` and huge
        //     `n_relocs` must be rejected cleanly by `load_inc_cache` without panic or OOM.
        let crafted_root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-crafted");
        let opts_crafted = X64CompileOptions {
            inc_cache_dir: Some(crafted_root.0.clone()),
            ..opts_inc.clone()
        };
        let expected_so = compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap();
        let inc_dir = crafted_root.0.join("x64-inc");
        let bin_path = std::fs::read_dir(&inc_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "bin"))
            .expect("inc cache file");
        let orig = std::fs::read(&bin_path).unwrap();
        let sign_payload = |p: &[u8]| -> Vec<u8> {
            let mut v = p.to_vec();
            let mut root_h = crate::sha256::Sha256::new();
            root_h.update(b"WTX64INC-ROOT-1");
            root_h.update(&(p.len() as u64).to_le_bytes());
            root_h.update(&crate::sha256::digest(p));
            v.extend_from_slice(&root_h.finish());
            v
        };
        // Truncated payload with valid Merkle signature must fall back cleanly.
        std::fs::write(&bin_path, sign_payload(&orig[..orig.len() - 40])).unwrap();
        assert_eq!(
            compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
            expected_so,
            "truncated signed cache file must fall back cleanly"
        );

        // Crafted signed cache file with out-of-range `inlined_callees` index (9999) and bogus huge
        // `n_relocs` must return `None` from `load_inc_cache` without panicking or OOMing.
        {
            let mut entries = Vec::new();
            let mut offsets = vec![0u32];
            for fi in 0..4 {
                entries.extend_from_slice(&[0u8; 32]); // raw_body_hash
                entries.push(0); // flags
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_pre = 0
                if fi == 0 {
                    entries.extend_from_slice(&1u32.to_le_bytes()); // n_inlined = 1
                    entries.extend_from_slice(&9999u32.to_le_bytes()); // OOB callee!
                } else {
                    entries.extend_from_slice(&0u32.to_le_bytes()); // n_inlined = 0
                }
                entries.extend_from_slice(&[0u8; 160]); // padding >= min_fn_wire
                offsets.push(entries.len() as u32);
            }
            let mut crafted = orig[..53].to_vec();
            for off in offsets {
                crafted.extend_from_slice(&off.to_le_bytes());
            }
            crafted.extend_from_slice(&entries);
            let abi: [u8; 32] = crafted[12..44].try_into().unwrap();
            let zero_hashes = [[0u8; 32]; 4];
            std::fs::write(&bin_path, sign_payload(&crafted)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_none(),
                "OOB inlined_callees in signed cache file must be rejected"
            );
            // Also verify `save_inc_cache` + `compile_wasm_to_x64_so` recovers cleanly.
            assert_eq!(
                compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
                expected_so
            );
        }

        #[cfg(unix)]
        {
            // Replace cache file with a symlink to a decoy file and confirm loader ignores it safely.
            let decoy = crafted_root.0.join("decoy.bin");
            std::fs::write(&decoy, &orig).unwrap();
            std::fs::remove_file(&bin_path).unwrap();
            std::os::unix::fs::symlink(&decoy, &bin_path).unwrap();
            assert_eq!(
                compile_wasm_to_x64_so(&w_brk, &opts_crafted).unwrap(),
                expected_so,
                "symlinked inc cache file must be rejected safely"
            );
        }

        // 3d. Crafted cache file with `RelocTarget::LocalRodata(0)` when `ro_len == 0` must be
        //     rejected by `load_inc_cache` rather than causing a link-time failure.
        {
            let mut entries = Vec::new();
            let mut offsets = vec![0u32];
            for _ in 0..4 {
                entries.extend_from_slice(&[0u8; 32]); // raw_body_hash
                entries.push(0); // flags
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_pre
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_inlined
                entries.extend_from_slice(&0u32.to_le_bytes()); // inline_added_insts
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_eff
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_elide
                entries.extend_from_slice(&0u64.to_le_bytes()); // written_tables
                entries.extend_from_slice(&0i32.to_le_bytes()); // max_helper_bytes
                entries.extend_from_slice(&0i32.to_le_bytes()); // own_stack_bytes
                entries.extend_from_slice(&0i32.to_le_bytes()); // elided_callee_stack_bytes
                entries.extend_from_slice(&[0u8; 32]); // callee_effects_hash
                entries.extend_from_slice(&[0u8; 32]); // callee_trap_hash
                entries.extend_from_slice(&8u32.to_le_bytes()); // pre_relax_code_len = 8
                entries.extend_from_slice(&8u32.to_le_bytes()); // code_len = 8
                entries.extend_from_slice(&[0x90u8; 8]); // code
                entries.extend_from_slice(&1u32.to_le_bytes()); // n_relocs = 1
                entries.extend_from_slice(&0u32.to_le_bytes()); // patch_off = 0
                entries.extend_from_slice(&4u32.to_le_bytes()); // next_ip_off = 4
                entries.push(3u8); // RelocTarget::LocalRodata
                entries.extend_from_slice(&0u32.to_le_bytes()); // off = 0
                entries.extend_from_slice(&0u32.to_le_bytes()); // ro_len = 0 (invalid with LocalRodata(0)!)
                entries.extend_from_slice(&0u32.to_le_bytes()); // n_jt = 0
                offsets.push(entries.len() as u32);
            }
            let mut crafted = orig[..53].to_vec();
            for off in offsets {
                crafted.extend_from_slice(&off.to_le_bytes());
            }
            crafted.extend_from_slice(&entries);
            let abi: [u8; 32] = crafted[12..44].try_into().unwrap();
            let zero_hashes = [[0u8; 32]; 4];
            let _ = std::fs::remove_file(&bin_path);
            std::fs::write(&bin_path, sign_payload(&crafted)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(
                    &crafted_root.0,
                    &abi,
                    0,
                    4,
                    0,
                    4096,
                    &zero_hashes
                )
                .is_none(),
                "LocalRodata(0) with ro_len == 0 must be rejected"
            );
        }

        // 3e. Transitive post-compaction `was_inlinable` flip (`Outer -> Main -> Mid -> Leaf`):
        //     In v1, `Mid` is not inlinable and `Outer` inlines `Main` (leaving `call Mid`).
        //     In v2, `Mid` calls `Leaf` (which traps `unreachable`) before >16 dead `if` blocks,
        //     so `Mid` has >16 raw blocks (`is_inlinable_ir(raw) == false`) yet compacts to <=16
        //     blocks after inlining `Leaf` (`track.was_inlinable[Mid] == true`).
        //     Transitive promotion MUST dirty BOTH `Main` and `Outer` for exact cold parity!
        let build_transitive_flip = |mid_v2: bool| -> Vec<u8> {
            let leaf = vec![0x00]; // unreachable
            let mid = if !mid_v2 {
                // > 64 insts -> not inlinable in v1
                let mut m = vec![0x20, 0];
                for i in 1..=80i32 {
                    m.push(0x41);
                    leb_i32(&mut m, i);
                    m.push(0x6a);
                }
                m
            } else {
                // Calls `Leaf` (f0), followed by 9 `if (x) { x += 1 } else { x += 2 }` blocks
                // (> 16 raw blocks so `is_inlinable_ir(raw) == false`, <= 64 insts, all dead after inlining `Leaf`!).
                let mut m = vec![0x20, 0, 0x10, 0, 0x21, 0];
                for _ in 0..9 {
                    m.extend_from_slice(&[
                        0x20, 0, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6a, 0x05, 0x20, 0, 0x41, 2, 0x6a,
                        0x0b, 0x21, 0,
                    ]);
                }
                m.extend_from_slice(&[0x20, 0]);
                m
            };
            let main_fn = vec![0x20, 0, 0x10, 1, 0x41, 1, 0x6a]; // Mid(x) + 1
            let outer_fn = vec![0x20, 0, 0x10, 2, 0x41, 2, 0x6a]; // Main(x) + 2
            let mut bodies = vec![
                enc_body(&[], &leaf),
                enc_body(&[], &mid),
                enc_body(&[], &main_fn),
                enc_body(&[], &outer_fn),
            ];
            let mut func_tys = vec![0u32; 10];
            for k in 0..6i32 {
                let pad = vec![0x20, 0, 0x41, (k + 1) as u8, 0x73];
                bodies.push(enc_body(&[], &pad));
                func_tys[4 + k as usize] = 0;
            }
            wasm_module(&[
                type_sec(&[(&[0x7f], &[0x7f])]),
                func_sec(&func_tys),
                export_sec(&[("outer", 0, 3), ("pad", 0, 4)]),
                code_sec(&bodies),
            ])
        };
        let tr_root = crate::build::create_fresh_test_root("wtime-aot-x64-inc-trans-flip");
        let opts_tr_inc = X64CompileOptions {
            inc_cache_dir: Some(tr_root.0.clone()),
            ..opts_inc.clone()
        };
        let w_tr1 = build_transitive_flip(false);
        let w_tr2 = build_transitive_flip(true);
        assert_eq!(
            compile_wasm_to_x64_so(&w_tr1, &opts_tr_inc).unwrap(),
            compile_wasm_to_x64_so(&w_tr1, &opts_cold).unwrap()
        );
        assert_eq!(
            compile_wasm_to_x64_so(&w_tr2, &opts_tr_inc).unwrap(),
            compile_wasm_to_x64_so(&w_tr2, &opts_cold).unwrap(),
            "transitive post-compaction was_inlinable flip must match cold build bit-for-bit"
        );

        // 3f. Sequential equal-size guarded-LICM loops (with bb0 parameter numerators so guarded
        //     LICM actually fires on loop 1 while loop 2's preheader collides with loop 1's exit!)
        //     must compile deterministically across runs.
        let mut seq_loops = Vec::new();
        // Params: 0 = num1, 1 = num2, 2 = n; Locals: 3 = i, 4 = acc, 5 = j
        // Loop 1: for i=0..n { acc += num1 /u n }
        seq_loops.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        seq_loops.extend_from_slice(&[0x20, 3, 0x20, 2, 0x4f, 0x0d, 1]);
        seq_loops.extend_from_slice(&[0x20, 4, 0x20, 0, 0x20, 2, 0x6e, 0x6a, 0x21, 4]);
        seq_loops.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b]);
        // Loop 2 (same block count!): for j=0..n { acc += num2 /u n }
        seq_loops.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        seq_loops.extend_from_slice(&[0x20, 5, 0x20, 2, 0x4f, 0x0d, 1]);
        seq_loops.extend_from_slice(&[0x20, 4, 0x20, 1, 0x20, 2, 0x6e, 0x6a, 0x21, 4]);
        seq_loops.extend_from_slice(&[0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b, 0x0b]);
        seq_loops.extend_from_slice(&[0x20, 4]);
        let w_seq = wasm_module(&[
            type_sec(&[(&[0x7f, 0x7f, 0x7f], &[0x7f])]),
            func_sec(&[0]),
            export_sec(&[("seq", 0, 0)]),
            code_sec(&[enc_body(&[(3, 0x7f)], &seq_loops)]),
        ]);
        let ref_so = compile_wasm_to_x64_so(&w_seq, &opts_cold).unwrap();
        for _ in 0..8 {
            assert_eq!(
                compile_wasm_to_x64_so(&w_seq, &opts_cold).unwrap(),
                ref_so,
                "equal-size sequential guarded LICM loops must be 100% deterministic"
            );
        }

        // 3g. Hardening invariants:
        //     - `CfgDom::dominates` returns `false` on identical invalid/out-of-range IDs.
        //     - `sweep_stale_tmp_files` never removes non-staging files like `tmp.notes`.
        //     - High-alternation cross-block CFG triggering `MAX_SEGS_PER_VAL` fallback passes `verify_alloc`.
        {
            let val =
                wtime_validate::validate(&w_seq, &x64_validate_features(), &x64_validate_limits())
                    .unwrap();
            let dec = val.decoded();
            let module = admit_x64_module(dec).unwrap();
            let mut ir = lower_wasm_to_ir(dec, &module, 0).unwrap();
            let dom = opt::rebuild_cfg_and_prune(&mut ir, None).unwrap();
            assert!(
                !dom.dominates(9999, 9999),
                "dominates must return false for identical OOB block IDs"
            );

            // Exercise `sweep_stale_tmp_files_with_cutoff` directly on both a non-staging file
            // (`tmp.notes`, must survive) and a staging file (`tmp.<pid>.<seq>`, must be deleted).
            let x64_inc = tr_root.0.join("x64-inc");
            let notes = x64_inc.join("tmp.notes");
            let stale = x64_inc.join("tmp.999999.0");
            std::fs::write(&notes, b"keep").unwrap();
            std::fs::write(&stale, b"stale").unwrap();
            super::inc_cache::sweep_stale_tmp_files_with_cutoff(
                &x64_inc,
                std::time::Duration::ZERO,
            );
            assert!(
                notes.exists(),
                "sweep must not delete non-staging tmp.notes"
            );
            assert!(
                !stale.exists(),
                "sweep must delete stale staging tmp.<pid>.<seq> file"
            );
            let _ = std::fs::remove_file(&notes);

            // Build a synthetic CFG whose RPO is `[0, 1, 2, 3, ..., 2*N]` where `Val(0)` is live
            // only in even blocks (`0, 2, ..., 2*N`) and dead in every odd block (`1, 3, ..., 2*N-1`).
            // Odd block `1` keeps 9 non-rematerializable GP values (`Val(1)` + `t0..t7`) live
            // simultaneously (= all 9 default GP regs):
            // - At `N = 10` (11 disjoint segments <= `MAX_SEGS_PER_VAL = 64`), exact live-range
            //   holes let one of block `1`'s 9 values reuse `Val(0)`'s GP register.
            // - At `N = 80` (81 disjoint segments > `MAX_SEGS_PER_VAL = 64`), `Val(0)` triggers
            //   `cb_seg_overflow` and falls back to its conservative full hull, forcing `Val(0)`'s
            //   location to stay disjoint from all 9 simultaneously live values in block `1`.
            let build_alt_ir = |pairs: u32| -> (super::ir::IrFunc, Vec<super::ir::Val>) {
                use super::ir::{
                    Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
                };
                let mut ir = IrFunc {
                    func_index: 0,
                    params: vec![Val(0), Val(1)],
                    result_tys: vec![Ty::I32],
                    val_tys: vec![Ty::I32, Ty::I32],
                    blocks: Vec::with_capacity((2 * pairs + 1) as usize),
                    val_pool: vec![Val(0), Val(1)],
                    v128_consts: Vec::new(),
                    br_tables: Vec::new(),
                    needs_stack_check: false,
                    elided_callee_stack_bytes: 0,
                    memory64: false,
                    context_switching_funcs: None,
                    uses_gc: false,
                    val_ref_kinds: Vec::new(),
                    early_pruned: 0,
                    wide_chains: Vec::new(),
                    outer_simd_loops: Vec::new(),
                };
                let empty = ValRange { start: 0, len: 0 };
                let ret_v0 = ValRange { start: 0, len: 1 };
                let ret_v1 = ValRange { start: 1, len: 1 };
                let mut hole_live = vec![Val(1)];
                for i in 0..pairs {
                    ir.blocks.push(Block {
                        params: if i == 0 {
                            vec![Val(0), Val(1)]
                        } else {
                            Vec::new()
                        },
                        insts: Vec::new(),
                        term: Term::BranchIf {
                            cond: Val(1),
                            then_bb: BlockId(2 * i + 2),
                            then_args: empty,
                            else_bb: BlockId(2 * i + 1),
                            else_args: empty,
                        },
                        is_loop_header: false,
                        preds: if i == 0 { 0 } else { 1 },
                    });
                    if i == 0 {
                        let mut insts = Vec::with_capacity(16);
                        let mut prev = Val(1);
                        let mut prev2 = Val(1);
                        let mut temps = Vec::with_capacity(8);
                        for _ in 0..8 {
                            let t = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(t),
                                op: Op::I32Bin(IntBinOp::Add, prev2, prev),
                            });
                            temps.push(t);
                            hole_live.push(t);
                            prev2 = prev;
                            prev = t;
                        }
                        let mut acc = Val(1);
                        for &t in &temps {
                            let next = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(next),
                                op: Op::I32Bin(IntBinOp::Xor, acc, t),
                            });
                            acc = next;
                        }
                        let ret_acc = ir.push_pool(&[acc]).unwrap();
                        ir.blocks.push(Block {
                            params: Vec::new(),
                            insts,
                            term: Term::Return { vals: ret_acc },
                            is_loop_header: false,
                            preds: 1,
                        });
                    } else {
                        ir.blocks.push(Block {
                            params: Vec::new(),
                            insts: Vec::new(),
                            term: Term::Return { vals: ret_v1 },
                            is_loop_header: false,
                            preds: 1,
                        });
                    }
                }
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: Vec::new(),
                    term: Term::Return { vals: ret_v0 },
                    is_loop_header: false,
                    preds: 1,
                });
                (ir, hole_live)
            };

            let (ir_holes, hole_live_small) = build_alt_ir(10);
            let alloc_holes = super::regalloc::allocate(&ir_holes).unwrap();
            super::verify::verify_alloc(&ir_holes, &alloc_holes).unwrap();
            assert!(
                hole_live_small
                    .iter()
                    .any(|&v| alloc_holes.locs[v.0 as usize] == alloc_holes.locs[0]),
                "with 11 <= 64 segments, exact live-range hole in block 1 should allow reusing Val(0)'s register"
            );

            let (ir_overflow, hole_live_big) = build_alt_ir(80);
            let alloc_overflow = super::regalloc::allocate(&ir_overflow).unwrap();
            super::verify::verify_alloc(&ir_overflow, &alloc_overflow).unwrap();
            assert!(
                hole_live_big
                    .iter()
                    .all(|&v| alloc_overflow.locs[v.0 as usize] != alloc_overflow.locs[0]),
                "with 81 > 64 segments, Val(0) must fall back to its conservative full hull across block 1"
            );
        }
    }
}

#[test]
fn stage4_hills_ir_loop_versioning_short_circuit_and_parallel_admit() {
    use super::ir::{Op, Term};

    // 1. `image_filter.wasm` fixture: verify `version_checked_counted_loops` emits checked fast
    //    loops with folded `+4096` offset, and both `verify_ir` and `verify_alloc` pass!
    let img_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm");
    let img_wasm = std::fs::read(&img_path).expect("read image_filter.wasm");
    let val = wtime_validate::validate(
        &img_wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, 1).unwrap();
    let eff = super::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
    super::verify::verify_ir(&ir, &module).unwrap();
    let alloc = super::regalloc::allocate(&ir).unwrap();
    super::verify::verify_alloc(&ir, &alloc).unwrap();
    let has_folded_checked_load = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|ins| {
            matches!(
                ins.op,
                Op::Load {
                    offset: 4096,
                    checked: true,
                    ..
                }
            )
        })
    });
    let has_folded_checked_store = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|ins| {
            matches!(
                ins.op,
                Op::Store {
                    offset: 4096,
                    checked: true,
                    ..
                }
            )
        })
    });
    assert!(
        has_folded_checked_load && has_folded_checked_store,
        "image_filter must version both counted loops with checked=true and folded +4096 offset"
    );

    // 2. `graph_bfs.wasm` fixture: verify `split_short_circuit_branches` eliminated `Or` before
    //    `BranchIf` in `run` (after inlining `$edge`) and passes IR/alloc verification.
    let bfs_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm");
    let bfs_wasm = std::fs::read(&bfs_path).expect("read graph_bfs.wasm");
    let val_bfs = wtime_validate::validate(
        &bfs_wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let mod_bfs = super::module::admit_x64_module(val_bfs.decoded()).unwrap();
    let mut irs_bfs: Vec<_> = (0..val_bfs.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val_bfs.decoded(), &mod_bfs, bi).unwrap())
        .collect();
    super::opt::inline_small_helpers(&mut irs_bfs, &mod_bfs, None).unwrap();
    let eff_bfs = super::opt::compute_module_effects(&irs_bfs, &mod_bfs, None).unwrap();
    super::opt::optimize_func_stage2(&mut irs_bfs[2], &mod_bfs, &eff_bfs, None).unwrap();
    super::verify::verify_ir(&irs_bfs[2], &mod_bfs).unwrap();
    let alloc_bfs = super::regalloc::allocate(&irs_bfs[2]).unwrap();
    super::verify::verify_alloc(&irs_bfs[2], &alloc_bfs).unwrap();
    let has_or_inst = irs_bfs[2].blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|ins| matches!(ins.op, Op::I32Bin(super::ir::IntBinOp::Or, _, _)))
    });
    assert!(
        !has_or_inst,
        "graph_bfs `Or(eq1, eq2)` branch must be split into short-circuit CmpBranch"
    );
    let cmp_branches = irs_bfs[2]
        .blocks
        .iter()
        .filter(|bb| matches!(bb.term, Term::CmpBranch { .. }))
        .count();
    assert!(
        cmp_branches >= 4,
        "expected short-circuit CmpBranch fusion in graph_bfs (got {cmp_branches})"
    );

    // 3. Parallel `admit_x64_module_with_budget` (>= 256 functions) + incremental cache parity on
    //    both unchanged-callees/effects edit AND changed-callees/effects edit.
    let build_big = |edit_kind: u8| -> Vec<u8> {
        let n_fns = 300usize;
        let mut func_types = vec![0u8; n_fns];
        func_types[0] = 0;
        let mut bodies = Vec::with_capacity(n_fns);
        for i in 0..n_fns {
            let body = if i == 0 {
                match edit_kind {
                    0 => vec![0x20, 0, 0x41, 1, 0x6a], // x + 1
                    1 => vec![0x20, 0, 0x41, 2, 0x6a], // x + 2 (same callees & effects -> fast path!)
                    _ => vec![0x20, 0, 0x41, 0, 0x20, 0, 0x36, 2, 0, 0x41, 3, 0x6a], // writes mem!
                }
            } else if i == 150 {
                // call_indirect via table 1
                vec![0x20, 0, 0x20, 0, 0x11, 0, 1]
            } else if i == 290 {
                // call_indirect via table 0
                vec![0x20, 0, 0x20, 0, 0x11, 0, 0]
            } else {
                // call f0(x) + i
                let mut b = vec![0x20, 0, 0x10, 0, 0x41];
                leb_i32(&mut b, (i & 31) as i32);
                b.push(0x6a);
                b
            };
            bodies.push(enc_body(&[], &body));
        }
        let mut fsec = Vec::new();
        leb_u32(&mut fsec, n_fns as u32);
        fsec.extend_from_slice(&func_types);
        let mut csec = Vec::new();
        leb_u32(&mut csec, n_fns as u32);
        for b in bodies {
            csec.extend_from_slice(&b);
        }
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            section(3, &fsec),
            section(4, &[2, 0x70, 0x01, 1, 1, 0x70, 0x01, 1, 1]),
            section(5, &[1, 0x01, 1, 1]),
            export_sec(&[("f0", 0, 0), ("f150", 0, 150), ("f290", 0, 290)]),
            section(
                9,
                &[
                    2, 0x00, 0x41, 0, 0x0b, 1, 0, 0x02, 1, 0x41, 0, 0x0b, 0x00, 1, 0,
                ],
            ),
            section(10, &csec),
        ])
    };
    let root = crate::build::create_fresh_test_root("wtime-aot-stage4-big");
    let opts_inc = X64CompileOptions {
        jobs: 4,
        opt: true,
        verify: true,
        inc_cache_dir: Some(root.0.clone()),
        cache_key_salt: Some([0x5au8; 32]),
        ..Default::default()
    };
    let opts_cold = X64CompileOptions {
        inc_cache_dir: None,
        ..opts_inc.clone()
    };
    for edit_kind in [0u8, 1, 2] {
        let w = build_big(edit_kind);
        let so_inc = compile_wasm_to_x64_so(&w, &opts_inc).unwrap();
        let so_cold = compile_wasm_to_x64_so(&w, &opts_cold).unwrap();
        assert_eq!(
            so_inc, so_cold,
            "300-fn parallel admit + inc cache parity failed on edit_kind={edit_kind}"
        );
    }
}

#[test]
fn stage5_wave2_rotation_alignment_memcopy_forward_and_inc_v6() {
    use super::asm::{Asm, Cond, Gp, RelocTarget};
    use super::ir::{Op, StoreKind, Term};
    use super::opt;

    // 1. `graph_bfs.wasm` + `image_filter.wasm`: verify loop rotation turns top-tested loops into
    //    bottom-tested loops (`is_loop_header` blocks contain actual loop work) and hot-fallthrough
    //    layout keeps loop latches contiguous while sinking cold side bodies.
    {
        let bfs_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm");
        let bfs_wasm = std::fs::read(&bfs_path).expect("read graph_bfs.wasm");
        let val = wtime_validate::validate(
            &bfs_wasm,
            &super::module::x64_validate_features(),
            &super::module::x64_validate_limits(),
        )
        .unwrap();
        let module = super::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..val.decoded().code.len())
            .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
        opt::optimize_func_stage2(&mut irs[2], &module, &eff, None).unwrap();
        verify_ir(&irs[2], &module).unwrap();
        let alloc = super::regalloc::allocate(&irs[2]).unwrap();
        verify_alloc(&irs[2], &alloc).unwrap();

        let inner_hdr_oi = alloc
            .block_order
            .iter()
            .position(|&b| {
                let bb = &irs[2].blocks[b as usize];
                bb.is_loop_header
                    && matches!(bb.term, Term::CmpBranch { .. })
                    && bb.insts.is_empty()
            })
            .expect("expected rotated inner loop header in graph_bfs");
        let next_b = alloc.block_order[inner_hdr_oi + 1];
        let next_has_store = irs[2].blocks[next_b as usize]
            .insts
            .iter()
            .any(|ins| matches!(ins.op, Op::Store { .. }));
        assert!(
            !next_has_store,
            "hot-fallthrough layout must sink store-heavy `hit` block out of line after inner loop latch"
        );
    }
    {
        let img_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm");
        let img_wasm = std::fs::read(&img_path).expect("read image_filter.wasm");
        let val = wtime_validate::validate(
            &img_wasm,
            &super::module::x64_validate_features(),
            &super::module::x64_validate_limits(),
        )
        .unwrap();
        let module = super::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..val.decoded().code.len())
            .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
        opt::optimize_func_stage2(&mut irs[1], &module, &eff, None).unwrap();
        verify_ir(&irs[1], &module).unwrap();
        let alloc = super::regalloc::allocate(&irs[1]).unwrap();
        verify_alloc(&irs[1], &alloc).unwrap();

        let fast_rotated_hdrs = irs[1]
            .blocks
            .iter()
            .filter(|bb| {
                bb.is_loop_header
                    && bb.insts.iter().any(|ins| {
                        matches!(
                            ins.op,
                            Op::Load { checked: true, .. } | Op::Store { checked: true, .. }
                        )
                    })
            })
            .count();
        assert!(
            fast_rotated_hdrs >= 2,
            "both fast versioned loops in image_filter must rotate (got {fast_rotated_hdrs})"
        );
    }

    // 2. `Asm::mark_align16`: verify exact 16-byte alignment, relocation offset preservation across
    //    NOP padding, and safe skipping when padding would overflow a crossing `rel8` branch.
    {
        let mut a = Asm::new();
        let lbl_loop = a.new_label();
        let lbl_exit = a.new_label();
        a.nop(); // 1 B -> call at 1..6 (`next_ip_off == 6`)
        a.call_reloc(RelocTarget::Func(0));
        let pre_reloc_patch = a.relocs[0].patch_off;
        let pre_reloc_next = a.relocs[0].next_ip_off;
        a.mark_align16(lbl_loop);
        a.bind(lbl_loop);
        a.call_reloc(RelocTarget::Func(1));
        let post_reloc_orig_patch = a.relocs[1].patch_off;
        a.cmp_ri(false, Gp::Rax, 0);
        a.jcc(Cond::E, lbl_exit);
        a.jmp(lbl_loop);
        a.bind(lbl_exit);
        a.ret();
        a.finish_labels().unwrap();

        assert_eq!(
            a.relocs[0].patch_off, pre_reloc_patch,
            "reloc ending right before aligned label must keep patch_off unshifted"
        );
        assert_eq!(
            a.relocs[0].next_ip_off, pre_reloc_next,
            "reloc ending right before aligned label must keep next_ip_off unshifted"
        );
        assert_eq!(
            a.relocs[1].patch_off,
            post_reloc_orig_patch + 10,
            "reloc starting at aligned label must shift forward by exact NOP pad (10 B)"
        );
        assert_eq!(
            (a.relocs[1].patch_off - 1) & 15,
            0,
            "aligned loop header start must sit on an exact 16-byte boundary"
        );
    }
    {
        // `rel8` / `align16` boundary safety: forward `jcc` crosses a misaligned `align16` label
        // with displacement `+124`; keeping it `rel32` preserves 16-byte alignment of `lbl_mid`
        // without overflowing `i8` (1 B nop + 6 B `je rel32` + 9 B align pad => `lbl_mid` at 16,
        // displacement `+133` to `lbl_far`).
        let mut a = Asm::new();
        let lbl_mid = a.new_label();
        let lbl_far = a.new_label();
        a.nop();
        a.jcc(Cond::E, lbl_far);
        a.mark_align16(lbl_mid);
        a.bind(lbl_mid);
        for _ in 0..124 {
            a.nop();
        }
        a.bind(lbl_far);
        a.ret();
        a.finish_labels().unwrap();
        assert_eq!(
            &a.code[1..3],
            &[0x0f, 0x84],
            "crossing jcc near +127 B must stay je rel32 to preserve align16 headroom"
        );
        let disp = i32::from_le_bytes(a.code[3..7].try_into().unwrap());
        assert_eq!(
            disp, 133,
            "je rel32 displacement must include the exact 9 B alignment pad (+133)"
        );
    }

    // 3. `MemCopyConst` store-to-load forwarding + checked-store offset folding in counted loops.
    {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        body.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]);
        body.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x21, 2]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 0, 0x21, 3]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 8, 0x21, 4]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 16, 0x21, 5]);
        body.extend_from_slice(&[0x20, 2, 0x2b, 3, 24, 0x21, 6]);
        body.extend_from_slice(&[0x20, 2, 0x20, 3, 0x20, 5, 0xa0, 0x39, 3, 0]);
        body.extend_from_slice(&[0x20, 2, 0x20, 4, 0x20, 6, 0xa0, 0x39, 3, 8]);
        body.extend_from_slice(&[0x20, 2, 0x41]);
        leb_i32(&mut body, 4096);
        body.extend_from_slice(&[0x6a, 0x20, 2, 0x41, 32, 0xfc, 0x0a, 0, 0]);
        body.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
        let wasm = wasm_module(&[
            type_sec(&[(&[0x7f], &[])]),
            func_sec(&[0]),
            section(5, &[1, 0x01, 2, 2]),
            export_sec(&[("f", 0, 0)]),
            code_sec(&[enc_body(&[(2, 0x7f), (4, 0x7c)], &body)]),
        ]);
        let val = wtime_validate::validate(
            &wasm,
            &super::module::x64_validate_features(),
            &super::module::x64_validate_limits(),
        )
        .unwrap();
        let module = super::module::admit_x64_module(val.decoded()).unwrap();
        let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
        let eff = opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
        opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
        verify_ir(&ir, &module).unwrap();

        let has_memcopy = ir.blocks.iter().any(|b| {
            b.insts
                .iter()
                .any(|ins| matches!(ins.op, Op::MemCopyConst { .. }))
        });
        assert!(
            !has_memcopy,
            "fully register-resident 32B MemCopyConst must be forwarded to direct checked f64 stores"
        );
        let folded_dest_bytes: usize = ir
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .map(|ins| match ins.op {
                Op::Store {
                    kind: StoreKind::F64,
                    offset: 4096 | 4104 | 4112 | 4120,
                    checked: true,
                    ..
                } => 8,
                Op::Store {
                    kind: StoreKind::V128,
                    offset: 4096 | 4112,
                    checked: true,
                    ..
                } => 16,
                _ => 0,
            })
            .sum();
        assert!(
            folded_dest_bytes >= 32,
            "forwarded f64/v128 stores must fold +4096 base offset (got {folded_dest_bytes} bytes)"
        );
        let has_bce_free_loop = ir.blocks.iter().any(|b| {
            b.is_loop_header
                && b.insts.iter().any(|ins| {
                    matches!(
                        ins.op,
                        Op::Store {
                            kind: StoreKind::F64 | StoreKind::V128,
                            offset: 4096,
                            checked: true,
                            ..
                        }
                    )
                })
                && !b
                    .insts
                    .iter()
                    .any(|ins| matches!(ins.op, Op::BoundsCheck { .. }))
        });
        assert!(
            has_bce_free_loop,
            "versioned rotated fast loop must have folded f64/v128 stores with zero BoundsChecks"
        );
    }

    // 4. `inc_cache` v6 offset-table integrity hardening: crafted malformed offset tables and
    //    trailing bytes inside an entry slice must all be rejected cleanly with `None`.
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-inc-v6-hardening");
        let w = wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&[0, 0]),
            code_sec(&[
                enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]),
                enc_body(&[], &[0x20, 0, 0x41, 2, 0x6a]),
            ]),
        ]);
        let opts = X64CompileOptions {
            opt: true,
            inc_cache_dir: Some(root.0.clone()),
            cache_key_salt: Some([0x77u8; 32]),
            ..Default::default()
        };
        let expected_so = compile_wasm_to_x64_so(&w, &opts).unwrap();
        let inc_dir = root.0.join("x64-inc");
        let bin_path = std::fs::read_dir(&inc_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "bin"))
            .expect("v6 cache file");
        let orig = std::fs::read(&bin_path).unwrap();
        let orig_payload = &orig[..orig.len() - 32];
        let abi: [u8; 32] = orig_payload[12..44].try_into().unwrap();
        let entries_base = 53 + 3 * 4;
        let off1 = u32::from_le_bytes(orig_payload[53 + 4..53 + 8].try_into().unwrap());
        let off2 = u32::from_le_bytes(orig_payload[53 + 8..53 + 12].try_into().unwrap());
        let bh0: [u8; 32] = orig_payload[entries_base..entries_base + 32]
            .try_into()
            .unwrap();
        let bh1: [u8; 32] = orig_payload
            [entries_base + off1 as usize..entries_base + off1 as usize + 32]
            .try_into()
            .unwrap();
        let bhs = [bh0, bh1];

        let sign = |p: &[u8]| -> Vec<u8> {
            let mut out = p.to_vec();
            let sum = super::inc_cache::parallel_payload_digest(p).unwrap();
            out.extend_from_slice(&sum);
            out
        };

        assert!(
            super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_some(),
            "valid v6 cache file must load"
        );

        // Case A: non-zero `offsets[0]`
        {
            let mut p = orig_payload.to_vec();
            p[53..57].copy_from_slice(&4u32.to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "non-zero offsets[0] must be rejected"
            );
        }
        // Case B: non-monotonic offsets (`offsets[1] > offsets[2]`)
        {
            let mut p = orig_payload.to_vec();
            p[57..61].copy_from_slice(&(off2 + 4).to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "non-monotonic offset table must be rejected"
            );
        }
        // Case C: `offsets[n_defs]` != `entries.len()`
        {
            let mut p = orig_payload.to_vec();
            p[61..65].copy_from_slice(&(off2 - 1).to_le_bytes());
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "mismatched final offset must be rejected"
            );
        }
        // Case D: truncated offset table
        {
            let p = orig_payload[..57].to_vec();
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "truncated offset table must be rejected"
            );
        }
        // Case E: extra trailing byte inside entry 0's slice
        {
            let mut p = orig_payload[..entries_base].to_vec();
            p[57..61].copy_from_slice(&(off1 + 1).to_le_bytes());
            p[61..65].copy_from_slice(&(off2 + 1).to_le_bytes());
            p.extend_from_slice(&orig_payload[entries_base..entries_base + off1 as usize]);
            p.push(0u8);
            p.extend_from_slice(&orig_payload[entries_base + off1 as usize..]);
            std::fs::write(&bin_path, sign(&p)).unwrap();
            assert!(
                super::inc_cache::load_inc_cache(&root.0, &abi, 0, 2, 0, 4096, &bhs).is_none(),
                "trailing byte inside v6 entry slice must be rejected"
            );
        }
        assert_eq!(compile_wasm_to_x64_so(&w, &opts).unwrap(), expected_so);
    }
}

#[test]
fn stage6_graph_bfs_ir_and_narrowing_check() {
    let wasm = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/graph_bfs.wasm"
    ))
    .expect("read graph_bfs.wasm");
    let val = wtime_validate::validate(
        &wasm,
        &super::x64_validate_features(),
        &super::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs = Vec::new();
    for bi in 0..val.decoded().code.len() {
        let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap();
        super::opt::prune_early_block_params(&mut ir, None).unwrap();
        irs.push(ir);
    }
    super::opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let effects = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    let mut ir = irs[2].clone();
    super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
    super::verify::verify_ir(&ir, &module).unwrap();
    // Sparse equality-filtered loop narrowing must eliminate the `v == k1 || v == k2` scan loop
    // in `graph_bfs::run` and emit branchless `CmpSelect` min/max preheader ordering!
    let has_cmp_select = ir.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|ins| matches!(ins.op, super::ir::Op::CmpSelect { .. }))
    });
    assert!(
        has_cmp_select,
        "graph_bfs::run must narrow the equality-filtered inner scan loop"
    );
}

/// Shared Wasm module exercising ALL 20 relaxed SIMD opcodes (`0xfd 0x100..=0x113`).
pub(crate) fn build_relaxed_simd_test_wasm() -> Vec<u8> {
    // f0(case: i32) -> i32: populates 3 v128 inputs at mem[0..48] depending on `case`,
    // executes all 20 relaxed SIMD ops storing each 16-byte output to mem[64 + k*16],
    // and returns a folded i32 checksum over bytes 64..384.
    let mut b = Vec::new();
    let vconst = |out: &mut Vec<u8>, bytes: [u8; 16]| {
        out.extend_from_slice(&[0xfd, 0x0c]);
        out.extend_from_slice(&bytes);
    };
    let f32x4 = |a: f32, b: f32, c: f32, d: f32| -> [u8; 16] {
        let mut r = [0u8; 16];
        r[0..4].copy_from_slice(&a.to_bits().to_le_bytes());
        r[4..8].copy_from_slice(&b.to_bits().to_le_bytes());
        r[8..12].copy_from_slice(&c.to_bits().to_le_bytes());
        r[12..16].copy_from_slice(&d.to_bits().to_le_bytes());
        r
    };
    let f64x2 = |a: f64, b: f64| -> [u8; 16] {
        let mut r = [0u8; 16];
        r[0..8].copy_from_slice(&a.to_bits().to_le_bytes());
        r[8..16].copy_from_slice(&b.to_bits().to_le_bytes());
        r
    };
    // Locals: 1=a(v128), 2=b(v128), 3=c(v128), 4=i(i32), 5=acc(i32)
    // Select input triple based on `case` (0 = general/subnormal/dot, 1 = NaN/neg-zero/OOB-swizzle/sat-trunc, 2 = -128*i7/-128 extreme & non-canonical laneselect).
    // if case == 0
    b.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]);
    vconst(&mut b, f32x4(1.5, -2.25, 0.125, 100.75));
    b.extend_from_slice(&[0x21, 1]);
    vconst(&mut b, f32x4(-3.0, 4.5, 16.0, -0.5));
    b.extend_from_slice(&[0x21, 2]);
    vconst(&mut b, f32x4(0.25, -1.0, 1.0e-6, 42.0));
    b.extend_from_slice(&[0x21, 3]);
    b.push(0x05); // else
    // if case == 1
    b.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40]);
    vconst(&mut b, f64x2(-0.0, f64::NAN));
    b.extend_from_slice(&[0x21, 1]);
    vconst(&mut b, f64x2(0.0, 1.0e30));
    b.extend_from_slice(&[0x21, 2]);
    vconst(
        &mut b,
        [
            0, 15, 16, 127, 128, 255, 3, 7, 1, 2, 3, 4, 0x5a, 0xff, 0x00, 0x80,
        ],
    );
    b.extend_from_slice(&[0x21, 3]);
    b.push(0x05); // else (case >= 2)
    vconst(
        &mut b,
        [
            0x80, 0x7f, 0x80, 0x80, 0xff, 0x01, 0x7f, 0x80, 0xfe, 0x02, 0x80, 0x7f, 0x40, 0xc0,
            0x00, 0xff,
        ],
    );
    b.extend_from_slice(&[0x21, 1]);
    vconst(
        &mut b,
        [
            0x7f, 0x7f, 0x80, 0x80, 0x01, 0x7f, 0x7f, 0x80, 0x02, 0x7e, 0x7f, 0x7f, 0x10, 0x7f,
            0x7f, 0x01,
        ],
    );
    b.extend_from_slice(&[0x21, 2]);
    vconst(
        &mut b,
        [
            0x5a, 0xff, 0x00, 0x80, 0x00, 0xff, 0xff, 0x00, 0xa5, 0x00, 0xff, 0x7f, 0x80, 0x00,
            0xff, 0x00,
        ],
    );
    b.extend_from_slice(&[0x21, 3]);
    b.extend_from_slice(&[0x0b, 0x0b]);

    let emit_store = |out: &mut Vec<u8>, slot: u32, op_sub: u8, arity: u8| {
        out.push(0x41);
        leb_i32(out, (64 + slot * 16) as i32);
        out.extend_from_slice(&[0x20, 1]);
        if arity >= 2 {
            out.extend_from_slice(&[0x20, 2]);
        }
        if arity >= 3 {
            out.extend_from_slice(&[0x20, 3]);
        }
        // Relaxed SIMD opcodes 0x100..=0x113 encode as `0xfd, 0x80 + (sub), 0x02`.
        out.extend_from_slice(&[0xfd, 0x80 | op_sub, 0x02]);
        // Wasm 3.0 Relaxed SIMD leaves NaN sign/payload bits non-deterministic across x86-64 `vfnmadd`
        // and ARM64 `fmls` / Rust `mul_add`; canonicalize NaN lanes while keeping every finite,
        // subnormal, ±0.0, and ±Inf lane 100% bit-exact.
        if matches!(op_sub, 5..=8) {
            // local 6 = v; bitselect(v, qNaN, v == v)
            out.extend_from_slice(&[0x22, 6]); // local.tee 6
            if op_sub <= 6 {
                vconst(out, f32x4(f32::NAN, f32::NAN, f32::NAN, f32::NAN));
                out.extend_from_slice(&[0x20, 6, 0x20, 6, 0xfd, 0x41]); // f32x4.eq
            } else {
                vconst(out, f64x2(f64::NAN, f64::NAN));
                out.extend_from_slice(&[0x20, 6, 0x20, 6, 0xfd, 0x47]); // f64x2.eq
            }
            out.extend_from_slice(&[0xfd, 0x52]); // v128.bitselect
        }
        // v128.store align=4 offset=0
        out.extend_from_slice(&[0xfd, 0x0b, 0x04, 0x00]);
    };
    let arities: [u8; 20] = [
        2, // 0x100 i8x16.relaxed_swizzle
        1, // 0x101 i32x4.relaxed_trunc_f32x4_s
        1, // 0x102 i32x4.relaxed_trunc_f32x4_u
        1, // 0x103 i32x4.relaxed_trunc_f64x2_s_zero
        1, // 0x104 i32x4.relaxed_trunc_f64x2_u_zero
        3, // 0x105 f32x4.relaxed_madd
        3, // 0x106 f32x4.relaxed_nmadd
        3, // 0x107 f64x2.relaxed_madd
        3, // 0x108 f64x2.relaxed_nmadd
        3, // 0x109 i8x16.relaxed_laneselect
        3, // 0x10a i16x8.relaxed_laneselect
        3, // 0x10b i32x4.relaxed_laneselect
        3, // 0x10c i64x2.relaxed_laneselect
        2, // 0x10d f32x4.relaxed_min
        2, // 0x10e f32x4.relaxed_max
        2, // 0x10f f64x2.relaxed_min
        2, // 0x110 f64x2.relaxed_max
        2, // 0x111 i16x8.relaxed_q15mulr_s
        2, // 0x112 i16x8.relaxed_dot_i8x16_i7x16_s
        3, // 0x113 i32x4.relaxed_dot_i8x16_i7x16_add_s
    ];
    for (k, &ar) in arities.iter().enumerate() {
        emit_store(&mut b, k as u32, k as u8, ar);
    }
    // Fold bytes 64..384 (80 i32 words) into checksum acc.
    b.extend_from_slice(&[0x41, 64, 0x21, 4, 0x41, 0, 0x21, 5]);
    b.extend_from_slice(&[0x03, 0x40]); // loop
    b.extend_from_slice(&[0x20, 5, 0x41]);
    leb_i32(&mut b, 31);
    b.extend_from_slice(&[0x6c, 0x20, 4, 0x28, 2, 0, 0x73, 0x21, 5]);
    b.extend_from_slice(&[0x20, 4, 0x41, 4, 0x6a, 0x22, 4, 0x41]);
    leb_i32(&mut b, 384);
    b.extend_from_slice(&[0x49, 0x0d, 0, 0x0b, 0x20, 5]);

    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("blot:memory", 2, 0), ("test_relaxed", 0, 0)]),
        code_sec(&[enc_body(&[(3, 0x7b), (2, 0x7f), (1, 0x7b)], &b)]),
    ])
}

/// Shared Wasm module exercising `return_call` (0x12) and `return_call_indirect` (0x13):
/// O(1)-stack deep mutual recursion, high-arity stack args (same-arity O(1) AND growing-arity
/// fallback), multi-value overflow return buffers, and indirect call traps.
pub(crate) fn build_tail_call_test_wasm() -> Vec<u8> {
    let ten_i64 = [0x7e; 10];
    let hi_params = [
        0x7f, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e, 0x7e,
    ];
    // Types:
    // 0: (i32) -> (i32)
    // 1: (i32, i64 x 10) -> (i64)
    // 2: (i32) -> (i64)
    // 3: (i64) -> (i64 x 10)
    // 4: (i64) -> (i64)
    // 5: (i32) -> (i64 x 10)
    // 6: (i32, i64 x 10) -> (i64 x 10)
    // 7: () -> ()
    let tsec = type_sec(&[
        (&[0x7f], &[0x7f]),
        (&hi_params, &[0x7e]),
        (&[0x7f], &[0x7e]),
        (&[0x7e], &ten_i64),
        (&[0x7e], &[0x7e]),
        (&[0x7f], &ten_i64),
        (&hi_params, &ten_i64),
        (&[], &[]),
    ]);
    // Functions:
    // 0: even (type 0)
    // 1: odd (type 0)
    // 2: even_ind (type 0)
    // 3: odd_ind (type 0)
    // 4: sum_hi_arity (type 1)
    // 5: grow_arity_entry (type 2)
    // 6: leaf_multiret (type 3)
    // 7: tail_multiret (type 3)
    // 8: check_multiret (type 4)
    // 9: leaf_multiret_hi (type 6)
    // 10: grow_multiret_helper (type 5)
    // 11: grow_multiret_caller (type 2)
    // 12: bad_sig (type 7)
    // 13: ind_trap (type 0)
    let fsec = func_sec(&[0, 0, 0, 0, 1, 2, 3, 3, 4, 6, 5, 2, 7, 0]);
    // Table 0: 6 funcref slots; active elem at 0: [2, 3, 4, 6, 12] (slot 5 is null!).
    let tbl_p = vec![1, 0x70, 0x00, 6];
    let elem_p = vec![1, 0x00, 0x41, 0x00, 0x0b, 5, 2, 3, 4, 6, 12];

    // f0: even(n) = if n == 0 { 1 } else { return_call odd(n - 1) }
    let f0 = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 1, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x12, 1, 0x0b,
    ];
    // f1: odd(n) = if n == 0 { 0 } else { return_call even(n - 1) }
    let f1 = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x12, 0, 0x0b,
    ];
    // f2: even_ind(n) = if n == 0 { 1 } else { return_call_indirect type 0 table 0 (n - 1, slot 1) }
    let f2 = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 1, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x41, 1, 0x13, 0, 0, 0x0b,
    ];
    // f3: odd_ind(n) = if n == 0 { 0 } else { return_call_indirect type 0 table 0 (n - 1, slot 0) }
    let f3 = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x41, 0, 0x13, 0, 0, 0x0b,
    ];
    // f4: sum_hi_arity(n, a0..a9) -> if n == 0 { sum((k+1)*a_k) } else { return_call f4(n-1, a1..a9, a0+1) }
    let mut f4 = vec![0x20, 0, 0x45, 0x04, 0x7e];
    f4.extend_from_slice(&[0x42, 0]);
    for k in 0u8..10 {
        f4.extend_from_slice(&[0x20, 1 + k, 0x42, 2 * k + 1, 0x7e, 0x7c]);
    }
    f4.push(0x05);
    f4.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b]);
    for k in 1u8..10 {
        f4.extend_from_slice(&[0x20, 1 + k]);
    }
    f4.extend_from_slice(&[0x20, 1, 0x42, 1, 0x7c]);
    f4.extend_from_slice(&[0x12, 4, 0x0b]);

    // f5: grow_arity_entry(n) = return_call sum_hi_arity(n, 1, 2, ..., 10)
    let mut f5 = vec![0x20, 0];
    for k in 1u8..=10 {
        f5.extend_from_slice(&[0x42, k]);
    }
    f5.extend_from_slice(&[0x12, 4]);

    // f6: leaf_multiret(x) -> (x+1, x+2, ..., x+10)
    let mut f6 = Vec::new();
    for k in 1u8..=10 {
        f6.extend_from_slice(&[0x20, 0, 0x42, k, 0x7c]);
    }
    // f7: tail_multiret(x) = return_call leaf_multiret(x + 7)
    let f7 = vec![0x20, 0, 0x42, 7, 0x7c, 0x12, 6];
    // f8: check_multiret(x) = call tail_multiret(x); fold 10 values with weighted sum
    let mut f8 = vec![0x20, 0, 0x10, 7];
    // Stack has [r0, r1, ..., r9]; pop into locals 1..=10 then fold
    for k in (1u8..=10).rev() {
        f8.extend_from_slice(&[0x21, k]);
    }
    f8.extend_from_slice(&[0x42, 0]);
    for k in 1u8..=10 {
        f8.extend_from_slice(&[0x20, k, 0x42, 3 * k, 0x7e, 0x7c]);
    }

    // f9: leaf_multiret_hi(n, a0..a9) -> if n == 0 { (a0..a9) } else { return_call f9(n-1, a1..a9, a0+3) }
    let mut f9 = vec![0x20, 0, 0x45, 0x04, 0x40];
    for k in 0u8..10 {
        f9.extend_from_slice(&[0x20, 1 + k]);
    }
    f9.extend_from_slice(&[0x0f, 0x0b]); // return; end
    f9.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b]);
    for k in 1u8..10 {
        f9.extend_from_slice(&[0x20, 1 + k]);
    }
    f9.extend_from_slice(&[0x20, 1, 0x42, 3, 0x7c, 0x12, 9]);

    // f10: grow_multiret_helper(n) = return_call f9(n, 10, 20, ..., 100) [growing-arity + overflow retbuf!]
    let mut f10 = vec![0x20, 0];
    for k in 1i32..=10 {
        f10.push(0x42);
        leb_i32(&mut f10, k * 10);
    }
    f10.extend_from_slice(&[0x12, 9]);

    // f11: grow_multiret_caller(n) = call f10(n); fold 10 returns
    let mut f11 = vec![0x20, 0, 0x10, 10];
    for k in (1u8..=10).rev() {
        f11.extend_from_slice(&[0x21, k]);
    }
    f11.extend_from_slice(&[0x42, 0]);
    for k in 1u8..=10 {
        f11.extend_from_slice(&[0x20, k, 0x42, k, 0x7e, 0x7c]);
    }

    // f12: bad_sig () -> ()
    let f12 = Vec::new();
    // f13: ind_trap(slot) = return_call_indirect type 0 table 0 (42, slot)
    let f13 = vec![0x41, 42, 0x20, 0, 0x13, 0, 0];

    wasm_module(&[
        tsec,
        fsec,
        section(4, &tbl_p),
        export_sec(&[
            ("even", 0, 0),
            ("even_ind", 0, 2),
            ("grow_arity", 0, 5),
            ("check_multiret", 0, 8),
            ("grow_multiret", 0, 11),
            ("ind_trap", 0, 13),
        ]),
        section(9, &elem_p),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(&[], &f4),
            enc_body(&[], &f5),
            enc_body(&[], &f6),
            enc_body(&[], &f7),
            enc_body(&[(10, 0x7e)], &f8),
            enc_body(&[], &f9),
            enc_body(&[], &f10),
            enc_body(&[(10, 0x7e)], &f11),
            enc_body(&[], &f12),
            enc_body(&[], &f13),
        ]),
    ])
}

/// Shared Wasm module testing `Op::F64AxpyLoop` (add/sub, aliasing, OOB partial-store trap)
/// AND growable `memory64` 1-branch bounds checks.
pub(crate) fn build_axpy_edge_test_wasm() -> Vec<u8> {
    // f0: axpy_add(dst: i32, src: i32, count: i32, scale: f64)
    // f1: axpy_sub(dst: i32, src: i32, count: i32, scale: f64)
    // f2: run_case(case: i32) -> i64
    let make_axpy = |is_sub: bool| -> Vec<u8> {
        let mut b = vec![
            0x41,
            0,
            0x21,
            4, // i = 0
            0x02,
            0x40,
            0x03,
            0x40, // block; loop
            0x20,
            4,
            0x20,
            2,
            0x4f,
            0x0d,
            1, // if i >=u count break
            // addr_d = dst + (i << 3)
            0x20,
            0,
            0x20,
            4,
            0x41,
            3,
            0x74,
            0x6a,
            0x22,
            5,
            // load dst[i]
            0x20,
            5,
            0x2b,
            3,
            0,
            // load src[i] * scale
            0x20,
            1,
            0x20,
            4,
            0x41,
            3,
            0x74,
            0x6a,
            0x2b,
            3,
            0,
            0x20,
            3,
            0xa2,
            // add or sub
            if is_sub { 0xa1 } else { 0xa0 },
            // store dst[i]
            0x39,
            3,
            0,
            // i += 1; br 0
            0x20,
            4,
            0x41,
            1,
            0x6a,
            0x21,
            4,
            0x0c,
            0,
            0x0b,
            0x0b,
        ];
        let _ = &mut b;
        b
    };
    let f0 = make_axpy(false);
    let f1 = make_axpy(true);

    // f2(case: i32) -> i64:
    // Seed mem[0..512] with 64 distinct f64 values, then run selected axpy case and return FNV hash of mem[0..512].
    let mut f2 = vec![
        // for i in 0..64 { mem[i*8] = f64(i * 3 - 50) * 0.25 }
        0x41, 0, 0x21, 1, // i = 0
        0x03, 0x40, 0x20, 1, 0x41, 3, 0x74, // i*8
        0x20, 1, 0x41, 3, 0x6c, 0x41, 50, 0x6b, 0xb7, // f64.convert_i32_s(i*3 - 50)
        0x44,
    ];
    f2.extend_from_slice(&0.25f64.to_bits().to_le_bytes());
    f2.extend_from_slice(&[
        0xa2, 0x39, 3, 0, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 64, 0x49, 0x0d, 0, 0x0b,
    ]);
    let emit_call_case =
        |out: &mut Vec<u8>, id: i32, dst: i32, src: i32, cnt: i32, scale: f64, is_sub: bool| {
            out.push(0x20);
            out.push(0);
            out.push(0x41);
            leb_i32(out, id);
            out.extend_from_slice(&[0x46, 0x04, 0x40]);
            out.push(0x41);
            leb_i32(out, dst);
            out.push(0x41);
            leb_i32(out, src);
            out.push(0x41);
            leb_i32(out, cnt);
            out.push(0x44);
            out.extend_from_slice(&scale.to_bits().to_le_bytes());
            out.extend_from_slice(&[0x10, if is_sub { 1 } else { 0 }, 0x0b]);
        };
    // Disjoint counts: 0, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17 (add & sub)
    for (idx, &cnt) in [0, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17].iter().enumerate() {
        emit_call_case(&mut f2, idx as i32, 0, 256, cnt, 1.375, (idx & 1) == 1);
    }
    // Same-base dst == src (vectorizable!)
    emit_call_case(&mut f2, 20, 64, 64, 13, 0.5, false);
    emit_call_case(&mut f2, 21, 64, 64, 13, -0.75, true);
    // Forward overlap: dst < src < dst_end (must fall back to scalar!)
    emit_call_case(&mut f2, 22, 0, 8, 17, 1.25, false);
    // Backward overlap: src < dst < src_end (must fall back to scalar!)
    emit_call_case(&mut f2, 23, 8, 0, 17, 1.25, true);
    // OOB partial-store trap: dst = 65536 - 16, src = 0, count = 4 (writes 2 lanes then traps!)
    emit_call_case(&mut f2, 99, 65520, 0, 4, 2.0, false);

    // Hash mem[0..512] as i64
    f2.extend_from_slice(&[0x41, 0, 0x21, 1, 0x42, 0, 0x21, 2]);
    f2.extend_from_slice(&[
        0x03, 0x40, 0x20, 2, 0x42, 31, 0x7e, 0x20, 1, 0x29, 3, 0, 0x85, 0x21, 2, 0x20, 1, 0x41, 8,
        0x6a, 0x22, 1, 0x41,
    ]);
    leb_i32(&mut f2, 512);
    f2.extend_from_slice(&[0x49, 0x0d, 0, 0x0b, 0x20, 2]);

    wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f, 0x7f, 0x7c], &[]), (&[0x7f], &[0x7e])]),
        func_sec(&[0, 0, 1]),
        section(5, &[1, 0x01, 1, 2]),
        export_sec(&[("blot:memory", 2, 0), ("run_case", 0, 2)]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &f0),
            enc_body(&[(2, 0x7f)], &f1),
            enc_body(&[(1, 0x7f), (1, 0x7e)], &f2),
        ]),
    ])
}

/// Shared Wasm module testing 1-branch growable `memory64` bounds checks (`min=1, max=4`).
pub(crate) fn build_mem64_1branch_test_wasm() -> Vec<u8> {
    // mem64: flags=0x05 (memory64 + max), min=1, max=4
    let mem_p = vec![1, 0x05, 1, 4];
    // f0(a: i64) -> i64: i64.load offset=0 (end_off=8 <= 65536 -> 1-branch fast check)
    let f0 = vec![0x20, 0, 0x29, 3, 0];
    // f1(a: i64) -> i64: i64.store offset=8 (a^0x1234), then i64.load offset=8 (end_off=16 <= 65536)
    let mut f1 = vec![0x20, 0, 0x20, 0, 0x42];
    leb_i32(&mut f1, 0x1234);
    f1.extend_from_slice(&[0x85, 0x37, 3, 8, 0x20, 0, 0x29, 3, 8]);
    // f2(a: i64) -> i64: memory.grow(1); drop; i64.store offset=8 (a+99); i64.load offset=8
    let mut f2 = vec![0x42, 1, 0x40, 0, 0x1a, 0x20, 0, 0x20, 0, 0x42];
    leb_i32(&mut f2, 99);
    f2.extend_from_slice(&[0x7c, 0x37, 3, 8, 0x20, 0, 0x29, 3, 8]);
    // f3(a: i64) -> i64: i64.load offset=70000 (> mem_min_bytes=65536 -> 2-branch wrap-proof check)
    let mut f3 = vec![0x20, 0, 0x29, 3];
    leb_u32(&mut f3, 70000);

    wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7e])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &mem_p),
        export_sec(&[
            ("blot:memory", 2, 0),
            ("load_off0", 0, 0),
            ("store_load_off8", 0, 1),
            ("grow_store_load_off8", 0, 2),
            ("load_off_big", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
        ]),
    ])
}

#[test]
fn stage7_f64_axpy_vectorizes_matmul_and_edge_module() {
    for (name, wasm) in [
        (
            "matmul_f64",
            std::fs::read(
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/matmul_f64.wasm"),
            )
            .expect("read fixtures/matmul_f64.wasm"),
        ),
        ("axpy_edge", build_axpy_edge_test_wasm()),
    ] {
        let val = wtime_validate::validate(
            &wasm,
            &super::x64_validate_features(),
            &super::x64_validate_limits(),
        )
        .unwrap();
        let module = super::module::admit_x64_module(val.decoded()).unwrap();
        let mut irs = Vec::new();
        for bi in 0..val.decoded().code.len() {
            let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap();
            super::opt::prune_early_block_params(&mut ir, None).unwrap();
            irs.push(ir);
        }
        let effects = super::opt::compute_module_effects(&irs, &module, None).unwrap();
        let mut any_axpy = false;
        for ir0 in &irs {
            let mut ir = ir0.clone();
            super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
            super::verify::verify_ir(&ir, &module).unwrap();
            if ir.blocks.iter().any(|b| {
                b.insts
                    .iter()
                    .any(|ins| matches!(ins.op, super::ir::Op::F64AxpyLoop { .. }))
            }) {
                any_axpy = true;
            }
        }
        assert!(any_axpy, "{name} must emit Op::F64AxpyLoop");
    }
}

#[test]
fn stage8_add_scaled_const64_pow2_rem_s_and_const_div_inline() {
    // f0(base: i32, idx: i64) -> i32: base + (i32.wrap_i64(idx) << 2) -> Op::AddScaled { is64: false, shift: 2 }
    let f0 = vec![0x20, 0, 0x20, 1, 0xa7, 0x41, 2, 0x74, 0x6a];
    // f1(base: i64, idx: i64) -> i64: base + (idx << 3) -> Op::AddScaled { is64: true, shift: 3 }
    let f1 = vec![0x20, 0, 0x20, 1, 0x42, 3, 0x86, 0x7c];
    // f2(x: i64, d: i64) -> i64: >64-inst helper with `x % d` so only constant-divisor loop specialization inlines it!
    let mut f2 = vec![0x20, 0, 0x20, 1, 0x81]; // x % d
    for _ in 0..70 {
        f2.extend_from_slice(&[0x42, 1, 0x7c]); // + 1 (keeps >64 raw insts before folding)
    }
    // Wait: ir builder folds `+1 +1 ...` if same const; use `local.get 0; xor` alternation so inst_count > 64!
    let mut f2_real = vec![0x20, 0, 0x20, 1, 0x81];
    for k in 0..35u8 {
        f2_real.extend_from_slice(&[0x20, 0, 0x85, 0x42, (k + 1) & 0x3f, 0x7c]);
    }
    let _ = f2;
    // f3(n: i64) -> i64: loop summing f2(i, 64) for i in 0..n
    let mut f3 = vec![
        0x42, 0, 0x21, 1, // acc = 0
        0x42, 0, 0x21, 2, // i = 0
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 2, 0x20, 0, 0x57, 0x0d, 1, // br_if 1 (i >=s n)
        0x20, 1, 0x20, 2, 0x42, 0xc0, 0x00, 0x10, 2, 0x7c, 0x21, 1, // acc += f2(i, 64)
        0x20, 2, 0x42, 1, 0x7c, 0x21, 2, // i += 1
        0x0c, 0, // br 0
        0x0b, 0x0b, // end loop, end block
        0x20, 1, // return acc
    ];
    let _ = &mut f3;
    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7e], &[0x7f]),
            (&[0x7e, 0x7e], &[0x7e]),
            (&[0x7e], &[0x7e]),
        ]),
        func_sec(&[0, 1, 1, 2]),
        export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("f3", 0, 3)]),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2_real),
            enc_body(&[(2, 0x7e)], &f3),
        ]),
    ]);
    let val = wtime_validate::validate(
        &wasm,
        &super::x64_validate_features(),
        &super::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..val.decoded().code.len())
        .map(|bi| {
            let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap();
            super::opt::prune_early_block_params(&mut ir, None).unwrap();
            ir
        })
        .collect();
    assert!(
        !super::opt::is_inlinable_ir(&irs[0])
            || irs[2].blocks.iter().map(|b| b.insts.len()).sum::<usize>() > 64,
        "f2 must exceed standard 64-inst cap"
    );
    assert!(
        super::opt::is_inlinable_ir(&irs[2]),
        "f2 with param RemS must qualify under const-div specialization tier"
    );
    super::opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let effects = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
        let alloc = super::regalloc::allocate(ir).unwrap();
        super::verify::verify_alloc(ir, &alloc).unwrap();
    }
    assert!(
        irs[0]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::AddScaled {
                    is64: false,
                    shift: 2,
                    ..
                }
            ))),
        "f0 must fold wrap+shl+add into 32-bit Op::AddScaled"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(
                i.op,
                Op::AddScaled {
                    is64: true,
                    shift: 3,
                    ..
                }
            ))),
        "f1 must fold 64-bit shl+add into 64-bit Op::AddScaled"
    );
    let f3_has_call = irs[3]
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i.op, Op::Call { .. })));
    let f3_has_imm_rem = irs[3].blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|i| matches!(i.op, Op::I64BinImm(super::ir::IntBinOp::RemS, _, 64)))
    });
    assert!(
        !f3_has_call,
        "f3 must inline const-div callee f2 inside loop"
    );
    assert!(
        f3_has_imm_rem,
        "f3 must fold inlined i64.rem_s(..., 64) into I64BinImm(RemS, _, 64)"
    );
}

#[test]
fn stage9_euclid_rem_bool_mask_and_loop_unroll() {
    // f0(x: i32) -> i32: r = x % 64; if r < 0 { r + 64 } else { r } -> x & 63
    let f0 = vec![
        0x20, 0, 0x41, 0xc0, 0x00, 0x6f, 0x21, 1, // r = x rem_s 64
        0x20, 1, 0x41, 0xc0, 0x00, 0x6a, // r + 64
        0x20, 1, // r
        0x20, 1, 0x41, 0, 0x48, // r <s 0
        0x1b, // select
    ];
    // f1(x: i64) -> i64: r = x % 32; if r < 0 { r + 32 } else { r } -> x & 31
    let f1 = vec![
        0x20, 0, 0x42, 32, 0x81, 0x21, 1, // r = x rem_s 32
        0x20, 1, 0x42, 32, 0x7c, // r + 32
        0x20, 1, // r
        0x20, 1, 0x42, 0, 0x53, // r <s 0
        0x1b, // select
    ];
    // f2(a: i32, b: i32) -> i32: (a == b) & 0xff -> a == b
    let f2 = vec![0x20, 0, 0x20, 1, 0x46, 0x41, 0xff, 0x01, 0x71];
    // f3(x: i32) -> i32: bottom-tested 3-iter loop `d = -1; do { acc += x * d + d; d += 1; } while d <= 1;`
    let f3 = vec![
        0x41, 0, 0x21, 1, // acc = 0
        0x41, 0x7f, 0x21, 2, // d = -1
        0x03, 0x40, // loop
        0x20, 1, 0x20, 0, 0x20, 2, 0x6c, 0x20, 2, 0x6a, 0x6a, 0x21, 1, // acc += x*d + d
        0x20, 2, 0x41, 1, 0x6a, 0x22, 2, // d += 1
        0x41, 1, 0x4c, // d <=s 1
        0x0d, 0,    // br_if 0
        0x0b, // end loop
        0x20, 1,
    ];
    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f], &[0x7f]),
            (&[0x7e], &[0x7e]),
            (&[0x7f, 0x7f], &[0x7f]),
        ]),
        func_sec(&[0, 1, 2, 0]),
        export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("f2", 0, 2), ("f3", 0, 3)]),
        code_sec(&[
            enc_body(&[(1, 0x7f)], &f0),
            enc_body(&[(1, 0x7e)], &f1),
            enc_body(&[], &f2),
            enc_body(&[(2, 0x7f)], &f3),
        ]),
    ]);
    let val = wtime_validate::validate(
        &wasm,
        &super::x64_validate_features(),
        &super::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let effects = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
        let alloc = super::regalloc::allocate(ir).unwrap();
        super::verify::verify_alloc(ir, &alloc).unwrap();
    }
    assert!(
        irs[0].blocks.iter().any(|b| b
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::I32BinImm(super::ir::IntBinOp::And, _, 63))))
            && !irs[0]
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(
                    i.op,
                    Op::I32BinImm(super::ir::IntBinOp::RemS, _, _) | Op::CmpSelect { .. }
                ))),
        "f0 must fold signed Euclidean mod 64 into `x & 63`"
    );
    assert!(
        irs[1].blocks.iter().any(|b| b
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::I64BinImm(super::ir::IntBinOp::And, _, 31))))
            && !irs[1]
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(
                    i.op,
                    Op::I64BinImm(super::ir::IntBinOp::RemS, _, _) | Op::CmpSelect { .. }
                ))),
        "f1 must fold signed Euclidean mod 32 into `x & 31`"
    );
    assert!(
        !irs[2].blocks.iter().any(|b| b
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::I32BinImm(super::ir::IntBinOp::And, _, 255)))),
        "f2 must eliminate redundant `And(_, 0xff)` on 0/1 comparison result"
    );
    let f3_has_backedge = irs[3].blocks.iter().enumerate().any(|(bi, b)| {
        let mut any = false;
        b.term
            .for_each_succ(&irs[3].br_tables, |s: super::ir::BlockId| {
                if s.0 as usize <= bi {
                    any = true;
                }
            });
        any
    });
    assert!(
        !f3_has_backedge,
        "f3 3-iter constant-trip loop must be fully unrolled with zero backedges"
    );
}

#[test]
fn heapsort_sift_down_hoists_root_and_linearizes_right_child() {
    use super::ir::{Op, Term};
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/heapsort_i32.wasm");
    let wasm = std::fs::read(&path).expect("read heapsort_i32.wasm");
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    super::opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut irs[2], &module, &eff, None).unwrap();
    super::verify::verify_ir(&irs[2], &module).unwrap();
    let alloc = super::regalloc::allocate(&irs[2]).unwrap();
    super::verify::verify_alloc(&irs[2], &alloc).unwrap();
    let mut sift_2child_hdrs = 0usize;
    let mut non_linear = Vec::new();
    for (oi, &b) in alloc.block_order.iter().enumerate() {
        let bb = &irs[2].blocks[b as usize];
        let has_off_32768 = bb.insts.iter().any(|i| {
            matches!(
                i.op,
                Op::LoadScaled {
                    scale: 4,
                    offset: 32768,
                    ..
                }
            )
        });
        let has_off_32772 = bb.insts.iter().any(|i| {
            matches!(
                i.op,
                Op::LoadScaled {
                    scale: 4,
                    offset: 32772,
                    ..
                }
            )
        });
        let cmp_selects = bb
            .insts
            .iter()
            .filter(|i| matches!(i.op, Op::CmpSelect { .. }))
            .count();
        if bb.is_loop_header && has_off_32768 && has_off_32772 && cmp_selects == 3 {
            sift_2child_hdrs += 1;
            // The hot fall-through latch block must be placed immediately after `hdr` in `block_order`.
            if let Term::CmpBranch { then_bb, .. } = bb.term
                && alloc.block_order.get(oi + 1) != Some(&then_bb.0)
            {
                non_linear.push((b, then_bb.0, alloc.block_order.get(oi + 1).copied()));
            }
        }
    }
    assert!(
        sift_2child_hdrs >= 2 && non_linear.is_empty(),
        "both heapsort sift_down loops must lower to rotated 2-child LoadScaled(offset+4) + 3×CmpSelect fall-through loops (found {sift_2child_hdrs}, non_linear={non_linear:?})"
    );
}

#[test]
fn stack_elision_keeps_checks_for_call_ref_and_dyn_table_targets() {
    // type 0: (i32) -> i32  (used by f0 via call_ref and f1 via dynamic call_indirect)
    // type 1: (i64) -> i64  (used by f2 via direct call only)
    // type 2: (i32) -> i32  (entry)
    let types = type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e]), (&[0x7f], &[0x7f])]);
    let mut tbl = vec![1, 0x70, 0x00];
    leb_u32(&mut tbl, 2);
    // elem declarative for func 0 and func 1 so `ref.func 0`/`ref.func 1` validate.
    let elem = section(9, &[1, 0x03, 0x00, 2, 0, 1]);
    let f0 = enc_body(&[], &[0x20, 0, 0x41, 1, 0x6a]); // x + 1
    let f1 = enc_body(&[], &[0x20, 0, 0x41, 2, 0x6a]); // x + 2
    let f2 = enc_body(&[], &[0x20, 0, 0x42, 3, 0x7c]); // x + 3
    // f3 (entry): table.set 0 (0, ref.func 1); call_ref 0 (x, ref.func 0) + call_indirect 0 (x, 0) + i32.wrap(call 2 (i64.extend_u x))
    let f3 = enc_body(
        &[],
        &[
            0x41, 0, 0xd2, 1, 0x26, 0, // table.set 0 (0, ref.func 1)
            0x20, 0, 0xd2, 0, 0x14, 0, // call_ref 0 (x, ref.func 0)
            0x20, 0, 0x41, 0, 0x11, 0, 0,    // call_indirect type=0 tbl=0
            0x6a, // add
            0x20, 0, 0xad, 0x10, 2, 0xa7, // i32.wrap(call 2 (i64.extend_u x))
            0x6a,
        ],
    );
    let wasm = wasm_module(&[
        types,
        func_sec(&[0, 0, 1, 2]),
        section(4, &tbl),
        export_sec(&[("entry", 0, 3)]),
        elem,
        code_sec(&[f0, f1, f2, f3]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let allocs: Vec<_> = irs.iter().map(|ir| allocate(ir).unwrap()).collect();
    super::opt::run_stack_and_trap_elision(&mut irs, &allocs, &module, None).unwrap();
    assert!(
        irs[0].needs_stack_check,
        "call_ref target f0 must NOT have its stack check elided"
    );
    assert!(
        irs[1].needs_stack_check,
        "dynamic call_indirect target f1 must NOT have its stack check elided"
    );
    assert!(
        !irs[2].needs_stack_check,
        "distinct-signature direct-only leaf f2 may still elide its stack check"
    );
}

#[test]
fn memory64_max_min_pages_compiles_without_shift_overflow() {
    fn encode_mem64(flags: u8, min_pages: u64) -> Vec<u8> {
        let mut out = vec![flags];
        let mut v = min_pages;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
        out
    }
    let max_m64_pages: u64 = 1u64 << 48;
    // Module A: memory 0 has min_pages == 1 << 48 (MAX_MEM64_PAGES).
    let mut mem_a = vec![1];
    mem_a.extend_from_slice(&encode_mem64(0x04, max_m64_pages));
    let wasm_a = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &mem_a),
        export_sec(&[("_start", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    // Module B: memory 0 is small (1 page), extra memory 1 has min_pages == 1 << 48.
    let mut mem_b = vec![2, 0x00, 1];
    mem_b.extend_from_slice(&encode_mem64(0x04, max_m64_pages));
    let wasm_b = wasm_module(&[
        type_sec(&[(&[], &[])]),
        func_sec(&[0]),
        section(5, &mem_b),
        export_sec(&[("_start", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    for (label, wasm) in [("mem0_1shl48", &wasm_a), ("mem1_1shl48", &wasm_b)] {
        for target in [
            super::module::X64Target::BlotCdylib,
            super::module::X64Target::StandaloneExec,
        ] {
            let x64_opts = X64CompileOptions {
                target,
                ..Default::default()
            };
            compile_wasm_to_x64_so(wasm, &x64_opts)
                .unwrap_or_else(|e| panic!("x64 {label} {target:?} compile failed: {e:?}"));
            let a64_opts = crate::aarch64::A64CompileOptions {
                target,
                ..Default::default()
            };
            crate::aarch64::compile_wasm_to_aarch64(wasm, &a64_opts)
                .unwrap_or_else(|e| panic!("aarch64 {label} {target:?} compile failed: {e:?}"));
        }
    }
}

#[test]
fn peel_boundary_clamped_loops_remaps_load_scaled_and_axpy_keeps_unrelated_checks() {
    use super::ir::{CmpBranchKind, CmpOp, FloatBinOp, LoadKind, StoreKind};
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
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
    };
    let eff = super::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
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
        early_pruned: 0,
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: true,
        elided_callee_stack_bytes: 0,
    };
    let eff2 =
        super::opt::compute_module_effects(std::slice::from_ref(&axpy), &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut axpy, &module, &eff2, None).unwrap();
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
    let mut ir = super::ir::lower_wasm_to_ir(validated.decoded(), &module, 0).unwrap();
    let eff = super::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    let mut sc = super::opt::Stage2Scratch::default();
    super::opt::optimize_func_stage2_with_options(&mut ir, &module, &eff, true, None, &mut sc)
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
    let cfg = super::regalloc::AllocConfig {
        allow_r12: layout.pinned_global.is_none(),
        allow_r13: layout.fixed_mem_bytes.is_some() && layout.pinned_global_2.is_none(),
        has_bmi2: false,
        allow_xmm16_31: false,
        ..Default::default()
    };
    let alloc = super::regalloc::allocate_with_config(&ir, cfg, None).unwrap();
    let asm = super::lower::lower_ir_to_x64(
        &ir,
        &alloc,
        &module,
        &layout,
        &super::RodataConsts::default(),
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
    let mut ir_bce = super::ir::lower_wasm_to_ir(val_bce.decoded(), &mod_bce, 0).unwrap();
    let eff_bce =
        super::opt::compute_module_effects(std::slice::from_ref(&ir_bce), &mod_bce, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir_bce, &mod_bce, &eff_bce, None).unwrap();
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
    let ir0_split = super::ir::lower_wasm_to_ir(val_split.decoded(), &mod_split, 0).unwrap();
    let mut ir_split = super::ir::lower_wasm_to_ir(val_split.decoded(), &mod_split, 1).unwrap();
    let eff_split =
        super::opt::compute_module_effects(&[ir0_split, ir_split.clone()], &mod_split, None)
            .unwrap();
    super::opt::optimize_func_stage2(&mut ir_split, &mod_split, &eff_split, None).unwrap();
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
    let alloc_split = super::regalloc::allocate(&ir_split).unwrap();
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
    let mut ir_remat = super::ir::lower_wasm_to_ir(val_remat.decoded(), &mod_remat, 0).unwrap();
    let eff_remat =
        super::opt::compute_module_effects(&[ir_remat.clone()], &mod_remat, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir_remat, &mod_remat, &eff_remat, None).unwrap();
    verify_ir(&ir_remat, &mod_remat).unwrap();
    let alloc_x64 = super::regalloc::allocate(&ir_remat).unwrap();
    verify_alloc(&ir_remat, &alloc_x64).unwrap();
    let x64_remat_addrs = alloc_x64
        .locs
        .iter()
        .filter(|l| matches!(l, super::regalloc::Loc::RematAddr { .. }))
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
fn x64_avx512_evex_and_general_counted_loop_autovec() {
    // 1. Verify key EVEX encodings via byte patterns & optional llvm-objdump disassembly.
    {
        use super::asm::{Asm, Gp, Mem, Xmm};
        let mut a = Asm::new();
        a.vpternlogd_xxx(Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2, 0xe4);
        a.vbroadcastsd_zx(Xmm::Xmm0, Xmm::Xmm15);
        a.vmulpd_zzm(Xmm::Xmm1, Xmm::Xmm0, Mem::base_disp(Gp::Rdx, 64));
        a.vaddpd_zzm(Xmm::Xmm1, Xmm::Xmm1, Mem::base_disp(Gp::Rax, 64));
        a.vmovupd_mz(Mem::base_disp(Gp::Rax, 64), Xmm::Xmm1);
        a.vpaddd_zzm(Xmm::Xmm0, Xmm::Xmm0, Mem::base_disp(Gp::Rax, 64));
        a.vpmulld_zzm(Xmm::Xmm2, Xmm::Xmm2, Mem::base_disp(Gp::Rdx, 64));
        a.vextracti64x4_yz(Xmm::Xmm1, Xmm::Xmm0, 1);
        a.vzeroupper();
        assert!(!a.code.is_empty());
        // Compressed disp8*64: [rdx + 64] must encode disp8 = 1 (NOT 64)!
        // Check vpternlogd xmm0, xmm1, xmm2, 0xe4 starts with EVEX 0x62 ... 0x25 ... 0xe4.
        assert_eq!(a.code[0], 0x62);
        assert_eq!(a.code[4], 0x25);
        assert_eq!(a.code[6], 0xe4);

        // If GNU `objdump` is present on an x86-64 host, verify exact EVEX disassembly & disp8*64 (`+ 0x40`)!
        #[cfg(target_arch = "x86_64")]
        if let Ok(status) = std::process::Command::new("objdump")
            .arg("--version")
            .output()
            && status.status.success()
        {
            let root = crate::build::create_fresh_test_root("wtime-aot-evex-disasm");
            let bin = root.0.join("evex.bin");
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
            for needle in [
                "vpternlogd",
                "vbroadcastsd",
                "vmulpd",
                "vaddpd",
                "vmovupd",
                "vpaddd",
                "vpmulld",
                "vextracti64x4",
                "0x40",
            ] {
                assert!(
                    text.contains(needle),
                    "expected `{needle}` in EVEX disassembly:\n{text}"
                );
            }
            assert!(
                !text.contains("(bad)") && !text.contains(".byte"),
                "EVEX disassembly had undecoded bytes:\n{text}"
            );
        }
    }

    // 2. Build a Wasm module exercising BOTH `VecElemLoop` (i32 array-array add, f32 scalar mul)
    //    AND `VecReduceLoop` (i32 dot product + i32 sum) with exact parity across x64-v2/v3/v4 and AArch64!
    // Memory layout (1 page = 64 KiB):
    //   a[0..n] at 0x0000 (i32)
    //   b[0..n] at 0x1000 (i32)
    //   c[0..n] at 0x2000 (i32)
    // f0(n: i32) -> i32:
    //   init a[i] = i*3 + 1, b[i] = i*5 + 2
    //   loop1 (VecElemLoop I32Add): c[i] = a[i] + b[i]
    //   loop2 (VecElemLoop I32Xor scalar): c[i] = c[i] ^ 0x55
    //   loop3 (VecReduceLoop I32Dot): dot = sum(c[i] * b[i])
    //   loop4 (VecReduceLoop I32Sum): s = sum(c[i])
    //   return dot ^ s
    let mut body = Vec::new();
    // Init loop: for i in 0..n { a[i] = i*3+1; b[i] = i*5+2; }
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if 1 (i >=u n)
        // a[i] at 0 + (i << 2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x36, 2, 0,
        // b[i] at 0x1000 (4096 = 0x80 0x20 uleb) + (i << 2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0x36, 2, 0x80, 0x20, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 1: c[i] = a[i] + b[i]  (offset c = 0x2000 = 8192 = 0x80 0x40 uleb)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20,
        0x6a, 0x36, 2, 0x80, 0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 2: c[i] = c[i] ^ 0x25 (scalar RHS)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x41, 0x25, 0x73, 0x36, 2, 0x80,
        0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 3: dot = sum(c[i] * b[i]) (local 2)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x20, 1, 0x41, 2, 0x74, 0x28, 2,
        0x80, 0x20, 0x6c, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 4: s = sum(c[i]) (local 3)
    body.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x6a, 0x21, 3, 0x20, 1, 0x41, 1,
        0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // return dot ^ s
    body.extend_from_slice(&[0x20, 2, 0x20, 3, 0x73]);

    let vec_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7f)], &body)]),
    ]);

    let val = wtime_validate::validate(&vec_wasm, &x64_validate_features(), &x64_validate_limits())
        .unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let eff = super::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &eff, None).unwrap();
    verify_ir(&ir, &module).unwrap();
    let elem_cnt = ir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::VecElemLoop { .. }))
        .count();
    let red_cnt = ir
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i.op, Op::VecReduceLoop { .. }))
        .count();
    assert!(
        elem_cnt >= 2,
        "expected >= 2 VecElemLoop ops (got {elem_cnt})"
    );
    assert!(
        red_cnt >= 2,
        "expected >= 2 VecReduceLoop ops (got {red_cnt})"
    );

    // Compile for AArch64 too (verifying NEON lowering!).
    let _a64_elf = crate::aarch64::compile_wasm_to_aarch64(
        &vec_wasm,
        &crate::aarch64::A64CompileOptions::default(),
    )
    .unwrap();

    // Expected helper (used on Linux x86_64 native oracle execution).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let expected_for = |n: u32| -> u32 {
        let mut dot = 0u32;
        let mut sum = 0u32;
        for i in 0..n {
            let a = i.wrapping_mul(3).wrapping_add(1);
            let b = i.wrapping_mul(5).wrapping_add(2);
            let c = a.wrapping_add(b) ^ 0x25;
            dot = dot.wrapping_add(c.wrapping_mul(b));
            sum = sum.wrapping_add(c);
        }
        dot ^ sum
    };

    // Execute natively across x64-v2 (SSE2), x64-v3 (AVX2), and x64-v4 (AVX-512 if supported)!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-vec-m4");
        let mut configs = vec![
            ("v2", TargetIsa::default()),
            (
                "v3",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: false,
                },
            ),
        ];
        if std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512dq")
            && std::is_x86_feature_detected!("avx512bw")
            && std::is_x86_feature_detected!("avx512vl")
        {
            configs.push((
                "v4",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: true,
                },
            ));
        }
        for (tag, isa) in configs {
            let so = compile_wasm_to_x64_so(
                &vec_wasm,
                &X64CompileOptions {
                    isa,
                    verify: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let path = root.0.join(format!("vec_{tag}.so"));
            std::fs::write(&path, so).unwrap();
            let mut child = Command::new(driver)
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // Test counts covering scalar fallback (0, 3), SSE2/AVX2/AVX-512 boundaries (4, 15, 16, 33, 73 = 0x49)!
            let counts = [0u32, 3, 4, 15, 16, 33, 73];
            let mut input = String::new();
            let mut expected = String::from("NEW_OK\n");
            for &n in &counts {
                input.push_str(&format!("call run {n:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_for(n)));
            }
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "vec_{tag} failed");
            assert_eq!(
                std::str::from_utf8(&out.stdout).unwrap(),
                expected,
                "vec_{tag} parity mismatch"
            );
        }
    }
}

#[test]
fn x64_pgo_gen_use_speculative_devirt_and_inlining() {
    // Module with 3 functions:
    //   f0(x: i32) -> i32: cold helper `x * 13 + 7` (type 0)
    //   f1(x: i32) -> i32: hot target `x * 3 + 5` (type 0)
    //   f2(slot: i32) -> i32: `run(slot)` loops 500x calling `call_indirect type 0 table 0 (acc, slot)`
    // Table 0: len 4, slots [f0, f1, null, f3(bad sig)]
    // f3() -> () (type 1)
    let f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    // f2(slot): acc=1, i=0; loop { if i >=u 500 break; acc = call_indirect(acc, slot); i += 1; br 0 }; return acc
    let mut f2 = vec![
        0x41, 1, 0x21, 1, // acc = 1
        0x41, 0, 0x21, 2, // i = 0
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 2, 0x41,
    ];
    leb_i32(&mut f2, 500);
    f2.extend_from_slice(&[
        0x4f, 0x0d, 1, // br_if 1 (i >=u 500)
        0x20, 1, 0x20, 0, 0x11, 0, 0, 0x21, 1, // acc = call_indirect(acc, slot)
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, 0x0b, 0x0b, // br 0, end, end
        0x20, 1,
    ]);
    let f3 = Vec::new();
    let tbl = vec![1, 0x70, 0x00, 4]; // funcref min=4
    // active elem at 0: [0, 1], active elem at 3: [3] (slot 2 stays null!)
    let elem = vec![2, 0x00, 0x41, 0, 0x0b, 2, 0, 1, 0x00, 0x41, 3, 0x0b, 1, 3];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
        func_sec(&[0, 0, 0, 1]),
        section(4, &tbl),
        export_sec(&[("run", 0, 2)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(2, 0x7f)], &f2),
            enc_body(&[], &f3),
        ]),
    ]);

    let root = crate::build::create_fresh_test_root("wtime-aot-x64-pgo");
    let prof_path = root.0.join("train.wtpgo1");
    let gen_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            pgo_gen_path: Some(prof_path.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = gen_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let expected = |slot: u32| -> u32 {
            let mut acc = 1u32;
            for _ in 0..500 {
                acc = if slot == 0 {
                    acc.wrapping_mul(13).wrapping_add(7)
                } else {
                    acc.wrapping_mul(3).wrapping_add(5)
                };
            }
            acc
        };

        // 1. Run instrumented training binary (`blot_aot_drop` flushes `train.wtpgo1`).
        let gen_path = root.0.join("gen.so");
        std::fs::write(&gen_path, &gen_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&gen_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 1\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!("NEW_OK\nCALL 0 {:016x} 0 0\n", expected(1))
        );

        // 2. Verify exact `WTPGO1` profile contents!
        let prof = crate::pgo::PgoProfile::load_file(&prof_path).unwrap();
        assert_eq!(prof.n_defs, 4);
        assert_eq!(prof.n_ci_sites, 1);
        assert_eq!(prof.func_counts, vec![0, 500, 1, 0]);
        assert_eq!(prof.ci_sites[0].total_hits, 500);
        assert_eq!(prof.ci_sites[0].top_hits, 500);
        assert_eq!(prof.ci_sites[0].top_target, 1);
        assert_eq!(prof.hot_devirt_target(0), Some(1));
        assert_eq!(prof.text_layout_order(), vec![1, 2, 0, 3]);

        // 3. Verify IR devirtualization + inlining actually fires with `--pgo-use`!
        let val = wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
        let module = admit_x64_module(val.decoded()).unwrap();
        let mut irs: Vec<_> = (0..4)
            .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
            .collect();
        let devirted =
            super::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
        assert_eq!(
            devirted, 1,
            "expected hot monomorphic CallIndirect to devirtualize"
        );
        super::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof), None).unwrap();
        verify_ir(&irs[2], &module).unwrap();
        // `f1` (`x * 3 + 5`) must now be INLINED directly into `run` (zero direct `Op::Call` remaining!).
        let has_direct_call = irs[2]
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .any(|ins| matches!(ins.op, Op::Call { .. }));
        assert!(
            !has_direct_call,
            "devirtualized hot callee f1 must be inlined into run"
        );

        // 4. Compile & run `--pgo-use` `.so` across hot slot 1, cold fallback slot 0, null slot 2, bad sig slot 3, OOB slot 9!
        let use_so = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                verify: true,
                pgo_use: Some(prof),
                ..Default::default()
            },
        )
        .unwrap();
        let use_path = root.0.join("use.so");
        std::fs::write(&use_path, &use_so).unwrap();
        let mut child2 = Command::new(driver)
            .arg(&use_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child2
            .stdin
            .take()
            .unwrap()
            .write_all(b"call run 1\ncall run 0\ncall run 2\ncall run 3\ncall run 9\n")
            .unwrap();
        let out2 = child2.wait_with_output().unwrap();
        assert!(out2.status.success());
        assert_eq!(
            std::str::from_utf8(&out2.stdout).unwrap(),
            format!(
                "NEW_OK\nCALL 0 {:016x} 0 0\nCALL 0 {:016x} 0 0\nCALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 4 0\nCALL 1 deadbeefcafebabe 3 0\n",
                expected(1),
                expected(0),
            )
        );
    }
}

#[test]
fn x64_pgo_spilled_ci_check_target_preserves_mismatch_null_and_oob() {
    // Regression for spilled `Op::CiCheckTarget` destination (`SCRATCH_GP1 = R11`):
    //   - Table 0 (dynamic via `table.set`): [f0, f1, null, f3(bad sig)]
    //   - Table 1 (static multi-slot: f1 at slots 1 & 2): [f0, f1, f1, null, f3(bad sig)]
    //   - A 12-argument `call_indirect` keeps 12 distinct non-rematerializable GP values
    //     live up to (but not across) the call, occupying all 11 allocatable GP registers
    //     (callee-saved AND caller-saved) at `Op::CiCheckTarget` and forcing its result
    //     into `Loc::Spill` (`d = SCRATCH_GP1`).
    // f0(a0..a15) -> a0 * 13 + 7 + sum(a1..a15)
    let mut f0 = vec![0x20, 0, 0x41, 13, 0x6c, 0x41, 7, 0x6a];
    for k in 1u8..16 {
        f0.extend_from_slice(&[0x20, k, 0x6a]);
    }
    // f1(a0..a15) -> a0 * 3 + 5 + sum(a1..a15)
    let mut f1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 5, 0x6a];
    for k in 1u8..16 {
        f1.extend_from_slice(&[0x20, k, 0x6a]);
    }
    // `table.set 0` inside f3 forces table 0 to use a dynamic table descriptor (`dyn_table_desc_off >= 0`).
    let f3 = vec![0x41, 1, 0xd2, 1, 0x26, 0];
    let make_spilled_caller = |table_idx: u8| {
        let mut body = Vec::new();
        // Compute 16 distinct non-rematerializable GP args `(slot + 1) * (2*k + 1)`.
        for k in 0u8..16 {
            body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a, 0x41, 2 * k + 1, 0x6c, 0x21, k + 1]);
        }
        // Cold 2-deep real loop (both loops have backedges -> loop_depth=2, w=1024) with real
        // SSA uses of all 16 locals BEFORE the call so every local outscores `CiCheckTarget` (depth 0)
        // while dying at `call_indirect`, forcing `CiCheckTarget` into `Loc::Spill`!
        body.extend_from_slice(&[
            0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40, 0x03, 0x40, 0x03, 0x40,
        ]);
        body.extend_from_slice(&[0x20, 1]);
        for _ in 0..4 {
            for k in 1u8..=16 {
                body.extend_from_slice(&[0x20, k, 0x73]);
            }
        }
        body.extend_from_slice(&[
            0x41, 0x7f, 0x46, 0x0d, 0, 0x0b, // inner loop backedge
            0x20, 0, 0x41, 0x7f, 0x46, 0x0d, 0, 0x0b, // outer loop backedge
            0x0b, // end if
        ]);
        // Push all 16 locals + `slot` and run `call_indirect` on `table_idx`.
        for k in 1u8..=16 {
            body.extend_from_slice(&[0x20, k]);
        }
        body.extend_from_slice(&[0x20, 0, 0x11, 0, table_idx]);
        body
    };
    let f_dyn = make_spilled_caller(0);
    let f_multi = make_spilled_caller(1);

    let tbl = vec![2, 0x70, 0x00, 4, 0x70, 0x00, 5];
    let elem = vec![
        4, // table 0: [f0, f1] at 0, [f3] at 3 (slot 2 null)
        0x02, 0, 0x41, 0, 0x0b, 0x00, 2, 0, 1, 0x02, 0, 0x41, 3, 0x0b, 0x00, 1, 3,
        // table 1: [f0, f1, f1] at 0, [f3] at 4 (slot 3 null)
        0x02, 1, 0x41, 0, 0x0b, 0x00, 3, 0, 1, 1, 0x02, 1, 0x41, 4, 0x0b, 0x00, 1, 3,
    ];
    let sixteen_i32 = [0x7f; 16];
    let wasm = wasm_module(&[
        type_sec(&[(&sixteen_i32, &[0x7f]), (&[], &[]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 2, 1, 2]),
        section(4, &tbl),
        export_sec(&[("run_dyn", 0, 2), ("run_multi", 0, 4)]),
        section(9, &elem),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[(16, 0x7f)], &f_dyn),
            enc_body(&[], &f3),
            enc_body(&[(16, 0x7f)], &f_multi),
        ]),
    ]);

    // Build a synthetic PGO profile marking f1 (index 1) hot at BOTH CallIndirect sites (0 & 1).
    let raw_prof = crate::pgo::PgoProfile {
        n_defs: 5,
        n_ci_sites: 2,
        module_hash_lo: crate::pgo::module_hash_lo(&wasm),
        func_counts: vec![1, 500, 500, 0, 500],
        ci_sites: vec![
            crate::pgo::CiSiteProfile {
                total_hits: 500,
                top_hits: 500,
                top_target: 1,
            },
            crate::pgo::CiSiteProfile {
                total_hits: 500,
                top_hits: 500,
                top_target: 1,
            },
        ],
        total_func_calls: 1501,
        hot_threshold: 64,
        digest: [0u8; 32],
    };
    let prof = crate::pgo::PgoProfile::parse(&raw_prof.to_bytes()).unwrap();

    // Confirm BOTH sites emit `Op::CiCheckTarget` AND that `CiCheckTarget`'s result is spilled!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..5)
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let devirted = super::opt::devirtualize_hot_indirect_calls(&mut irs, &module, &prof).unwrap();
    assert_eq!(devirted, 2);
    super::opt::inline_small_helpers_with_pgo(&mut irs, &module, Some(&prof), None).unwrap();
    for bi in [2usize, 4usize] {
        let mut ci_val = None;
        for bb in &irs[bi].blocks {
            for ins in &bb.insts {
                if matches!(ins.op, Op::CiCheckTarget { .. }) {
                    ci_val = ins.res;
                }
            }
        }
        let cv = ci_val.expect("expected Op::CiCheckTarget");
        let alloc = allocate(&irs[bi]).unwrap();
        verify_alloc(&irs[bi], &alloc).unwrap();
        assert!(
            matches!(alloc.locs[cv.0 as usize], super::regalloc::Loc::Spill(_)),
            "body {bi} must spill Op::CiCheckTarget result to exercise SCRATCH_GP1 path, got {:?}",
            alloc.locs[cv.0 as usize]
        );
    }

    let use_so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            verify: true,
            pgo_use: Some(prof),
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = use_so;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-x64-pgo-spilled-ci");
        let so_path = root.0.join("use.so");
        std::fs::write(&so_path, &use_so).unwrap();
        let mut child = Command::new(driver)
            .arg(&so_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"call run_dyn 1\ncall run_dyn 0\ncall run_dyn 2\ncall run_dyn 3\ncall run_dyn 9\n\
                  call run_multi 1\ncall run_multi 2\ncall run_multi 0\ncall run_multi 3\ncall run_multi 4\ncall run_multi 9\n",
            )
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let expected_sum = |slot: i32, hot: bool| -> u64 {
            let a = |k: i32| slot.wrapping_add(1).wrapping_mul(2 * k + 1);
            let mut acc = if hot {
                a(0).wrapping_mul(3).wrapping_add(5)
            } else {
                a(0).wrapping_mul(13).wrapping_add(7)
            };
            for k in 1i32..16 {
                acc = acc.wrapping_add(a(k));
            }
            acc as u32 as u64
        };
        assert_eq!(
            std::str::from_utf8(&out.stdout).unwrap(),
            format!(
                "NEW_OK\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 0 {:016x} 0 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 4 0\n\
                 CALL 1 deadbeefcafebabe 3 0\n",
                expected_sum(1, true),
                expected_sum(0, false),
                expected_sum(1, true),
                expected_sum(2, true),
                expected_sum(0, false),
            )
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
fn x64_xmm16_31_evex_zero_spill_disasm_and_native_parity() {
    use super::asm::{Asm, Gp, Mem, RelocTarget, Xmm};
    use super::regalloc::{AllocConfig, Loc, allocate_with_config};
    use super::verify::verify_alloc_with_config;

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

        #[cfg(target_arch = "x86_64")]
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
    let mut ir = super::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects = super::opt::compute_module_effects(&[ir.clone()], &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
fn x64_dynamic_bce_and_slp_wide_zmm_ymm_overlap_and_trap_parity() {
    use super::asm::{Asm, Gp, Mem, Xmm};
    use super::ir::Op;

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
    a.pshufb_rip(Xmm::Xmm20, super::asm::RelocTarget::LocalRodata(0));
    a.finish_labels().unwrap();

    #[cfg(target_arch = "x86_64")]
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

    // Wrapper `run(case_id: i32) -> i32` (1-arg Blot ABI export) calling `init` + `kernel` across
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
    let ir_raw = super::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap();
    let effects =
        super::opt::compute_module_effects(std::slice::from_ref(&ir_raw), &module, None).unwrap();

    let mut ir_fast = ir_raw.clone();
    super::opt::optimize_func_stage2(&mut ir_fast, &module, &effects, None).unwrap();
    verify_ir(&ir_fast, &module).unwrap();
    assert!(
        ir_fast.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::SlpWideChain { .. }))),
        "expected Stage 2 dynamic BCE + slp_fuse_v128_wide to emit Op::SlpWideChain"
    );

    let mut ir_spec = ir_raw;
    let mut sc = super::opt::Stage2Scratch::default();
    super::opt::optimize_func_stage2_with_options(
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
    let ir_raw = super::ir::lower_wasm_to_ir(val.decoded(), &module, 3).unwrap();
    let effects = super::opt::compute_module_effects(
        &(0..5)
            .map(|i| super::ir::lower_wasm_to_ir(val.decoded(), &module, i).unwrap())
            .collect::<Vec<_>>(),
        &module,
        None,
    )
    .unwrap();
    let mut ir_opt = ir_raw;
    super::opt::optimize_func_stage2(&mut ir_opt, &module, &effects, None).unwrap();
    verify_ir(&ir_opt, &module).unwrap();
    assert!(
        ir_opt.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, super::ir::Op::SlpWideChain { .. }))),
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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
    let eff = super::opt::compute_module_effects(&irs, &xmod, None).unwrap();
    let mut scratch = super::opt::Stage2Scratch::default();
    for ir in &mut irs {
        super::opt::optimize_func_stage2_with_options(ir, &xmod, &eff, false, None, &mut scratch)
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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

#[test]
fn x64_scalar_gap_bce_merge_ifconv_and_flags_parity() {
    // End-to-end IR + native oracle parity test covering all four scalar-gap codegen upgrades:
    //   0. `join_bound_fold`: loop-header inductive `u32` bound propagation eliminates dominated
    //      `lo >=u 64` trap check when entry `lo = 0` and backedge checks `lo_next <u 64`.
    //   1. `join_bound_unbounded`: negative soundness case — dynamic entry `lo = arg` MUST keep
    //      its `lo >=u 64` trap check and trap on `arg >= 64`.
    //   2. `paired_store_diamond`: 2-arm diamond with identical-address GP `Op::Store` collapses
    //      to a single block + single `Op::Store` + `CmpSelect`, preserving OOB trap parity.
    //   3. `merge_two_ptr`: 2-pointer merge loop with per-arm `k >u 63` slice bounds check
    //      versions into a branchless `CmpSelect` + single `Op::Store` fast loop while preserving
    //      exact slow-path trapping on adversarial/wrapping inputs (`arg >= 64`).
    //   4. `int_zero_flags`: `add`/`sub`/`and`/`or`/`xor` ZF reuse (`LiveFlags::IntZero`), plus
    //      non-reuse checks for `imul` and signed-overflowing ordered comparisons (`<s 0`, `>s 0`).
    //   5. `macro_fuse_remat`: `k += 2; k != 100` loop with float recurrences and exit-only
    //      `ConstI32(100)` exercising `will_reuse_int_flags`, `add_phi_peer`, and remat.
    //   6. `spill_forward`: 16 live GP values forcing stack spills with immediate back-to-back
    //      consumers exercising `just_spilled` zero-gap forwarding.

    let push_i32 = |v: &mut Vec<u8>, mut val: i32| {
        v.push(0x41);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    // 0: join_bound_fold(seed: i32) -> i32
    // Locals: 0=seed, 1=lo, 2=acc, 3=lo_next, 4=cond
    let mut f_join_bound_fold = Vec::new();
    push_i32(&mut f_join_bound_fold, 0);
    f_join_bound_fold.extend_from_slice(&[0x21, 1, 0x20, 0, 0x21, 2, 0x03, 0x40, 0x20, 1]);
    push_i32(&mut f_join_bound_fold, 64);
    f_join_bound_fold.extend_from_slice(&[
        0x4f, 0x04, 0x40, 0x00, 0x0b, // if lo >=u 64 { unreachable }
        0x20, 1, 0x41, 8, 0x6a, 0x21, 3, // lo_next = lo + 8
        0x20, 3,
    ]);
    push_i32(&mut f_join_bound_fold, 64);
    f_join_bound_fold.extend_from_slice(&[
        0x49, 0x21, 4, // cond = (lo_next <u 64) defined at loop top!
        0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x6a, 0x21, 2, // acc += load(lo*4)
        0x20, 3, 0x21, 1, 0x20, 4, 0x0d, 0, 0x0b, 0x20, 2,
    ]);

    // 1: join_bound_unbounded(start: i32) -> i32
    // Same as 0, except `lo = start` (unbounded!) so `lo >=u 64` MUST NOT be eliminated!
    let mut f_join_bound_unbounded = vec![0x20, 0, 0x21, 1, 0x41, 7, 0x21, 2, 0x03, 0x40, 0x20, 1];
    push_i32(&mut f_join_bound_unbounded, 64);
    f_join_bound_unbounded.extend_from_slice(&[
        0x4f, 0x04, 0x40, 0x00, 0x0b, 0x20, 1, 0x41, 8, 0x6a, 0x21, 3, 0x20, 3,
    ]);
    push_i32(&mut f_join_bound_unbounded, 64);
    f_join_bound_unbounded.extend_from_slice(&[
        0x49, 0x21, 4, 0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x6a, 0x21, 2, 0x20, 3,
        0x21, 1, 0x20, 4, 0x0d, 0, 0x0b, 0x20, 2,
    ]);

    // 2: paired_store_diamond(x: i32) -> i32
    // Locals: 0=x, 1=addr, 2=r
    let mut f_paired_store_diamond = vec![
        0x20, 0, 0x41, 2, 0x74, 0x21, 1, // addr = x << 2
        0x20, 0, 0x41, 10, 0x4d, // x <=u 10
        0x04, 0x40, 0x20, 1, 0x20, 0, 0x41, 7, 0x6a, 0x36, 0x02, 0x00, // store(addr, x+7)
        0x20, 0, 0x41, 1, 0x6a, 0x21, 2, // r = x + 1
        0x05, 0x20, 1, 0x20, 0,
    ];
    push_i32(&mut f_paired_store_diamond, 99);
    f_paired_store_diamond.extend_from_slice(&[
        0x73, 0x36, 0x02, 0x00, // store(addr, x ^ 99)
        0x20, 0, 0x41, 2, 0x6a, 0x21, 2, // r = x + 2
        0x0b, 0x20, 1, 0x28, 0x02, 0x00, 0x20, 2, 0x73,
    ]);

    // 3: merge_two_ptr(arg: i32) -> i32
    // Locals: 0=arg, 1=lo, 2=mid, 3=hi, 4=i, 5=j, 6=k, 7=dst_ptr, 8=a, 9=b, 10=hash
    let mut f_merge_two_ptr = vec![
        0x41, 0, 0x21, 4, 0x03, 0x40, 0x20, 4, 0x41, 2, 0x74, 0x20, 4, 0x41, 31, 0x71, 0x41, 3,
        0x6c, 0x20, 4, 0x41, 5, 0x76, 0x6a, 0x36, 0x02, 0x00, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4,
    ];
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x49, 0x0d, 0, 0x0b, 0x20, 0]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[
        0x49, 0x04, 0x40, // if arg <u 64
        0x41, 0, 0x21, 1, // lo = 0
        0x20, 0, 0x41, 31, 0x71, 0x41, 1, 0x6a, 0x21, 2, // mid = (arg&31)+1
        0x20, 2, 0x41, 1, 0x74, 0x21, 3,    // raw_hi = mid * 2
        0x05, // else: adversarial lo = arg (>= 64), mid = 32, raw_hi = 64
        0x20, 0, 0x21, 1, 0x41, 32, 0x21, 2,
    ]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x21, 3, 0x0b]);
    // hi = min_u(raw_hi, 64)
    f_merge_two_ptr.extend_from_slice(&[0x20, 3]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x20, 3]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x49, 0x1b, 0x21, 3]);
    // mid = min_u(mid, 64)
    f_merge_two_ptr.extend_from_slice(&[0x20, 2]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x20, 2]);
    push_i32(&mut f_merge_two_ptr, 64);
    f_merge_two_ptr.extend_from_slice(&[0x49, 0x1b, 0x21, 2]);
    // i = lo, j = mid, k = lo, dst_ptr = 1024 + (lo << 2)
    f_merge_two_ptr.extend_from_slice(&[
        0x20, 1, 0x21, 4, 0x20, 2, 0x21, 5, 0x20, 1, 0x21, 6, 0x20, 1, 0x41, 2, 0x74,
    ]);
    push_i32(&mut f_merge_two_ptr, 1024);
    f_merge_two_ptr.extend_from_slice(&[
        0x6a, 0x21, 7, 0x02, 0x40, // block $exit
        // Pre-loop bypass (`arg == 999`) so `$exit` merges `(i, j, k)` as block parameters,
        // matching Rust/LLVM rotated `while i < mid && j < hi` loops while still letting
        // adversarial `arg = 64, 100` enter the slow fallback path!
        0x20, 0,
    ]);
    push_i32(&mut f_merge_two_ptr, 999);
    f_merge_two_ptr.extend_from_slice(&[
        0x46, 0x0d, 0, // if arg == 999 { br $exit }
        0x03, 0x40, // loop $hdr
        0x20, 4, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x21, 8, // a = src[i]
        0x20, 5, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x21, 9, // b = src[j]
        0x20, 8, 0x20, 9, 0x4d, // a <=u b
        0x04, 0x40, // arm_t
        0x20, 6, 0x41, 63, 0x4b, 0x04, 0x40, 0x00, 0x0b, // if k >u 63 { unreachable }
        0x20, 7, 0x20, 8, 0x36, 0x02, 0x00, 0x20, 4, 0x41, 1, 0x6a, 0x21, 4, 0x05, // arm_e
        0x20, 6, 0x41, 63, 0x4b, 0x04, 0x40, 0x00, 0x0b, // if k >u 63 { unreachable }
        0x20, 7, 0x20, 9, 0x36, 0x02, 0x00, 0x20, 5, 0x41, 1, 0x6a, 0x21, 5,
        0x0b, // tail1: k += 1; if i >=u mid { br $exit }
        0x20, 6, 0x41, 1, 0x6a, 0x21, 6, 0x20, 4, 0x20, 2, 0x4f, 0x0d, 1,
        // tail2: dst_ptr += 4; if j >=u hi { br $exit }; br $hdr
        0x20, 7, 0x41, 4, 0x6a, 0x21, 7, 0x20, 5, 0x20, 3, 0x4f, 0x0d, 1, 0x0c, 0, 0x0b,
        0x0b, // end loop, end block $exit
        // Hash dst[0..k] + (i<<16) ^ (j<<8) ^ k
        0x20, 4, 0x41, 16, 0x74, 0x20, 5, 0x41, 8, 0x74, 0x73, 0x20, 6, 0x73, 0x21, 10, 0x41, 0,
        0x21, 4, 0x02, 0x40, 0x20, 6, 0x45, 0x0d, 0, 0x03, 0x40, 0x20, 10, 0x41, 31, 0x6c, 0x20, 4,
        0x41, 2, 0x74,
    ]);
    push_i32(&mut f_merge_two_ptr, 1024);
    f_merge_two_ptr.extend_from_slice(&[
        0x6a, 0x28, 0x02, 0x00, 0x73, 0x21, 10, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x20, 6, 0x49,
        0x0d, 0, 0x0b, 0x0b, 0x20, 10,
    ]);

    // 4: int_zero_flags(x: i32) -> i32
    // Locals: 0=x, 1=cnt, 2=acc, 3=t
    let mut f_int_zero_flags = vec![
        0x20, 0, 0x41, 15, 0x71, 0x41, 1, 0x6a, 0x21, 1, // cnt = (x & 15) + 1
        0x20, 0, 0x21, 2, // acc = x
        0x03, 0x40, // loop: acc = (acc ^ cnt) + 17; cnt = cnt + (-1); br_if cnt
        0x20, 2, 0x20, 1, 0x73, 0x41, 17, 0x6a, 0x21, 2, 0x20, 1,
    ];
    push_i32(&mut f_int_zero_flags, -1);
    f_int_zero_flags.extend_from_slice(&[
        0x6a, 0x22, 1, 0x0d, 0, 0x0b,
        // t = x - 5; if t <s 0 { acc ^= 0x111 } else { acc ^= 0x222 }
        0x20, 0, 0x41, 5, 0x6b, 0x22, 3, 0x41, 0, 0x48, 0x04, 0x40, 0x20, 2,
    ]);
    push_i32(&mut f_int_zero_flags, 0x111);
    f_int_zero_flags.extend_from_slice(&[0x73, 0x21, 2, 0x05, 0x20, 2]);
    push_i32(&mut f_int_zero_flags, 0x222);
    f_int_zero_flags.extend_from_slice(&[
        0x73, 0x21, 2, 0x0b, // t = x * 3; if t == 0 { acc ^= 0x333 }
        0x20, 0, 0x41, 3, 0x6c, 0x22, 3, 0x45, 0x04, 0x40, 0x20, 2,
    ]);
    push_i32(&mut f_int_zero_flags, 0x333);
    f_int_zero_flags.extend_from_slice(&[
        0x73, 0x21, 2, 0x0b,
        // t = x & 0x55; if t == 0 { acc ^= 0x444 }; if t <s 0 { acc ^= 0x555 }
        0x20, 0,
    ]);
    push_i32(&mut f_int_zero_flags, 0x55);
    f_int_zero_flags.extend_from_slice(&[0x71, 0x22, 3, 0x45, 0x04, 0x40, 0x20, 2]);
    push_i32(&mut f_int_zero_flags, 0x444);
    f_int_zero_flags.extend_from_slice(&[
        0x73, 0x21, 2, 0x0b, 0x20, 3, 0x41, 0, 0x48, 0x04, 0x40, 0x20, 2,
    ]);
    push_i32(&mut f_int_zero_flags, 0x555);
    f_int_zero_flags.extend_from_slice(&[0x73, 0x21, 2, 0x0b, 0x20, 2]);

    // 5: macro_fuse_remat(n: i32) -> i32
    // Locals: 0=n(i32), 1=k(i32), 2=zr(f32), 3=zi(f32), 4=tmp(f32), 5=c(f32)
    let mut f_macro_fuse_remat = vec![
        0x20, 0, 0x41, 15, 0x71, 0xb3, // f32.convert_i32_u(n & 15)
        0x43, 0xcd, 0xcc, 0x4c, 0x3d, // 0.05f32
        0x94, 0x22, 5, 0x21, 2, // c = ..., zr = c
        0x43, 0x00, 0x00, 0x80, 0x3e, 0x21, 3, // zi = 0.25f32
        0x41, 0, 0x21, 1, // k = 0
        0x02, 0x40, // block $done
        0x03, 0x40, // loop
        0x20, 2, 0x20, 2, 0x94, 0x20, 3, 0x20, 3, 0x94, 0x92, 0x43, 0x00, 0x00, 0x80, 0x40,
        0x5e, // zr*zr + zi*zi > 4.0
        0x0d, 1, 0x20, 2, 0x20, 2, 0x94, 0x20, 3, 0x20, 3, 0x94, 0x93, 0x20, 5, 0x92, 0x21, 4,
        0x20, 2, 0x20, 2, 0x92, 0x20, 3, 0x94, 0x20, 5, 0x92, 0x21, 3, 0x20, 4, 0x21, 2, 0x20, 1,
        0x41, 2, 0x6a, 0x22, 1, // k += 2
    ];
    push_i32(&mut f_macro_fuse_remat, 100);
    f_macro_fuse_remat.extend_from_slice(&[
        0x47, 0x0d, 0, 0x0b, 0x0b, // if k != 100 { br 0 }
        0x20, 1, 0x20, 2, 0xbc, 0x6a, // return k + reinterpret(zr)
    ]);

    // 6: spill_forward(x: i32) -> i32
    // Locals: 0=x, 1..=16=v0..v15
    let mut f_spill_forward = Vec::new();
    for i in 0..16u8 {
        f_spill_forward.extend_from_slice(&[0x20, 0]);
        push_i32(&mut f_spill_forward, ((i as i32) + 1) * 131);
        f_spill_forward.extend_from_slice(&[0x6a, 0x21, i + 1]);
    }
    f_spill_forward.extend_from_slice(&[0x20, 16]);
    for i in (1..=15u8).rev() {
        f_spill_forward.extend_from_slice(&[0x20, i, 0x73, 0x41, 3, 0x6c]);
    }
    f_spill_forward.extend_from_slice(&[0x20, 2, 0x20, 15, 0x20, 1, 0x20, 16, 0x49, 0x1b, 0x6a]);

    let mut seed_bytes = Vec::with_capacity(1024);
    for k in 0u32..256 {
        seed_bytes.extend_from_slice(&(k.wrapping_mul(1664525) ^ 0x5a5a_1234).to_le_bytes());
    }
    let mut data_sec = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed_bytes.len() as u32);
    data_sec.extend_from_slice(&seed_bytes);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0]),
        section(5, &[1, 0x00, 1]), // 1 page = 64 KiB
        export_sec(&[
            ("join_bound_fold", 0, 0),
            ("join_bound_unbounded", 0, 1),
            ("paired_store_diamond", 0, 2),
            ("merge_two_ptr", 0, 3),
            ("int_zero_flags", 0, 4),
            ("macro_fuse_remat", 0, 5),
            ("spill_forward", 0, 6),
        ]),
        code_sec(&[
            enc_body(&[(4, 0x7f)], &f_join_bound_fold),
            enc_body(&[(4, 0x7f)], &f_join_bound_unbounded),
            enc_body(&[(2, 0x7f)], &f_paired_store_diamond),
            enc_body(&[(10, 0x7f)], &f_merge_two_ptr),
            enc_body(&[(3, 0x7f)], &f_int_zero_flags),
            enc_body(&[(1, 0x7f), (4, 0x7d)], &f_macro_fuse_remat),
            enc_body(&[(16, 0x7f)], &f_spill_forward),
        ]),
        section(11, &data_sec),
    ]);

    // 1. Verify Stage 2 IR invariants for each upgrade!
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .expect("valid");
    let xmod = admit_x64_module(validated.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..7)
        .map(|bi| lower_wasm_to_ir(validated.decoded(), &xmod, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &xmod, None).unwrap();
    let mut scratch = super::opt::Stage2Scratch::default();
    for ir in &mut irs {
        super::opt::optimize_func_stage2_with_options(ir, &xmod, &eff, false, None, &mut scratch)
            .unwrap();
        verify_ir(ir, &xmod).unwrap();
    }
    assert!(
        !irs[0]
            .blocks
            .iter()
            .any(|bb| matches!(bb.term, Term::Unreachable)),
        "join_bound_fold must eliminate lo >=u 64 trap via refine_join_param_bounds"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .any(|bb| matches!(bb.term, Term::Unreachable)),
        "join_bound_unbounded must NOT eliminate lo >=u 64 when entry lo is unbounded"
    );
    assert_eq!(
        irs[2].blocks.len(),
        1,
        "paired_store_diamond must if-convert to a single basic block"
    );
    let diamond_stores = irs[2].blocks[0]
        .insts
        .iter()
        .filter(|ins| matches!(ins.op, Op::Store { .. }))
        .count();
    let diamond_sels = irs[2].blocks[0]
        .insts
        .iter()
        .filter(|ins| matches!(ins.op, Op::CmpSelect { .. }))
        .count();
    assert_eq!(diamond_stores, 1, "paired_store_diamond must emit 1 Store");
    assert!(
        diamond_sels >= 2,
        "paired_store_diamond must emit CmpSelect for store val + merged r"
    );
    let has_branchless_merge_hdr = irs[3].blocks.iter().any(|bb| {
        bb.is_loop_header
            && bb
                .insts
                .iter()
                .filter(|ins| matches!(ins.op, Op::CmpSelect { .. }))
                .count()
                >= 2
            && bb
                .insts
                .iter()
                .any(|ins| matches!(ins.op, Op::Store { .. }))
    });
    assert!(
        has_branchless_merge_hdr,
        "merge_two_ptr must version into a branchless CmpSelect + single Store fast loop"
    );

    // 2. Compile for x64-v2, x64-v3, x64-v4, --guard-pages, --spectre-mitigations, and AArch64!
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
    let so_gp = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            guard_pages: true,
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

    // 3. Verify bit-exact parity (including trap codes!) against safe-Rust `wtime-runtime`!
    let calls: Vec<(&str, u32)> = vec![
        ("join_bound_fold", 0),
        ("join_bound_fold", 0x1234_5678),
        ("join_bound_unbounded", 0),
        ("join_bound_unbounded", 56),
        ("join_bound_unbounded", 64),          // MUST trap Unreachable!
        ("join_bound_unbounded", 0xffff_ffff), // MUST trap Unreachable!
        ("paired_store_diamond", 0),
        ("paired_store_diamond", 10),
        ("paired_store_diamond", 11),
        ("paired_store_diamond", 16383), // exact last valid word
        ("paired_store_diamond", 16384), // MUST trap OOB!
        ("paired_store_diamond", 0xffff_ffff), // MUST trap OOB!
        ("merge_two_ptr", 0),            // width=1 (fast path)
        ("merge_two_ptr", 3),            // width=4 (fast path)
        ("merge_two_ptr", 15),           // width=16 (fast path)
        ("merge_two_ptr", 31),           // width=32 (fast path, hi=64 exact!)
        ("merge_two_ptr", 64),           // adversarial slow path -> MUST trap Unreachable!
        ("merge_two_ptr", 100),          // adversarial slow path -> MUST trap Unreachable!
        ("int_zero_flags", 0),
        ("int_zero_flags", 1),
        ("int_zero_flags", 5),
        ("int_zero_flags", 0x55),
        ("int_zero_flags", 0xaa),
        ("int_zero_flags", i32::MIN as u32), // i32::MIN - 5 overflows signed -> MUST NOT mis-reuse ZF!
        ("int_zero_flags", i32::MAX as u32),
        ("int_zero_flags", 0xffff_ffff),
        ("macro_fuse_remat", 0),
        ("macro_fuse_remat", 3),
        ("macro_fuse_remat", 12),
        ("macro_fuse_remat", 15),
        ("spill_forward", 0),
        ("spill_forward", 1),
        ("spill_forward", 0x7fff_ffff),
        ("spill_forward", 0x8000_0000),
        ("spill_forward", 0xdead_beef),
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
            Err(e) => {
                let code = match e.trap_code {
                    Some(wtime_types::TrapCode::Unreachable) => 1u8,
                    Some(wtime_types::TrapCode::MemoryOutOfBounds) => 2u8,
                    other => panic!("{name}({arg:#x}) unexpected trap {other:?}"),
                };
                expected.push(Err(code));
            }
            other => panic!("{name}({arg:#x}) unexpected outcome {other:?}"),
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, so_gp, so_spectre, expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-scalar-gap");
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
        }
        for (name, bytes, req_avx2, req_avx512) in [
            ("v2.so", &so_v2, false, false),
            ("v3.so", &so_v3, true, false),
            ("v4.so", &so_v4, true, true),
            ("gp.so", &so_gp, false, false),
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

#[test]
fn x64_scalar_gap_audit_regressions() {
    // Targeted regressions for the three soundness/stability audit findings:
    //  1. `bad_select_bound`: `if x <u 10 { x } else { 100_000 }` with `x <=u 15` MUST NOT be
    //     treated as `min_u(x, 10) <=u x` by `unwrap_min_u_src` (must trap OOB for x >= 10!).
    //  2. `merge_hdr_call_indirect`: 2-pointer merge loop whose `hdr` contains `Op::CallIndirect`
    //     MUST be skipped cleanly by `if_convert_two_ptr_merge_loops` (no debug panic / SSA corruption).
    //  3. `chained_two_merge_loops`: two consecutive 2-pointer merge loops where loop 1 exits into
    //     loop 2's preheader MUST not panic on `edge_in[ri]` and must preserve bit-exact parity.
    let push_i32 = |v: &mut Vec<u8>, mut val: i32| {
        v.push(0x41);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    // Func 0: cmp_le_u(a: i32, b: i32) -> i32 (table[0] for CallIndirect)
    let f_cmp_le_u = vec![0x20, 0, 0x20, 1, 0x4d];

    // Func 1: bad_select_bound(arg: i32) -> i32
    // x = arg & 15 (so x <=u 15);
    // p = if (arg & 16) != 0 { 0 } else { if x <u 10 { x } else { 100_000 } };
    // return load32(p)  <-- at join block, `p` MUST NOT inherit `x <=u 15`!
    // Locals: 0=arg, 1=x, 2=p
    let mut f_bad_select = vec![
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // x = arg & 15
        0x20, 0, 0x41, 16, 0x71, // (arg & 16) != 0
        0x04, 0x40, 0x41, 0, 0x21, 2,    // p = 0
        0x05, // else: p = select(x, 100_000, x <u 10)
        0x20, 1,
    ];
    push_i32(&mut f_bad_select, 100_000);
    f_bad_select.extend_from_slice(&[
        0x20, 1, 0x41, 10, 0x49, 0x1b, 0x21, 2,    // p = (x <u 10) ? x : 100_000
        0x0b, // join block: load32(p) (1 page = 65536 B, so p=100_000 MUST trap OOB!)
        0x20, 2, 0x28, 0x02, 0x00,
    ]);

    // Helper to build a single 2-pointer merge loop body (`hdr` using either direct `a <=u b` or `call_indirect 0`).
    let append_merge_loop = |code: &mut Vec<u8>, use_call_indirect: bool, dst_base: i32| {
        // Assumes locals: 0=arg, 1=lo, 2=mid, 3=hi, 4=i, 5=j, 6=k, 7=dst_ptr, 8=a, 9=b
        code.extend_from_slice(&[
            0x20, 1, 0x21, 4, 0x20, 2, 0x21, 5, 0x20, 1, 0x21, 6, 0x20, 1, 0x41, 2, 0x74,
        ]);
        push_i32(code, dst_base);
        code.extend_from_slice(&[0x6a, 0x21, 7, 0x02, 0x40, 0x20, 0]);
        push_i32(code, 999);
        code.extend_from_slice(&[
            0x46, 0x0d, 0, // if arg == 999 { br $exit }
            0x03, 0x40, // loop $hdr
            0x20, 4, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x21, 8, // a = src[i]
            0x20, 5, 0x41, 2, 0x74, 0x28, 0x02, 0x00, 0x21, 9, // b = src[j]
            0x20, 8, 0x20, 9,
        ]);
        if use_call_indirect {
            // call_indirect type 0 (i32, i32) -> i32, table 0, idx = 0
            code.extend_from_slice(&[0x41, 0, 0x11, 0, 0]);
        } else {
            code.push(0x4d); // a <=u b
        }
        code.extend_from_slice(&[
            0x04, 0x40, // arm_t
            0x20, 6, 0x41, 63, 0x4b, 0x04, 0x40, 0x00, 0x0b, // if k >u 63 { unreachable }
            0x20, 7, 0x20, 8, 0x36, 0x02, 0x00, 0x20, 4, 0x41, 1, 0x6a, 0x21, 4,
            0x05, // arm_e
            0x20, 6, 0x41, 63, 0x4b, 0x04, 0x40, 0x00, 0x0b, // if k >u 63 { unreachable }
            0x20, 7, 0x20, 9, 0x36, 0x02, 0x00, 0x20, 5, 0x41, 1, 0x6a, 0x21, 5,
            0x0b, // tail1: k += 1; if i >=u mid { br $exit }
            0x20, 6, 0x41, 1, 0x6a, 0x21, 6, 0x20, 4, 0x20, 2, 0x4f, 0x0d, 1,
            // tail2: dst_ptr += 4; if j >=u hi { br $exit }; br $hdr
            0x20, 7, 0x41, 4, 0x6a, 0x21, 7, 0x20, 5, 0x20, 3, 0x4f, 0x0d, 1, 0x0c, 0, 0x0b, 0x0b,
        ]);
    };

    let build_merge_setup = |code: &mut Vec<u8>| {
        code.extend_from_slice(&[
            0x41, 0, 0x21, 4, 0x03, 0x40, 0x20, 4, 0x41, 2, 0x74, 0x20, 4, 0x41, 15, 0x71, 0x41, 5,
            0x6c, 0x36, 0x02, 0x00, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4,
        ]);
        push_i32(code, 64);
        code.extend_from_slice(&[
            0x49, 0x0d, 0, 0x0b, 0x41, 0, 0x21, 1, 0x20, 0, 0x41, 15, 0x71, 0x41, 1, 0x6a, 0x21, 2,
            0x20, 2, 0x41, 1, 0x74, 0x21, 3,
        ]);
        // Clamp hi = min_u(hi, 64), mid = min_u(mid, 64)
        code.extend_from_slice(&[0x20, 3]);
        push_i32(code, 64);
        code.extend_from_slice(&[0x20, 3]);
        push_i32(code, 64);
        code.extend_from_slice(&[0x49, 0x1b, 0x21, 3, 0x20, 2]);
        push_i32(code, 64);
        code.extend_from_slice(&[0x20, 2]);
        push_i32(code, 64);
        code.extend_from_slice(&[0x49, 0x1b, 0x21, 2]);
    };

    // Func 2: merge_hdr_call_indirect(arg: i32) -> i32
    let mut f_merge_hdr_call = Vec::new();
    build_merge_setup(&mut f_merge_hdr_call);
    append_merge_loop(&mut f_merge_hdr_call, true, 1024);
    f_merge_hdr_call.extend_from_slice(&[0x20, 6, 0x20, 4, 0x41, 8, 0x74, 0x73]);

    // Func 3: chained_two_merge_loops(arg: i32) -> i32
    // Two back-to-back merge loops in the SAME function (loop 1 exits directly into loop 2 setup!).
    let mut f_chained_merges = Vec::new();
    build_merge_setup(&mut f_chained_merges);
    append_merge_loop(&mut f_chained_merges, false, 1024);
    f_chained_merges.extend_from_slice(&[0x20, 6, 0x21, 10]); // save k1
    append_merge_loop(&mut f_chained_merges, false, 2048);
    f_chained_merges.extend_from_slice(&[0x20, 10, 0x20, 6, 0x6a, 0x20, 4, 0x73]);

    let mut data_sec = vec![1, 0, 0x41, 0, 0x0b];
    let mut seed_bytes = Vec::with_capacity(256);
    for k in 0u32..64 {
        seed_bytes.extend_from_slice(&(k.wrapping_mul(97) ^ 0x1234_5678).to_le_bytes());
    }
    leb_u32(&mut data_sec, seed_bytes.len() as u32);
    data_sec.extend_from_slice(&seed_bytes);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[0x7f]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 1, 1, 1]),
        section(4, &[1, 0x70, 0x00, 1]), // table 0: funcref min=1
        section(5, &[1, 0x00, 1]),       // memory: 1 page
        export_sec(&[
            ("bad_select_bound", 0, 1),
            ("merge_hdr_call_indirect", 0, 2),
            ("chained_two_merge_loops", 0, 3),
        ]),
        section(9, &[1, 0, 0x41, 0, 0x0b, 1, 0]), // elem: table[0] = func 0
        code_sec(&[
            enc_body(&[], &f_cmp_le_u),
            enc_body(&[(2, 0x7f)], &f_bad_select),
            enc_body(&[(9, 0x7f)], &f_merge_hdr_call),
            enc_body(&[(10, 0x7f)], &f_chained_merges),
        ]),
        section(11, &data_sec),
    ]);

    // Verify Stage 2 IR passes `verify_ir` cleanly for all functions (no panic, valid SSA).
    let validated =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits())
            .expect("valid");
    let xmod = admit_x64_module(validated.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..4)
        .map(|bi| lower_wasm_to_ir(validated.decoded(), &xmod, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &xmod, None).unwrap();
    let mut scratch = super::opt::Stage2Scratch::default();
    for ir in &mut irs {
        super::opt::optimize_func_stage2_with_options(ir, &xmod, &eff, false, None, &mut scratch)
            .unwrap();
        verify_ir(ir, &xmod).unwrap();
    }

    let so_v2 = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_gp = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            isa: TargetIsa::default(),
            guard_pages: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();

    let calls: Vec<(&str, u32)> = vec![
        ("bad_select_bound", 0),
        ("bad_select_bound", 8),
        ("bad_select_bound", 10), // p = 100_000 -> MUST trap OOB!
        ("bad_select_bound", 15), // p = 100_000 -> MUST trap OOB!
        ("bad_select_bound", 16), // takes `p = 0` arm -> succeeds!
        ("merge_hdr_call_indirect", 0),
        ("merge_hdr_call_indirect", 7),
        ("merge_hdr_call_indirect", 15),
        ("chained_two_merge_loops", 0),
        ("chained_two_merge_loops", 7),
        ("chained_two_merge_loops", 15),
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
            Err(e) => {
                let code = match e.trap_code {
                    Some(wtime_types::TrapCode::Unreachable) => 1u8,
                    Some(wtime_types::TrapCode::MemoryOutOfBounds) => 2u8,
                    other => panic!("{name}({arg:#x}) unexpected trap {other:?}"),
                };
                expected.push(Err(code));
            }
            other => panic!("{name}({arg:#x}) unexpected outcome {other:?}"),
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_gp, expected);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-scalar-gap-audit");
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
        }
        for (name, bytes) in [("v2.so", &so_v2), ("gp.so", &so_gp)] {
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

/// Pillar 1 tests:
/// - `V128Shift` constant-immediate lowering across all 8 lane-shift opcodes & modulo masks (`0, 1, 15, 16, 31, 32, 63, 64, -1`)
/// - `V128_UN_I32X4_EXTEND_LOW_I8X16_U` (`vpmovzxbd`/`pmovzxbd`) fusion for both extend-chain AND 4-lane extract+splat/replace
///   plus `GvnKey::V128Un` deduplication
/// - Variable-stride 4× loop unrolling (`UnrollStep::VarInc`) with wrap-around boundary edge cases (`u32::MAX` near-wrap, step=0, remainders)
#[test]
fn x64_final_stretch_p1_simd_shift_pmovzxbd_and_var_stride_unroll() {
    use super::ir::{Op, V128_UN_I32X4_EXTEND_LOW_I8X16_U};
    use super::lower::TargetIsa;

    let enc_simd_op = |buf: &mut Vec<u8>, op: u32| {
        buf.push(0xfd);
        leb_u32(buf, op);
    };

    // f0(arg: i32) -> i32: tests both `vpmovzxbd` patterns on the SAME vector (GVN must deduplicate
    // to ONE `V128Un(0xfe01)`) AND all 8 constant-immediate SIMD shifts including edge counts!
    let mut b0 = Vec::new();
    // Load 4 bytes from mem[0] (write `arg` and `arg ^ 0x5a3c91e7` into mem[0..8] first).
    b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0x36, 2, 0]); // mem[0] = arg
    b0.push(0x41);
    b0.push(4);
    b0.push(0x20);
    b0.push(0);
    b0.push(0x41);
    leb_i32(&mut b0, 0x5a3c_91e7u32 as i32);
    b0.extend_from_slice(&[0x73, 0x36, 2, 0]); // mem[4] = arg ^ 0x5a3c91e7
    // local 1 (v128) = v128.load(0)
    b0.push(0x41);
    b0.push(0);
    enc_simd_op(&mut b0, 0); // v128.load
    b0.extend_from_slice(&[2, 0, 0x21, 1]);
    // Pattern A: i32x4.splat(i8x16.extract_lane_u 0) + replace_lane 1,2,3 -> local 2 (v128)
    b0.extend_from_slice(&[0x20, 1]);
    enc_simd_op(&mut b0, 22); // i8x16.extract_lane_u 0
    b0.push(0);
    enc_simd_op(&mut b0, 17); // i32x4.splat
    for lane in 1u8..4 {
        b0.extend_from_slice(&[0x20, 1]);
        enc_simd_op(&mut b0, 22); // i8x16.extract_lane_u
        b0.push(lane);
        enc_simd_op(&mut b0, 28); // i32x4.replace_lane
        b0.push(lane);
    }
    b0.extend_from_slice(&[0x21, 2]);
    // Pattern B: i32x4.extend_low_i16x8_u(i16x8.extend_low_i8x16_u(local 1)) -> local 3 (v128)
    // Must fuse to V128Un(0xfe01) AND GVN-deduplicate with local 2!
    b0.extend_from_slice(&[0x20, 1]);
    enc_simd_op(&mut b0, 137); // i16x8.extend_low_i8x16_u (0xfd89)
    enc_simd_op(&mut b0, 169); // i32x4.extend_low_i16x8_u (0xfda9)
    b0.extend_from_slice(&[0x21, 3]);
    // Apply constant-immediate shifts: shl 31 -> shr_s 31 -> shr_u 5 -> i16x8.shl 0 (elided!)
    // -> i16x8.shr_s 19 (masks to 3) -> i16x8.shr_u 32 (masks to 0!) -> i64x2.shl 65 (masks to 1)
    // -> i64x2.shr_u -1 (masks to 63).
    b0.extend_from_slice(&[0x20, 2]);
    for &(sop, cnt) in &[
        (171u32, 31i32), // i32x4.shl
        (172, 31),       // i32x4.shr_s
        (173, 5),        // i32x4.shr_u
        (139, 0),        // i16x8.shl 0
        (140, 19),       // i16x8.shr_s 19 -> 3
        (141, 32),       // i16x8.shr_u 32 -> 0
        (203, 65),       // i64x2.shl 65 -> 1
        (205, -1),       // i64x2.shr_u -1 -> 63
    ] {
        b0.push(0x41);
        leb_i32(&mut b0, cnt);
        enc_simd_op(&mut b0, sop);
    }
    b0.extend_from_slice(&[0x20, 3]);
    enc_simd_op(&mut b0, 174); // i32x4.add
    b0.extend_from_slice(&[0x21, 2]);
    // Sum all 4 i32 lanes of local 2.
    b0.extend_from_slice(&[0x20, 2]);
    enc_simd_op(&mut b0, 27); // i32x4.extract_lane 0
    b0.push(0);
    for lane in 1u8..4 {
        b0.extend_from_slice(&[0x20, 2]);
        enc_simd_op(&mut b0, 27);
        b0.push(lane);
        b0.push(0x6a); // i32.add
    }

    // f1(packed: i32) -> i32: variable-stride arithmetic loop `i = start; while i <u lim { acc += i; i += step }`
    // Packed input selects `(start, lim, step)` test cases including near-u32::MAX boundaries!
    // Use 3 separate helpers? Easier: f1(mode) -> i32 where mode selects `(start, lim, step)`:
    // mode 0: (0, 257, 3)         -> dynamic unroll + rem
    // mode 1: (5, 1000, 7)        -> dynamic unroll + rem
    // mode 2: (10, 10, 0)         -> step = 0, 0 iters (must fail Guard 1 and exit via scalar)
    // mode 3: (0xffff_fff8, 0xffff_ffff, 1) -> L == 2^32 - 1, S == 1 (passes Guard 3!)
    // mode 4: (0xffff_fff4, 0xffff_fffe, 2) -> L == 2^32 - 2, S == 2 (L == 0 - S boundary!)
    // mode 5: (0xffff_fff5, 0xffff_ffff, 2) -> L == 2^32 - 1, S == 2 (fails Guard 3 -> scalar!)
    // mode 6: (0, 3, 1)           -> L < 4 (fails Guard 2 -> scalar)
    // mode 7: (2, 100, 30)        -> S > L/4 (fails Guard 2 -> scalar)
    // Wait: f1 takes (start, lim, step) inside mem[16..28] set by a tiny helper, OR just decode `mode`
    // into `(local 1=i, local 2=lim, local 3=step)` via simple branches! Even cleaner: use a
    // non-inlined (or directly exported) 3-param internal helper? No, `bench`/`oracle_driver` calls
    // `(i32) -> i32`, so decoding `mode` into locals `(i, lim, step)` in `f1` works cleanly and
    // keeps `lim` and `step` dynamic loop-invariants!
    let mut b1 = Vec::new();
    // Write 8 test triples `(start, lim, step)` into mem[64..] and load by `mode & 7`.
    let cases: [(u32, u32, u32); 8] = [
        (0, 257, 3),
        (5, 1000, 7),
        (10, 10, 0),
        (0xffff_fff8, 0xffff_ffff, 1),
        (0xffff_fff4, 0xffff_fffe, 2),
        (0xffff_fff5, 0xffff_ffff, 2),
        (0, 3, 1),
        (2, 100, 30),
    ];
    for (ci, &(st, lm, sp)) in cases.iter().enumerate() {
        let base = 64 + ci * 12;
        for (k, val) in [st, lm, sp].iter().enumerate() {
            b1.push(0x41);
            leb_i32(&mut b1, (base + k * 4) as i32);
            b1.push(0x41);
            leb_i32(&mut b1, *val as i32);
            b1.extend_from_slice(&[0x36, 2, 0]);
        }
    }
    // local 4 = 64 + (arg & 7) * 12 (64 in signed LEB128 is [0xc0, 0x00])
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 7, 0x71, 0x41, 12, 0x6c, 0x41, 0xc0, 0x00, 0x6a, 0x21, 4,
    ]);
    // local 1 = start, local 2 = lim, local 3 = step, local 5 = acc = 0
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 0, 0x21, 1]);
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 4, 0x21, 2]);
    b1.extend_from_slice(&[0x20, 4, 0x28, 2, 8, 0x21, 3]);
    b1.extend_from_slice(&[0x41, 0, 0x21, 5]);
    // if start <u lim { do { acc = acc*31 + i; i += step; } while i <u lim }
    b1.extend_from_slice(&[
        0x20, 1, 0x20, 2, 0x49, 0x04, 0x40, // if i <u lim
        0x03, 0x40, // loop
        0x20, 5, 0x41, 31, 0x6c, 0x20, 1, 0x6a, 0x21, 5, // acc = acc * 31 + i
        0x20, 1, 0x20, 3, 0x6a, 0x22, 1, // i = i + step
        0x20, 2, 0x49, 0x0d, 0, // br_if 0 (i <u lim)
        0x0b, 0x0b, // end loop, end if
        0x20, 5, // return acc
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("simd_f", 0, 0), ("var_unroll", 0, 1), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7b)], &b0), enc_body(&[(5, 0x7f)], &b1)]),
    ]);

    // 1. Verify Stage 2 IR: f0 has EXACTLY ONE `V128Un(V128_UN_I32X4_EXTEND_LOW_I8X16_U)` (fused + GVN-deduped!)
    //    and f1 has 4× unrolled variable-stride loop (4× `I32BinImm(Mul, _, 31)` in one block)!
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
    }
    let zxbd_cnt: usize = irs[0]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::V128Un {
                    op: V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        zxbd_cnt, 1,
        "f0 must fuse both patterns and GVN-deduplicate to exactly 1 V128_UN_I32X4_EXTEND_LOW_I8X16_U"
    );
    let has_4x_var_unroll = irs[1].blocks.iter().any(|bb| {
        bb.is_loop_header
            && bb
                .insts
                .iter()
                .filter(|i| matches!(i.op, Op::I32BinImm(super::ir::IntBinOp::Mul, _, 31)))
                .count()
                == 4
    });
    assert!(
        has_4x_var_unroll,
        "f1 dynamic variable-stride loop must be 4× unrolled by unroll_counted_loops_4x"
    );

    // 2. Compile for x86-64-v2 (SSE2/SSE4.1), x86-64-v3 (AVX2), and x86-64-v4 (AVX-512) and check
    //    disasm + native oracle parity!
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
    let mk_opts = |isa: TargetIsa| super::X64CompileOptions {
        isa,
        verify: true,
        ..Default::default()
    };
    let so_v2 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2)).unwrap();
    let so_v3 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3)).unwrap();
    let so_v4 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-p1-parity");
        let disasm_so = |name: &str, bytes: &[u8]| -> String {
            let p = root.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            let out = std::process::Command::new("objdump")
                .args(["-d", "-M", "intel"])
                .arg(&p)
                .output()
                .expect("objdump must succeed");
            assert!(out.status.success());
            let txt = String::from_utf8(out.stdout).unwrap();
            assert!(!txt.contains("(bad)"), "{name} has (bad) disasm:\n{txt}");
            txt
        };
        let d_v2 = disasm_so("v2.so", &so_v2);
        let d_v3 = disasm_so("v3.so", &so_v3);
        let _d_v4 = disasm_so("v4.so", &so_v4);
        assert!(d_v2.contains("pmovzxbd"), "v2 must emit pmovzxbd");
        assert!(d_v2.contains("pslld"), "v2 must emit immediate pslld");
        assert!(d_v3.contains("vpmovzxbd"), "v3 must emit vpmovzxbd");
        assert!(d_v3.contains("vpslld"), "v3 must emit immediate vpslld");
        assert!(d_v3.contains("vpsrad"), "v3 must emit immediate vpsrad");

        if let Some(driver) = super::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let calls: Vec<(&str, u32)> = vec![
                ("simd_f", 0x0000_0000),
                ("simd_f", 0x80ff_017f),
                ("simd_f", 0xdead_beef),
                ("var_unroll", 0),
                ("var_unroll", 1),
                ("var_unroll", 2),
                ("var_unroll", 3),
                ("var_unroll", 4),
                ("var_unroll", 5),
                ("var_unroll", 6),
                ("var_unroll", 7),
            ];
            let cfg = wtime_runtime::Config {
                features: super::module::x64_validate_features(),
                limits: super::module::x64_validate_limits(),
            };
            let engine = wtime_runtime::Engine::new(cfg).unwrap();
            let rt_mod = engine.compile(&wasm).unwrap();
            let mut store = wtime_runtime::Store::new(&engine);
            let inst = wtime_runtime::Linker::new(&engine)
                .instantiate(&mut store, &rt_mod)
                .unwrap();
            let mut expected = Vec::new();
            for &(name, arg) in &calls {
                let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                    unreachable!()
                };
                match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
                    Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                        wtime_runtime::Value::I32(v) => expected.push(v as u32),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{name}({arg:#x}) unexpected {other:?}"),
                }
            }
            let mut script = String::new();
            for &(name, arg) in &calls {
                script.push_str(&format!("call {name} {arg:x}\n"));
            }
            let mut variants: Vec<&str> = vec!["v2.so"];
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                variants.push("v3.so");
            }
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512dq")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
            {
                variants.push("v4.so");
            }
            for vname in variants {
                let p = root.0.join(vname);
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
                assert!(out.status.success(), "{vname} failed: {out:?}");
                let stdout = std::str::from_utf8(&out.stdout).unwrap();
                let mut lines = stdout.lines();
                assert_eq!(lines.next(), Some("NEW_OK"));
                for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                    let line = lines.next().unwrap();
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let rc: i32 = parts[1].parse().unwrap();
                    let res = u64::from_str_radix(parts[2], 16).unwrap();
                    let trap: u8 = parts[3].parse().unwrap();
                    assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(exp)),
                        "{vname} #{idx} {cname}({arg:#x}) mismatch"
                    );
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4);
}

/// Pillar 2 tests:
/// - Pure nested `f32` outer-loop SIMD vectorization (`Op::SimdOuterLoop`) across SSE2 (`v2`),
///   AVX2 (`v3`), AVX-512 (`v4`), and Spectre (must NOT emit `SimdOuterLoop`)
/// - Tests 2×-unrolled Mandelbrot-style loop (constant `0..35` non-multiple of 4/8/16!) AND
///   dynamic-bound loop testing trip counts `0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33`, plus
///   **NaN, +Inf, -Inf, ±0.0** inputs across ALL 6 FP break comparisons (`gt`, `ge`, `lt`, `le`, `eq`, `ne`),
///   both `break_on_true = true` and `break_on_true = false`, and caller `Xmm8..Xmm13` preservation!
#[test]
fn x64_final_stretch_p2_outer_simd_loop_disasm_nan_and_parity() {
    use super::ir::Op;
    use super::lower::TargetIsa;

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };

    // Helper: builds a pure nested f32 loop `(end_or_mode: i32) -> i32` where `px in start..end`,
    // `x0 = f32.convert_i32_u(px) * 0.1 - 1.5 + cy`, running an inner loop up to `max_it = 20`:
    //   `if cmp_op(x, thresh) { break with it }` (if `break_on_true`), or `if !cmp_op { break }`
    //   `x = x * x + x0; it += 1`
    // When `arg == -1`, sets `cy = f32::NAN`; when `arg == -2`, `cy = f32::INFINITY`;
    // when `arg == -3`, `cy = -0.0`; otherwise `end = arg` (with `start = 0`, `cy = 0.05`)!
    // Wait: for `arg < 0`, we fix `end = 19` (tests partial tails across W=4/8/16 with NaN/Inf/-0.0!).
    let make_cmp_loop_body = |cmp_opcode: u8, break_on_true: bool, thresh: f32| -> Vec<u8> {
        // param 0: mode_or_end (i32)
        // locals: 1=end(i32), 2=px(i32), 3=total(i32), 4=it(i32), 5=cy(f32), 6=x0(f32), 7=x(f32)
        let mut b = Vec::new();
        // if mode == -1 -> cy = NaN, end = 19; else if mode == -2 -> cy = +Inf, end = 19;
        // else if mode == -3 -> cy = -0.0, end = 19; else -> cy = 0.05, end = mode
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40]); // if arg == -1
        enc_f32(&mut b, f32::NAN);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7e, 0x46, 0x04, 0x40]); // if arg == -2
        enc_f32(&mut b, f32::INFINITY);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        b.extend_from_slice(&[0x20, 0, 0x41, 0x7d, 0x46, 0x04, 0x40]); // if arg == -3
        enc_f32(&mut b, -0.0f32);
        b.extend_from_slice(&[0x21, 5, 0x41, 19, 0x21, 1, 0x05]);
        enc_f32(&mut b, 0.05f32);
        b.extend_from_slice(&[0x21, 5, 0x20, 0, 0x21, 1, 0x0b, 0x0b, 0x0b]);

        // if end >u 0: bottom-tested outer loop `px = 0..end`
        b.extend_from_slice(&[
            0x41, 0, 0x21, 3, 0x20, 1, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b,
        ]);
        b.extend_from_slice(&[0x41, 0, 0x21, 2]);
        // loop $outer
        b.extend_from_slice(&[0x03, 0x40]);
        // x0 = (f32)px * 0.1 - 1.5 + cy
        b.extend_from_slice(&[0x20, 2, 0xb3]); // f32.convert_i32_u
        enc_f32(&mut b, 0.1f32);
        b.push(0x94); // f32.mul
        enc_f32(&mut b, -1.5f32);
        b.push(0x92); // f32.add
        b.extend_from_slice(&[0x20, 5, 0x92, 0x21, 6]); // + cy -> x0
        b.extend_from_slice(&[0x41, 0, 0x21, 4]); // it = 0
        b.extend_from_slice(&[0x20, 6, 0x21, 7]); // x = x0
        // block $inner_done (result i32)
        b.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40]);
        // Check `cmp_opcode(x, thresh)`
        b.extend_from_slice(&[0x20, 7]);
        enc_f32(&mut b, thresh);
        b.push(cmp_opcode);
        if !break_on_true {
            b.push(0x45); // i32.eqz -> invert branch condition (tests break_on_true = false!)
        }
        b.extend_from_slice(&[0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b]); // if break -> br $inner_done(it)
        // x = x * x + x0; it += 1; if it != 20 -> br $inner; else br $inner_done(20)
        b.extend_from_slice(&[
            0x20, 7, 0x20, 7, 0x94, 0x20, 6, 0x92, 0x21, 7, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41,
            20, 0x47, 0x0d, 0, 0x0b, 0x41, 20,
            0x0b, // end loop, fallthrough 20, end block -> leaves res_it on stack
        ]);
        // total += res_it; px += 1; if px != end -> br $outer
        b.extend_from_slice(&[
            0x20, 3, 0x6a, 0x21, 3, 0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x20, 1, 0x47, 0x0d, 0,
            0x0b, // end $outer
            0x20, 3,
        ]);
        b
    };

    // Build a 2×-unrolled Mandelbrot-style constant-bound loop `0..35` (non-multiple of 4, 8, 16!)
    // plus a caller function that holds 6 live f32 values across a call to `mandel_35` to verify
    // `Xmm8..Xmm13` callee-save preservation!
    let mut bm = Vec::new();
    // param 0: py (i32)
    // locals: 1=px(i32), 2=total(i32), 3=it(i32), 4=cy(f32), 5=cx(f32), 6=zr(f32), 7=zi(f32), 8=zr2(f32), 9=zi2(f32), 10=zr1(f32), 11=zi1(f32)
    bm.extend_from_slice(&[0x20, 0, 0xb3]);
    enc_f32(&mut bm, 0.03f32);
    bm.push(0x94);
    enc_f32(&mut bm, -0.5f32);
    bm.extend_from_slice(&[0x92, 0x21, 4]); // cy
    bm.extend_from_slice(&[0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2]);
    bm.extend_from_slice(&[0x03, 0x40]); // $outer (0..35)
    bm.extend_from_slice(&[0x20, 1, 0xb3]);
    enc_f32(&mut bm, 0.08f32);
    bm.push(0x94);
    enc_f32(&mut bm, -2.0f32);
    bm.extend_from_slice(&[0x92, 0x21, 5]); // cx
    bm.extend_from_slice(&[0x41, 0, 0x21, 3]);
    enc_f32(&mut bm, 0.0);
    bm.extend_from_slice(&[0x21, 6]);
    enc_f32(&mut bm, 0.0);
    bm.extend_from_slice(&[0x21, 7]);
    bm.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40]); // block $done(i32) { loop $in
    // Step 0: zr2 = zr*zr, zi2 = zi*zi; if zr2 + zi2 > 4.0 -> br $done(it)
    bm.extend_from_slice(&[
        0x20, 6, 0x20, 6, 0x94, 0x21, 8, 0x20, 7, 0x20, 7, 0x94, 0x21, 9, 0x20, 8, 0x20, 9, 0x92,
    ]);
    enc_f32(&mut bm, 4.0);
    bm.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b]); // f32.gt
    // Step 1: zi1 = (zr + zr)*zi + cy; zr1 = (zr2 - zi2) + cx; if zr1^2 + zi1^2 > 4.0 -> br $done(it + 1)
    bm.extend_from_slice(&[
        0x20, 6, 0x20, 6, 0x92, 0x20, 7, 0x94, 0x20, 4, 0x92, 0x21, 11, 0x20, 8, 0x20, 9, 0x93,
        0x20, 5, 0x92, 0x21, 10, 0x20, 10, 0x20, 10, 0x94, 0x21, 8, 0x20, 11, 0x20, 11, 0x94, 0x21,
        9, 0x20, 8, 0x20, 9, 0x92,
    ]);
    enc_f32(&mut bm, 4.0);
    bm.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x0c, 2, 0x0b]);
    // Update zr, zi; it += 2; if it != 40 -> br $in; else br $done(40)
    bm.extend_from_slice(&[
        0x20, 8, 0x20, 9, 0x93, 0x20, 5, 0x92, 0x21, 6, 0x20, 10, 0x20, 10, 0x92, 0x20, 11, 0x94,
        0x20, 4, 0x92, 0x21, 7, 0x20, 3, 0x41, 2, 0x6a, 0x22, 3, 0x41, 40, 0x47, 0x0d, 0, 0x0b,
        0x41, 40, 0x0b, // end loop, fallthrough 40, end block
        0x20, 2, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 35, 0x47, 0x0d, 0, 0x0b,
        0x20, 2,
    ]);

    // Caller `call_mandel_preserve(py)` holding 6 live f32s across `call mandel_35` to test Xmm8..13 save/restore!
    let mut bc = Vec::new();
    // locals 1..=6 (f32), 7 (i32)
    for k in 0..6u8 {
        bc.extend_from_slice(&[0x20, 0, 0x41, k + 1, 0x6a, 0xb2]); // f32.convert_i32_s(py + k + 1)
        enc_f32(&mut bc, 0.25f32);
        bc.extend_from_slice(&[0x94, 0x21, k + 1]);
    }
    bc.extend_from_slice(&[0x20, 0, 0x10, 0, 0x21, 7]); // call f0 (mandel_35)
    // Fold all 6 preserved f32s into return i32!
    bc.extend_from_slice(&[0x20, 7]);
    for k in 1..=6u8 {
        bc.extend_from_slice(&[0x20, k, 0xbc, 0x73]); // i32.reinterpret_f32, xor
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0, 0, 0]),
        export_sec(&[
            ("mandel_35", 0, 0),
            ("call_preserve", 0, 1),
            ("cmp_gt", 0, 2),
            ("cmp_ge", 0, 3),
            ("cmp_lt", 0, 4),
            ("cmp_le", 0, 5),
            ("cmp_eq", 0, 6),
            ("cmp_ne", 0, 7),
            ("cmp_not_le", 0, 8),
        ]),
        code_sec(&[
            enc_body(&[(3, 0x7f), (8, 0x7d)], &bm),
            enc_body(&[(6, 0x7d), (1, 0x7f)], &bc),
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5e, true, 4.0),
            ), // f32.gt
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x60, true, 4.0),
            ), // f32.ge
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5d, true, -0.5),
            ), // f32.lt
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5f, true, -0.5),
            ), // f32.le
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5b, true, 0.0),
            ), // f32.eq
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5c, true, 0.0),
            ), // f32.ne
            enc_body(
                &[(4, 0x7f), (3, 0x7d)],
                &make_cmp_loop_body(0x5f, false, 4.0),
            ), // !(x <= 4.0)
        ]),
    ]);

    // 1. Verify Stage 2 IR emits `Op::SimdOuterLoop` on `mandel_35` AND all 7 `cmp_*` functions,
    //    and does NOT emit `Op::SimdOuterLoop` under `--spectre-mitigations`!
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
    }
    for fi in [0usize, 2, 3, 4, 5, 6, 7, 8] {
        let has_outer = irs[fi]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, Op::SimdOuterLoop { .. }));
        assert!(has_outer, "func {fi} must emit Op::SimdOuterLoop");
    }

    let mut irs_sp: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let mut sc = super::opt::Stage2Scratch::default();
    for ir in &mut irs_sp {
        super::opt::optimize_func_stage2_with_options(ir, &module, &eff, true, None, &mut sc)
            .unwrap();
        assert!(
            !ir.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i.op, Op::SimdOuterLoop { .. })),
            "Spectre mode must not emit Op::SimdOuterLoop"
        );
    }

    // 2. Compile v2, v3, v4, and Spectre `.so`s + verify disasm + full native oracle parity!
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
    let mk_opts = |isa: TargetIsa, sp: bool| super::X64CompileOptions {
        isa,
        spectre_mitigations: sp,
        verify: true,
        ..Default::default()
    };
    let so_v2 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2, false)).unwrap();
    let so_v3 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3, false)).unwrap();
    let so_v4 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4, false)).unwrap();
    let so_sp = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2, true)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let root = crate::build::create_fresh_test_root("wtime-aot-p2-parity");
        let disasm_so = |name: &str, bytes: &[u8]| -> String {
            let p = root.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            let out = std::process::Command::new("objdump")
                .args(["-d", "-M", "intel"])
                .arg(&p)
                .output()
                .expect("objdump must succeed");
            assert!(out.status.success());
            let txt = String::from_utf8(out.stdout).unwrap();
            assert!(!txt.contains("(bad)"), "{name} has (bad) disasm:\n{txt}");
            txt
        };
        let d_v2 = disasm_so("v2.so", &so_v2);
        let d_v3 = disasm_so("v3.so", &so_v3);
        let d_v4 = disasm_so("v4.so", &so_v4);
        let _d_sp = disasm_so("sp.so", &so_sp);
        assert!(d_v2.contains("movmskps"), "v2 must emit SSE2 movmskps");
        assert!(d_v3.contains("vptest"), "v3 must emit AVX2 vptest");
        assert!(d_v4.contains("kortestw"), "v4 must emit AVX-512 kortestw");
        assert!(
            d_v4.contains("vcmpnlt_uqps") || d_v4.contains("c2 cf 15"),
            "v4 must emit quiet unordered vcmpnlt_uqps (0x15) for NaN-exact break-if-gt"
        );

        if let Some(driver) = super::tests_oracle::get_oracle_driver() {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let mut calls: Vec<(&str, i32)> = vec![
                ("mandel_35", 0),
                ("mandel_35", 7),
                ("mandel_35", 19),
                ("call_preserve", 3),
                ("call_preserve", 15),
            ];
            for cname in [
                "cmp_gt",
                "cmp_ge",
                "cmp_lt",
                "cmp_le",
                "cmp_eq",
                "cmp_ne",
                "cmp_not_le",
            ] {
                for &arg in &[0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33, -1, -2, -3] {
                    calls.push((cname, arg));
                }
            }
            let cfg = wtime_runtime::Config {
                features: super::module::x64_validate_features(),
                limits: super::module::x64_validate_limits(),
            };
            let engine = wtime_runtime::Engine::new(cfg).unwrap();
            let rt_mod = engine.compile(&wasm).unwrap();
            let mut store = wtime_runtime::Store::new(&engine);
            let inst = wtime_runtime::Linker::new(&engine)
                .instantiate(&mut store, &rt_mod)
                .unwrap();
            let mut expected = Vec::new();
            for &(name, arg) in &calls {
                let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                    unreachable!()
                };
                match store.invoke(f, &[wtime_runtime::Value::I32(arg)]) {
                    Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                        wtime_runtime::Value::I32(v) => expected.push(v as u32),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{name}({arg}) unexpected {other:?}"),
                }
            }
            let mut script = String::new();
            for &(name, arg) in &calls {
                script.push_str(&format!("call {name} {:x}\n", arg as u32));
            }
            let mut variants: Vec<&str> = vec!["v2.so", "sp.so"];
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                variants.push("v3.so");
            }
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512dq")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
            {
                variants.push("v4.so");
            }
            for vname in variants {
                let p = root.0.join(vname);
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
                assert!(out.status.success(), "{vname} failed: {out:?}");
                let stdout = std::str::from_utf8(&out.stdout).unwrap();
                let mut lines = stdout.lines();
                assert_eq!(lines.next(), Some("NEW_OK"));
                for (idx, (&(cname, arg), &exp)) in calls.iter().zip(&expected).enumerate() {
                    let line = lines.next().unwrap();
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    let rc: i32 = parts[1].parse().unwrap();
                    let res = u64::from_str_radix(parts[2], 16).unwrap();
                    let trap: u8 = parts[3].parse().unwrap();
                    assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(exp)),
                        "{vname} #{idx} {cname}({arg}) mismatch"
                    );
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4, so_sp);
}

/// Pillar 3 tests:
/// - Binary-heap `sift_down` optimization (`optimize_sift_down_loops`) covering max-heap (`LtS`)
///   and min-heap (`GtS`), exact left-biased tie-breaking (`lv == rv`, `root == lv`, `root == rv`),
///   `i32::MIN`/`i32::MAX` extremes, sizes `0, 1, 2, 3, 4, 5, 7, 16, 17, 2048`, and OOB fallback traps!
#[test]
fn x64_final_stretch_p3_sift_down_ties_minmax_edges_and_parity() {
    use super::lower::TargetIsa;

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/heapsort_i32.wasm");
    let hs_wasm = std::fs::read(&path).expect("read heapsort_i32.wasm");

    // Also build a dedicated tie-breaking + extreme-value + min-heap `sift_down` test module:
    // `test_sift(case_id: i32) -> i32`:
    //   0: left == right child tie `[1, 10, 10, 99, 50, 5, 5]` (left wins tie -> descends into 99!)
    //   1: all equal `[42; 7]` (0 swaps)
    //   2: i32::MIN / i32::MAX extremes `[MIN, MAX, MIN+1, MAX-1, 0, -1, MAX]`
    //   3: 1-child leaf only `end = 2`, `[1, 9]`
    //   4: 2-child -> 1-child leaf `end = 4`, `[1, 5, 4, 9]`
    //   5: `end = 1`, `[77]` (0 children, 0 swaps)
    //   6: `end = 0` (0 children, 0 swaps)
    //   7: OOB `end = 20000` (must trap via slow path!)
    let datasets: &[(&[i32], i32)] = &[
        (&[1, 10, 10, 99, 50, 5, 5], 7),
        (&[42, 42, 42, 42, 42, 42, 42], 7),
        (
            &[
                i32::MIN,
                i32::MAX,
                i32::MIN + 1,
                i32::MAX - 1,
                0,
                -1,
                i32::MAX,
            ],
            7,
        ),
        (&[1, 9, 0, 0, 0, 0, 0], 2),
        (&[1, 5, 4, 9, 0, 0, 0], 4),
        (&[77, 99, 88, 0, 0, 0, 0], 1),
        (&[55, 66, 77, 0, 0, 0, 0], 0),
        (&[1, 2, 3, 4, 5, 6, 7], 20000),
    ];
    let make_sift_body = |cmp_op: u8| -> Vec<u8> {
        let mut b_tie = Vec::new();
        for (ci, &(vals, end_v)) in datasets.iter().enumerate() {
            b_tie.push(0x20);
            b_tie.push(0);
            b_tie.push(0x41);
            leb_i32(&mut b_tie, ci as i32);
            b_tie.extend_from_slice(&[0x46, 0x04, 0x40]); // if case == ci
            for (vi, &v) in vals.iter().enumerate() {
                b_tie.push(0x41);
                leb_i32(&mut b_tie, (vi * 4) as i32);
                b_tie.push(0x41);
                leb_i32(&mut b_tie, v);
                b_tie.extend_from_slice(&[0x36, 2, 0x80, 0x80, 0x02]); // offset=32768
            }
            b_tie.push(0x41);
            leb_i32(&mut b_tie, end_v);
            b_tie.extend_from_slice(&[0x21, 1, 0x0b]); // end = end_v
        }
        // Inline sift_down(0, end) matching heapsort_i32.wat (max-heap 0x48 LtS or min-heap 0x4a GtS):
        b_tie.extend_from_slice(&[
            0x41, 0, 0x21, 2, // cur = 0
            0x02, 0x40, 0x03, 0x40, // block $done { loop $sift
            0x20, 2, 0x41, 1, 0x74, 0x41, 1, 0x6a, 0x22, 3, // child = (cur << 1) + 1
            0x20, 1, 0x4f, 0x0d, 1, // br_if $done (child >=u end)
            0x20, 2, 0x21, 4, // swap = cur
            0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 5, // v_swap = a[cur]
            0x20, 3, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 6, // v_child = a[child]
            0x20, 5, 0x20, 6, cmp_op, 0x04, 0x40, // if cmp(v_swap, v_child)
            0x20, 3, 0x21, 4, 0x20, 6, 0x21, 5, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x20, 1, 0x49, 0x04,
            0x40, // if child+1 <u end
            0x20, 3, 0x41, 1, 0x6a, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 7, 0x20, 5,
            0x20, 7, cmp_op, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x21, 4, 0x20, 7, 0x21, 5, 0x0b,
            0x0b, 0x20, 4, 0x20, 2, 0x46, 0x0d, 1, // br_if $done (swap == cur)
            0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 8, // tmp = a[cur]
            0x20, 2, 0x41, 2, 0x74, 0x20, 5, 0x36, 2, 0x80, 0x80, 0x02, // a[cur] = v_swap
            0x20, 4, 0x41, 2, 0x74, 0x20, 8, 0x36, 2, 0x80, 0x80, 0x02, // a[swap] = tmp
            0x20, 4, 0x21, 2, 0x0c, 0, 0x0b, 0x0b, // cur = swap; br $sift
        ]);
        // Hash all 7 slots so ANY single element mismatch (including wrong tie-break branch!) fails!
        b_tie.extend_from_slice(&[0x41, 0, 0x21, 8]);
        for vi in 0..7i32 {
            b_tie.extend_from_slice(&[0x20, 8, 0x41, 31, 0x6c, 0x41]);
            leb_i32(&mut b_tie, vi * 4);
            b_tie.extend_from_slice(&[0x28, 2, 0x80, 0x80, 0x02, 0x73, 0x21, 8]);
        }
        b_tie.extend_from_slice(&[0x20, 8]);
        b_tie
    };
    let b_max = make_sift_body(0x48); // i32.lt_s (max-heap)
    let b_min = make_sift_body(0x4a); // i32.gt_s (min-heap)

    let tie_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("test_sift", 0, 0),
            ("test_sift_min", 0, 1),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(8, 0x7f)], &b_max),
            enc_body(&[(8, 0x7f)], &b_min),
        ]),
    ]);

    // Verify `optimize_sift_down_loops` fires on BOTH max-heap and min-heap in `tie_wasm`!
    let val = wtime_validate::validate(
        &tie_wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs = vec![
        super::ir::lower_wasm_to_ir(val.decoded(), &module, 0).unwrap(),
        super::ir::lower_wasm_to_ir(val.decoded(), &module, 1).unwrap(),
    ];
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for (fi, ir) in irs.iter_mut().enumerate() {
        super::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
        assert!(
            ir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(
                i.op,
                super::ir::Op::LoadScaled {
                    scale: 4,
                    offset: 32772,
                    ..
                }
            )),
            "tie_wasm func {fi} sift_down must trigger optimize_sift_down_loops (LoadScaled offset+4)"
        );
    }

    let isa_v2 = TargetIsa::default();
    let so_sw = super::compile_wasm_to_x64_so(
        &tie_wasm,
        &super::X64CompileOptions {
            isa: isa_v2,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let so_gp = super::compile_wasm_to_x64_so(
        &tie_wasm,
        &super::X64CompileOptions {
            isa: isa_v2,
            guard_pages: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let hs_sw = super::compile_wasm_to_x64_so(
        &hs_wasm,
        &super::X64CompileOptions {
            isa: isa_v2,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();
    let hs_gp = super::compile_wasm_to_x64_so(
        &hs_wasm,
        &super::X64CompileOptions {
            isa: isa_v2,
            guard_pages: true,
            verify: true,
            ..Default::default()
        },
    )
    .unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let root = crate::build::create_fresh_test_root("wtime-aot-p3-parity");
        let cfg = wtime_runtime::Config {
            features: super::module::x64_validate_features(),
            limits: super::module::x64_validate_limits(),
        };
        let engine = wtime_runtime::Engine::new(cfg).unwrap();

        // 1. Check all 8 tie/min-max/OOB cases on BOTH max-heap and min-heap in `tie_wasm`.
        let rt_tie = engine.compile(&tie_wasm).unwrap();
        let mut store = wtime_runtime::Store::new(&engine);
        let inst = wtime_runtime::Linker::new(&engine)
            .instantiate(&mut store, &rt_tie)
            .unwrap();
        let mut expected: Vec<(&str, i32, Result<u32, u8>)> = Vec::new();
        let mut script = String::new();
        for fname in ["test_sift", "test_sift_min"] {
            let wtime_runtime::External::Func(f) = inst.export(&store, fname).unwrap() else {
                unreachable!()
            };
            for ci in 0..8i32 {
                script.push_str(&format!("call {fname} {ci:x}\n"));
                match store.invoke(f, &[wtime_runtime::Value::I32(ci)]) {
                    Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                        wtime_runtime::Value::I32(v) => expected.push((fname, ci, Ok(v as u32))),
                        other => panic!("{other:?}"),
                    },
                    Err(e) => {
                        let code = match e.trap_code {
                            Some(wtime_types::TrapCode::MemoryOutOfBounds) => 2u8,
                            other => panic!("{fname} case {ci} unexpected trap {other:?}"),
                        };
                        expected.push((fname, ci, Err(code)));
                    }
                    other => panic!("{fname} case {ci} unexpected {other:?}"),
                }
            }
        }
        for (vname, bytes) in [("tie_sw.so", &so_sw), ("tie_gp.so", &so_gp)] {
            let p = root.0.join(vname);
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
            assert!(out.status.success(), "{vname} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"));
            for &(fname, ci, exp) in &expected {
                let line = lines.next().unwrap();
                let parts: Vec<&str> = line.split_whitespace().collect();
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{vname} {fname} case {ci}"
                    ),
                    Err(et) => {
                        assert_ne!(rc, 0, "{vname} {fname} case {ci} must trap");
                        assert_eq!(trap, et, "{vname} {fname} case {ci} trap code");
                    }
                }
            }
        }

        // 2. Check `heapsort_i32.wasm` across small + edge + full sizes (0, 1, 2, 3, 4, 5, 7, 16, 17, 2048).
        let sizes = [0u32, 1, 2, 3, 4, 5, 7, 16, 17, 2048];
        let rt_hs = engine.compile(&hs_wasm).unwrap();
        let mut hstore = wtime_runtime::Store::new(&engine);
        let hinst = wtime_runtime::Linker::new(&engine)
            .instantiate(&mut hstore, &rt_hs)
            .unwrap();
        let wtime_runtime::External::Func(f_prep) = hinst.export(&hstore, "prepare").unwrap()
        else {
            unreachable!()
        };
        let wtime_runtime::External::Func(f_run) = hinst.export(&hstore, "run").unwrap() else {
            unreachable!()
        };
        let mut h_exp = Vec::new();
        let mut h_script = String::new();
        for &n in &sizes {
            hstore
                .invoke(f_prep, &[wtime_runtime::Value::I32(n as i32)])
                .unwrap();
            let r = match hstore
                .invoke(f_run, &[wtime_runtime::Value::I32(n as i32)])
                .unwrap()
            {
                wtime_runtime::RunOutcome::Returned(vals) => match vals[0] {
                    wtime_runtime::Value::I32(v) => v as u32,
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            };
            h_exp.push(r);
            h_script.push_str(&format!("call prepare {n:x}\ncall run {n:x}\n"));
        }
        for (vname, bytes) in [("hs_sw.so", &hs_sw), ("hs_gp.so", &hs_gp)] {
            let p = root.0.join(vname);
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
                .write_all(h_script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{vname} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"));
            for (&n, &exp) in sizes.iter().zip(&h_exp) {
                let _prep_line = lines.next().unwrap();
                let run_line = lines.next().unwrap();
                let parts: Vec<&str> = run_line.split_whitespace().collect();
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                assert_eq!((rc, trap, res), (0, 0, u64::from(exp)), "{vname} n={n}");
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_sw, so_gp, hs_sw, hs_gp);
}

/// Regression tests for all 5 concrete soundness findings from the independent final-stretch audit:
/// 1. `optimize_sift_down_loops`: 0-swap early exit (both 2-child and 1-child leaf) must NOT
///    overwrite `a[init_cur]` when `root_val != a[init_cur]`.
/// 2. `dominates_sift_bounds`: diamond CFG `if cur <u end { .. } else { .. }` before sift loop
///    must NOT falsely infer `cur <u end` and must preserve exact OOB trap on `cur = 0x8000_0000`.
/// 3. `version_dynamic_counted_loops` cloning an enclosing counted loop containing
///    `Op::SimdOuterLoop` must remap `args: ValRange` (2D row loop storing `SimdOuterLoop` sums).
/// 4. Sequential multi-loop `vectorize_pure_outer_loops` where Loop 1's `total_next` feeds
///    Loop 2 must keep `def_op` and SSA dominance valid.
#[test]
fn x64_final_stretch_audit_regressions() {
    use super::ir::Op;
    use super::lower::TargetIsa;

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };

    // f0: `sift_zero_swap(case: i32) -> i32`
    // end = arg >>u 4 (guarded `<=u 100` BEFORE writing `a[0..3]` so `pre` is a non-empty `Jump`
    // preheader dominated by `end <=u 100` -> `optimize_sift_down_loops` MUST fire!).
    // Initializes mem[32768..] = [999, 10, 20], root_val = (arg & 1) ? 5 : 100.
    // (3<<4):     end=3, root_val=100 (2-child 0-swap -> a[0] MUST remain 999!)
    // (2<<4):     end=2, root_val=100 (1-child leaf 0-swap -> a[0] MUST remain 999!)
    // (3<<4) | 1: end=3, root_val=5   (1 swap -> a[0]=20, a[1]=10, a[2]=5!)
    // locals: 1=end, 2=cur, 3=child, 4=swap, 5=v_swap, 6=v_child, 7=v_right, 8=root_val
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[0x20, 0, 0x41, 4, 0x76, 0x21, 1]); // end = arg >>u 4
    b0.push(0x41);
    leb_i32(&mut b0, 100);
    b0.extend_from_slice(&[
        0x21, 8, // root_val = 100
        0x20, 0, 0x41, 1, 0x71, 0x04, 0x40, 0x41, 5, 0x21, 8, 0x0b, // if arg & 1 -> 5
        0x20, 1, 0x41,
    ]);
    leb_i32(&mut b0, 100);
    b0.extend_from_slice(&[0x4b, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b]); // if end >u 100 return 0
    for (vi, &v) in [999i32, 10, 20].iter().enumerate() {
        b0.push(0x41);
        leb_i32(&mut b0, (vi * 4) as i32);
        b0.push(0x41);
        leb_i32(&mut b0, v);
        b0.extend_from_slice(&[0x36, 2, 0x80, 0x80, 0x02]);
    }
    // sift_down(0, end) using `root_val` (NOT a[0]) as the hoisted root value:
    b0.extend_from_slice(&[
        0x41, 0, 0x21, 2, // cur = 0
        0x02, 0x40, 0x03, 0x40, // block $done { loop $sift
        0x20, 2, 0x41, 1, 0x74, 0x41, 1, 0x6a, 0x22, 3, // child = (cur << 1) + 1
        0x20, 1, 0x4f, 0x0d, 1, // br_if $done (child >=u end)
        0x20, 2, 0x21, 4, // swap = cur
        0x20, 8, 0x21, 5, // v_swap = root_val
        0x20, 3, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 6, // v_child = a[child]
        0x20, 5, 0x20, 6, 0x48, 0x04, 0x40, // if v_swap <s v_child
        0x20, 3, 0x21, 4, 0x20, 6, 0x21, 5, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x20, 1, 0x49, 0x04,
        0x40, // if child+1 <u end
        0x20, 3, 0x41, 1, 0x6a, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 7, 0x20, 5, 0x20,
        7, 0x48, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x21, 4, 0x20, 7, 0x21, 5, 0x0b, 0x0b, 0x20,
        4, 0x20, 2, 0x46, 0x0d, 1, // br_if $done (swap == cur)
        0x20, 2, 0x41, 2, 0x74, 0x20, 5, 0x36, 2, 0x80, 0x80, 0x02, // a[cur] = v_swap
        0x20, 4, 0x41, 2, 0x74, 0x20, 8, 0x36, 2, 0x80, 0x80, 0x02, // a[swap] = root_val
        0x20, 4, 0x21, 2, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Return a[0] ^ (a[1] * 31) ^ (a[2] * 961)
    b0.extend_from_slice(&[
        0x41, 0, 0x28, 2, 0x80, 0x80, 0x02, 0x41, 4, 0x28, 2, 0x80, 0x80, 0x02, 0x41, 31, 0x6c,
        0x73, 0x41, 8, 0x28, 2, 0x80, 0x80, 0x02, 0x41,
    ]);
    leb_i32(&mut b0, 961);
    b0.extend_from_slice(&[0x6c, 0x73]);

    // f1: `sift_diamond(init_cur: i32) -> i32`
    // Diamond CFG `if init_cur <u 10 {} else { mem[0] = 1 }` followed by sift_down(init_cur, 10).
    // On `init_cur = 0x8000_0000`, `2*init_cur + 1 == 1 <u 10`, so `a[init_cur]` MUST trap OOB!
    let mut b1 = Vec::new();
    for (vi, &v) in [1i32, 10, 20, 3, 4, 5, 6, 7, 8, 9].iter().enumerate() {
        b1.push(0x41);
        leb_i32(&mut b1, (vi * 4) as i32);
        b1.push(0x41);
        leb_i32(&mut b1, v);
        b1.extend_from_slice(&[0x36, 2, 0x80, 0x80, 0x02]);
    }
    b1.extend_from_slice(&[
        0x41, 10, 0x21, 1, // end = 10
        0x20, 0, 0x20, 1, 0x49, 0x04, 0x40, // if init_cur <u end
        0x05, 0x41, 0, 0x41, 1, 0x36, 2, 0, 0x0b, // else mem[0] = 1
        0x20, 0, 0x21, 2, // cur = init_cur
        0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x41, 1, 0x74, 0x41, 1, 0x6a, 0x22, 3, 0x20, 1, 0x4f,
        0x0d, 1, 0x20, 2, 0x21, 4, 0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 5,
        0x20, 3, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 6, 0x20, 5, 0x20, 6, 0x48, 0x04,
        0x40, 0x20, 3, 0x21, 4, 0x20, 6, 0x21, 5, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x20, 1, 0x49,
        0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80, 0x02, 0x21, 7,
        0x20, 5, 0x20, 7, 0x48, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a, 0x21, 4, 0x20, 7, 0x21, 5,
        0x0b, 0x0b, 0x20, 4, 0x20, 2, 0x46, 0x0d, 1, 0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x80,
        0x02, 0x21, 8, 0x20, 2, 0x41, 2, 0x74, 0x20, 5, 0x36, 2, 0x80, 0x80, 0x02, 0x20, 4, 0x41,
        2, 0x74, 0x20, 8, 0x36, 2, 0x80, 0x80, 0x02, 0x20, 4, 0x21, 2, 0x0c, 0, 0x0b, 0x0b, 0x41,
        0, 0x28, 2, 0x80, 0x80, 0x02,
    ]);

    // f2: `mandel_2d_row_bce(rows: i32) -> i32`
    // Enclosing counted loop `py = 0..rows` with `mem[py*4] = row_sum` (BCE-versioned!) around
    // an inner `SimdOuterLoop` `(px = 0..20, it = 0..16)` taking `cy = f32(py) * 0.1 - 0.5`.
    // locals: 1=py, 2=px, 3=row_sum, 4=it, 5=grand, 6=cy(f32), 7=x0(f32), 8=x(f32)
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 5, // grand = 0
        0x20, 0, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b, // if rows == 0 return 0
        0x41, 0, 0x21, 1, // py = 0
        0x03, 0x40, // loop $rows
        0x20, 1, 0xb3, // f32.convert_i32_u(py)
    ]);
    enc_f32(&mut b2, 0.1);
    b2.push(0x94);
    enc_f32(&mut b2, -0.5);
    b2.extend_from_slice(&[0x92, 0x21, 6]); // cy
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 2, // px = 0
        0x41, 0, 0x21, 3, // row_sum = 0
        0x03, 0x40, // loop $px (0..20)
        0x20, 2, 0xb3,
    ]);
    enc_f32(&mut b2, 0.08);
    b2.push(0x94);
    enc_f32(&mut b2, -1.2);
    b2.extend_from_slice(&[0x92, 0x20, 6, 0x92, 0x21, 7]); // x0
    b2.extend_from_slice(&[0x41, 0, 0x21, 4, 0x20, 7, 0x21, 8]); // it=0, x=x0
    b2.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 8]);
    enc_f32(&mut b2, 4.0);
    b2.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b, 0x20, 8, 0x20, 8, 0x94, 0x20, 7, 0x92, 0x21, 8,
        0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41, 16, 0x47, 0x0d, 0, 0x0b, 0x41, 16, 0x0b, 0x20, 3,
        0x6a, 0x21, 3, // row_sum += res_it
        0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x41, 20, 0x47, 0x0d, 0, 0x0b, // end $px
        // mem[py * 4] = row_sum
        0x20, 1, 0x41, 2, 0x74, 0x20, 3, 0x36, 2, 0, // grand += mem[py * 4]
        0x20, 5, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x6a, 0x21, 5, 0x20, 1, 0x41, 1, 0x6a, 0x22,
        1, 0x20, 0, 0x49, 0x0d, 0, 0x0b, // end $rows
        0x20, 5,
    ]);

    // f3: `chained_outer_simd(n: i32) -> i32`
    // Two sequential vectorizable outer loops where Loop 1's `total_next` feeds Loop 2's `init_total`!
    // locals: 1=px, 2=total, 3=it, 4=x0(f32), 5=x(f32)
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[
        0x41, 0, 0x21, 2, // total = 0
        0x20, 0, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b, // if n == 0 return 0
        0x41, 0, 0x21, 1, // px = 0
        0x03, 0x40, // Loop 1: dynamic 0..n
        0x20, 1, 0xb3,
    ]);
    enc_f32(&mut b3, 0.09);
    b3.push(0x94);
    enc_f32(&mut b3, -1.0);
    b3.extend_from_slice(&[0x92, 0x21, 4, 0x41, 0, 0x21, 3, 0x20, 4, 0x21, 5]);
    b3.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 5]);
    enc_f32(&mut b3, 4.0);
    b3.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b, 0x20, 5, 0x20, 5, 0x94, 0x20, 4, 0x92, 0x21, 5,
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x41, 12, 0x47, 0x0d, 0, 0x0b, 0x41, 12, 0x0b, 0x20, 2,
        0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 0, 0x47, 0x0d, 0,
        0x0b, // end Loop 1
        // Loop 2: static 0..20 starting from `total` produced by Loop 1!
        0x41, 0, 0x21, 1, 0x03, 0x40, 0x20, 1, 0xb3,
    ]);
    enc_f32(&mut b3, 0.07);
    b3.push(0x94);
    enc_f32(&mut b3, -0.8);
    b3.extend_from_slice(&[0x92, 0x21, 4, 0x41, 0, 0x21, 3, 0x20, 4, 0x21, 5]);
    b3.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 5]);
    enc_f32(&mut b3, 4.0);
    b3.extend_from_slice(&[
        0x5e, 0x04, 0x40, 0x20, 3, 0x0c, 2, 0x0b, 0x20, 5, 0x20, 5, 0x94, 0x20, 4, 0x92, 0x21, 5,
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x41, 12, 0x47, 0x0d, 0, 0x0b, 0x41, 12, 0x0b, 0x20, 2,
        0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 20, 0x47, 0x0d, 0,
        0x0b, // end Loop 2
        0x20, 2,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("sift_zero_swap", 0, 0),
            ("sift_diamond", 0, 1),
            ("mandel_2d_row_bce", 0, 2),
            ("chained_outer_simd", 0, 3),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(8, 0x7f)], &b0),
            enc_body(&[(8, 0x7f)], &b1),
            enc_body(&[(5, 0x7f), (3, 0x7d)], &b2),
            enc_body(&[(3, 0x7f), (2, 0x7d)], &b3),
        ]),
    ]);

    // 1. Verify Stage 2 IR passes `verify_ir` on all 4 functions, `f0` triggers
    //    `optimize_sift_down_loops` (with guarded sunk exit store), and `f2` emits BOTH
    //    `Op::SimdOuterLoop` and `Op::StoreScaled` / `Op::StoreUnchecked` (BCE-cloned)!
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
    }
    assert!(
        irs[0]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                Op::LoadScaled {
                    scale: 4,
                    offset: 32772,
                    ..
                }
            )),
        "f0 must exercise optimize_sift_down_loops with 0-swap guard"
    );
    let f2_simd_cnt = irs[2]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::SimdOuterLoop { .. }))
        .count();
    assert!(
        f2_simd_cnt >= 2,
        "f2 must emit Op::SimdOuterLoop AND clone it into BCE fast row loop (found {f2_simd_cnt})"
    );
    let f3_simd_cnt = irs[3]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::SimdOuterLoop { .. }))
        .count();
    assert!(
        f3_simd_cnt >= 1,
        "f3 must emit Op::SimdOuterLoop on sequential chained loops"
    );

    // 2. Compile for v2, v3, v4 and verify native oracle parity (including OOB trap on diamond)!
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
    let mk_opts = |isa: TargetIsa| super::X64CompileOptions {
        isa,
        verify: true,
        ..Default::default()
    };
    let so_v2 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v2)).unwrap();
    let so_v3 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v3)).unwrap();
    let so_v4 = super::compile_wasm_to_x64_so(&wasm, &mk_opts(isa_v4)).unwrap();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let calls: Vec<(&str, u32)> = vec![
            ("sift_zero_swap", 3 << 4),       // end=3, root_val=100 (2-child 0-swap)
            ("sift_zero_swap", 2 << 4),       // end=2, root_val=100 (1-child leaf 0-swap)
            ("sift_zero_swap", (3 << 4) | 1), // end=3, root_val=5   (1 swap)
            ("sift_diamond", 0),
            ("sift_diamond", 0x8000_0000),
            ("mandel_2d_row_bce", 0),
            ("mandel_2d_row_bce", 1),
            ("mandel_2d_row_bce", 5),
            ("mandel_2d_row_bce", 17),
            ("chained_outer_simd", 0),
            ("chained_outer_simd", 1),
            ("chained_outer_simd", 5),
            ("chained_outer_simd", 17),
            ("chained_outer_simd", 25),
        ];
        let cfg = wtime_runtime::Config {
            features: super::module::x64_validate_features(),
            limits: super::module::x64_validate_limits(),
        };
        let engine = wtime_runtime::Engine::new(cfg).unwrap();
        let rt_mod = engine.compile(&wasm).unwrap();
        let mut store = wtime_runtime::Store::new(&engine);
        let inst = wtime_runtime::Linker::new(&engine)
            .instantiate(&mut store, &rt_mod)
            .unwrap();
        let mut expected: Vec<Result<u32, u8>> = Vec::new();
        let mut script = String::new();
        for &(name, arg) in &calls {
            script.push_str(&format!("call {name} {arg:x}\n"));
            let wtime_runtime::External::Func(f) = inst.export(&store, name).unwrap() else {
                unreachable!()
            };
            match store.invoke(f, &[wtime_runtime::Value::I32(arg as i32)]) {
                Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                    wtime_runtime::Value::I32(v) => expected.push(Ok(v as u32)),
                    other => panic!("{other:?}"),
                },
                Err(e) => {
                    let code = match e.trap_code {
                        Some(wtime_types::TrapCode::MemoryOutOfBounds) => 2u8,
                        other => panic!("{name}({arg:#x}) unexpected trap {other:?}"),
                    };
                    expected.push(Err(code));
                }
                other => panic!("{name}({arg:#x}) unexpected {other:?}"),
            }
        }
        let root = crate::build::create_fresh_test_root("wtime-aot-final-audit");
        let mut variants: Vec<(&str, &[u8])> = vec![("v2.so", &so_v2)];
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            variants.push(("v3.so", &so_v3));
        }
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512dq")
            && std::arch::is_x86_feature_detected!("avx512bw")
            && std::arch::is_x86_feature_detected!("avx512vl")
        {
            variants.push(("v4.so", &so_v4));
        }
        for (vname, bytes) in variants {
            let p = root.0.join(vname);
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
            assert!(out.status.success(), "{vname} failed: {out:?}");
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"));
            for (&(cname, arg), &exp) in calls.iter().zip(&expected) {
                let line = lines.next().unwrap();
                let parts: Vec<&str> = line.split_whitespace().collect();
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{vname} {cname}({arg:#x}) mismatch"
                    ),
                    Err(et) => {
                        assert_ne!(rc, 0, "{vname} {cname}({arg:#x}) must trap");
                        assert_eq!(trap, et, "{vname} {cname}({arg:#x}) trap code");
                    }
                }
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (so_v2, so_v3, so_v4);
}

#[test]
fn x64_gc_finish_labels_safepoint_alignment_boundary() {
    use super::asm::{Asm, RelocTarget};

    let mut a = Asm::new();
    let lbl_after = a.new_label();
    let lbl_loop = a.new_label();

    // Short forward jump: relaxes from rel32 (5B) to rel8 (2B) -> shifts everything after by -3.
    a.jmp(lbl_after);
    a.nop();
    a.bind(lbl_after);

    // Call 0 followed immediately by an aligned loop header at the exact return address.
    // `finish_labels` inserts alignment NOPs right before `lbl_loop`; the return address of
    // Call 0 MUST stay before those NOPs (`sp0.code_off == rel0.next_ip_off`).
    a.call_reloc(RelocTarget::Helper(0));
    a.record_safepoint(40, vec![0, 8], vec![16]);
    a.mark_align16(lbl_loop);
    a.bind(lbl_loop);

    // Call 1 inside the aligned loop MUST be shifted by both relaxation AND alignment NOPs.
    a.call_reloc(RelocTarget::Helper(1));
    a.record_safepoint(40, vec![0], vec![]);
    a.ret();

    a.finish_labels().expect("finish_labels must succeed");

    assert_eq!(a.relocs.len(), 2);
    assert_eq!(a.safepoints.len(), 2);
    assert_eq!(
        a.safepoints[0].code_off, a.relocs[0].next_ip_off,
        "safepoint immediately before an aligned label must stay at the call return address"
    );
    assert_eq!(
        a.safepoints[1].code_off, a.relocs[1].next_ip_off,
        "safepoint after an aligned label must include alignment padding shift"
    );
    // Call 0 ends at offset 2 (jmp rel8) + 1 (nop) + 5 (call rel32) = 8, so lbl_loop must be
    // padded by 8 bytes to offset 16, strictly after safepoint 0.
    assert_eq!(a.safepoints[0].code_off, 8);
    assert_eq!(a.safepoints[1].code_off, 21);
}

#[test]
fn x64_gc_canonical_rec_groups_and_deep_subtyping() {
    // Construct a module with:
    // - Type 0: singleton `(struct (field i32))`
    // - Type 1: singleton `(struct (field i32))` (must canonicalize equal to Type 0)
    // - Rec group A: Type 2 = `(struct (field (ref null 3)))`, Type 3 = `(array i16)`
    // - Rec group B: Type 4 = `(struct (field (ref null 5)))`, Type 5 = `(array i16)`
    //   (must canonicalize equal to Rec group A, and Type 2 != Type 0)
    // - Deep open subtype chain Types 6..=18 (depths 0..=12, crossing GC_DISPLAY_LEN = 10)
    //   where Type 18 is final.
    let mut tsec = Vec::new();
    // 4 rec-group/singleton entries + 13 chain entries = 17 type entries in Type section.
    leb_u32(&mut tsec, 17);
    // Type 0: (struct (field i32))
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    // Type 1: (struct (field i32))
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    // Rec group A: Types 2, 3
    tsec.extend_from_slice(&[0x4e, 2, 0x5f, 1, 0x63, 3, 0, 0x5e, 0x77, 0]);
    // Rec group B: Types 4, 5
    tsec.extend_from_slice(&[0x4e, 2, 0x5f, 1, 0x63, 5, 0, 0x5e, 0x77, 0]);
    // Type 6 (depth 0): (sub (struct (field i32)))
    tsec.extend_from_slice(&[0x50, 0, 0x5f, 1, 0x7f, 0]);
    // Types 7..=17 (depths 1..=11): open subtypes of previous type
    for super_idx in 6u32..=16 {
        tsec.push(0x50);
        tsec.push(1);
        leb_u32(&mut tsec, super_idx);
        tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);
    }
    // Type 18 (depth 12): final subtype of Type 17
    tsec.push(0x4f);
    tsec.push(1);
    leb_u32(&mut tsec, 17);
    tsec.extend_from_slice(&[0x5f, 1, 0x7f, 0]);

    let wasm = wasm_module(&[section(1, &tsec)]);
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .expect("valid GC rec-group module");
    let m = super::module::admit_x64_module(val.decoded()).expect("admit GC module");
    assert!(m.uses_gc);
    assert_eq!(m.type_canon[0], m.type_canon[1]);
    assert_eq!(m.type_canon[2], m.type_canon[4]);
    assert_eq!(m.type_canon[3], m.type_canon[5]);
    assert_ne!(m.type_canon[0], m.type_canon[2]);

    let c6 = m.type_canon[6];
    let c16 = m.type_canon[16];
    let c17 = m.type_canon[17];
    let c18 = m.type_canon[18];
    assert_eq!(m.gc_canon_types[c18 as usize].depth, 12);
    assert!(m.is_canon_subtype(c18, c6));
    assert!(m.is_canon_subtype(c18, c16));
    assert!(m.is_canon_subtype(c18, c17));
    assert!(m.is_canon_subtype(c18, c18));
    assert!(!m.is_canon_subtype(c16, c17));
    assert!(!m.is_canon_subtype(c6, c18));
    assert!(!m.is_canon_subtype(m.type_canon[0], c6));
}

#[test]
#[ignore = "requires dumped Scriptw smoke.wasm + smoke.wasm.runtime.wasm"]
fn x64_store_probe_scriptw_real_r_and_p() {
    let dir = std::path::Path::new(
        "/home/mewhhaha/.gemini/antigravity-cli/brain/9263a17a-e037-4d2f-8e79-4415cd4c465c/scratch/scriptw_smoke",
    );
    let (_, isa) = super::resolve_x64_isa("native").expect("native isa");
    for fname in ["tiny.wasm", "smoke.wasm", "smoke.wasm.runtime.wasm"] {
        let path = dir.join(fname);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {fname}: {e}"));
        let t0 = std::time::Instant::now();
        let opts = super::X64CompileOptions {
            target: super::module::X64Target::StoreCdylib,
            isa,
            opt: true,
            verify: true,
            ..Default::default()
        };
        let so = super::compile_wasm_to_x64_so(&bytes, &opts)
            .unwrap_or_else(|e| panic!("{fname} StoreCdylib compile failed: {e}"));
        assert!(so.starts_with(b"\x7fELF"), "{fname}: expected ELF magic");
        let meta_magic = &super::store_rt::STORE_META_MAGIC;
        let meta_pos = so
            .windows(meta_magic.len())
            .position(|w| w == meta_magic)
            .unwrap_or_else(|| panic!("{fname}: missing WTST0001 metadata magic"));
        let meta = super::store_rt::decode_store_metadata(&so[meta_pos..])
            .unwrap_or_else(|e| panic!("{fname}: decode_store_metadata failed: {e}"));
        eprintln!(
            "[{fname}] StoreCdylib ELF64 .so compiled + verified in {:?}: wasm={}B -> so={}B | defs={} imp_fn={} imp_g={} imp_m={} exp_fn={} exp_g={} host_tramps={} exp_tramps={} canon={} gc={} threads={} exn={}",
            t0.elapsed(),
            bytes.len(),
            so.len(),
            meta.n_defs,
            meta.imported_funcs.len(),
            meta.imported_globals.len(),
            meta.imported_mems.len(),
            meta.exported_funcs.len(),
            meta.exported_globals.len(),
            meta.host_tramp_sigs.len(),
            meta.export_tramp_sigs.len(),
            meta.n_local_canon,
            meta.uses_gc,
            meta.uses_threads,
            meta.uses_exceptions,
        );
    }
}

#[test]
fn x64_wave_b_mul_wide_widen_reduce_and_spill_cache_parity() {
    use super::ir::VecReduceKind;

    let push_i64 = |v: &mut Vec<u8>, mut val: i64| {
        v.push(0x42);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    // Helper emitting exact Blot schoolbook 64x64->128 `(lo, hi)` using locals `[a, b, alo, ahi, blo, bhi, p1, p2]`:
    // Leaves `(lo, hi)` on the stack (actually stores `lo` into `lo_loc`, `hi` into `hi_loc`).
    let emit_schoolbook_mul_wide = |out: &mut Vec<u8>,
                                    a: u8,
                                    b: u8,
                                    alo: u8,
                                    ahi: u8,
                                    blo: u8,
                                    bhi: u8,
                                    p1: u8,
                                    p2: u8,
                                    lo_out: u8,
                                    hi_out: u8| {
        // lo = a * b
        out.extend_from_slice(&[0x20, a, 0x20, b, 0x7e, 0x21, lo_out]);
        // blo = b & 0xffff_ffff; bhi = b >>u 32
        out.extend_from_slice(&[0x20, b]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, blo, 0x20, b, 0x42, 32, 0x88, 0x21, bhi]);
        // alo = a & 0xffff_ffff; ahi = a >>u 32
        out.extend_from_slice(&[0x20, a]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, alo, 0x20, a, 0x42, 32, 0x88, 0x21, ahi]);
        // p1 = alo * bhi; p2 = ahi * blo
        out.extend_from_slice(&[
            0x20, alo, 0x20, bhi, 0x7e, 0x21, p1, 0x20, ahi, 0x20, blo, 0x7e, 0x21, p2,
        ]);
        // mid = ((alo * blo) >>u 32) + (p1 & mask) + (p2 & mask)
        out.extend_from_slice(&[0x20, alo, 0x20, blo, 0x7e, 0x42, 32, 0x88, 0x20, p1]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c, 0x20, p2]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c]);
        // hi = (mid >>u 32) + (p1 >>u 32) + (p2 >>u 32) + (ahi * bhi)
        out.extend_from_slice(&[
            0x42, 32, 0x88, 0x20, p1, 0x42, 32, 0x88, 0x7c, 0x20, p2, 0x42, 32, 0x88, 0x7c, 0x20,
            ahi, 0x20, bhi, 0x7e, 0x7c, 0x21, hi_out,
        ]);
    };

    // f0: `mul_wide_suite(case_id: i32) -> i32`
    // Tests runtime 4-term `mul_wide` (including carry=2 & squaring), constant `b = 10` collapsed
    // 2-term `mul_wide`, constant 64-bit `b = 0x1234_5678_9abc_def1` `mul_wide`, and `add_carry`
    // `Select(1i64, 0i64, lt_u)` on inputs loaded from linear memory (`[0..16]`), writing exact
    // 128-bit results back to memory and returning a folded 32-bit digest.
    // Locals: 0=case(i32), 1..=14=i64 (1=a, 2=b, 3=alo, 4=ahi, 5=blo, 6=bhi, 7=p1, 8=p2,
    //         9=lo, 10=hi, 11=acc_lo, 12=acc_hi, 13=sum, 14=carry)
    let mut b0 = Vec::new();
    // Load `a` from mem[case*16], `b` from mem[case*16 + 8]
    b0.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 0, 0x21, 1, // a = load64(case*16)
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 8, 0x21, 2, // b = load64(case*16 + 8)
    ]);
    // 1) Runtime (a, b)
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    // add_carry test: sum = lo + b; carry = select(1i64, 0i64, sum <u lo)
    b0.extend_from_slice(&[
        0x20, 9, 0x20, 2, 0x7c, 0x21, 13, // sum = lo + b
        0x42, 1, 0x42, 0, 0x20, 13, 0x20, 9, 0x54, 0x1b, 0x21,
        14, // carry = select(1,0,sum<u lo)
        0x20, 13, 0x21, 11, // acc_lo = sum
        0x20, 10, 0x20, 14, 0x7c, 0x21, 12, // acc_hi = hi + carry
    ]);
    // 2) Squaring (a, a)
    emit_schoolbook_mul_wide(&mut b0, 1, 1, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x21, 11, // acc_lo ^= lo
        0x20, 12, 0x20, 10, 0x85, 0x21, 12, // acc_hi ^= hi
    ]);
    // 3) Collapsed 2-term constant b = 10
    b0.extend_from_slice(&[0x42, 10, 0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x7c, 0x21, 11, // acc_lo += lo
        0x20, 12, 0x20, 10, 0x7c, 0x21, 12, // acc_hi += hi
    ]);
    // 4) 64-bit constant b = 0x1234_5678_9abc_def1
    push_i64(&mut b0, 0x1234_5678_9abc_def1u64 as i64);
    b0.extend_from_slice(&[0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x21, 11, // acc_lo ^= lo
        0x20, 12, 0x20, 10, 0x85, 0x21, 12, // acc_hi ^= hi
        // Return 32-bit folded digest of `(acc_lo, acc_hi)`
        0x20, 11, 0x20, 11, 0x42, 32, 0x88, 0x85, 0x20, 12, 0x42, 7, 0x89, 0x85, 0x20, 12, 0x42, 29,
        0x88, 0x85, 0xa7,
    ]);

    // f1: `widen_reduce_suite(n: i32) -> i32`
    // Initializes `n` u32 elements at addr 4096 (including high-bit values >= 0x8000_0000 and
    // 0xffff_ffff so sum exceeds u32::MAX!), then runs:
    //   1. `U32ZextSum`: sum_{i=0..n} (arr[i] as u64)
    //   2. `U32XorZextSum` (runtime mask = (n * 0x9e3779b1) | 0x8000_0001): sum_{i=0..n} ((arr[i] ^ mask) as u64)
    //   3. `U32XorZextSum` (const mask = 0x5a5a_a5a5): sum_{i=0..n} ((arr[i] ^ 0x5a5a_a5a5) as u64)
    // Locals: 0=n, 1=i, 2=mask (i32), 3=sum1, 4=sum2, 5=sum3 (i64)
    let mut b1 = Vec::new();
    // Init arr[i] at 4096 + (i<<2) = (i * 0x7f4a7c15) ^ 0x8000_0005
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1,
    ]);
    b1.extend_from_slice(&[0x20, 1, 0x41, 2, 0x74, 0x20, 1]);
    b1.push(0x41);
    leb_i32(&mut b1, 0x7f4a_7c15u32 as i32);
    b1.push(0x6c);
    b1.push(0x41);
    leb_i32(&mut b1, 0x8000_0005u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0x36, 2, 0x80, 0x20, // store at offset 4096
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // mask = (n * 0x9e37_79b1) | 0x8000_0001
    b1.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b1, 0x9e37_79b1u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0001u32 as i32);
    b1.extend_from_slice(&[0x72, 0x21, 2]);
    // Loop 1: sum1 = 17 + sum(i64.extend_i32_u(arr[i]))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 17, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0xad, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 2: sum2 = 29 + sum(i64.extend_i32_u(arr[i] ^ mask))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 29, 0x21, 4, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 4, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x20, 2, 0x73, 0xad, 0x7c, 0x21,
        4, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Loop 3: sum3 = 41 + sum(i64.extend_i32_u(arr[i] ^ 0x5a5a_a5a5))
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 41, 0x21, 5, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 5, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x41,
    ]);
    leb_i32(&mut b1, 0x5a5a_a5a5u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0xad, 0x7c, 0x21, 5, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Fold all 64 bits of sum1, sum2, sum3 into i32 return
    b1.extend_from_slice(&[
        0x20, 3, 0x20, 4, 0x42, 3, 0x89, 0x85, 0x20, 5, 0x42, 11, 0x89, 0x85, 0x21, 3, 0x20, 3,
        0x20, 3, 0x42, 32, 0x88, 0x85, 0xa7,
    ]);

    // f2: `spill_cache_stress(x: i32) -> i32`
    // Keeps 18 live i32 values across loads, stores, muls (including imm=7/31/33), and cmps
    // so multi-instruction `SpillRegCache` forwarding and invalidation are heavily exercised!
    let mut b2 = Vec::new();
    for k in 1u8..=18 {
        // local k = (x * (k*2 + 1)) ^ (k * 17)
        b2.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b2, i32::from(k) * 2 + 1);
        b2.extend_from_slice(&[0x6c, 0x41]);
        leb_i32(&mut b2, i32::from(k) * 17);
        b2.extend_from_slice(&[0x73, 0x21, k]);
    }
    // Store all 18 to mem[256 + k*4], then read back with interleaved ops across all 18 live locals.
    for k in 1u8..=18 {
        b2.extend_from_slice(&[0x41]);
        leb_i32(&mut b2, 256 + i32::from(k) * 4);
        b2.extend_from_slice(&[0x20, k, 0x36, 2, 0]);
    }
    b2.extend_from_slice(&[0x20, 1]);
    for k in 2u8..=18 {
        // acc = ((acc * 7 + mem[256 + k*4]) ^ (local[k] % 287)) + (local[k] <u local[k-1])
        // Exercises multi-inst spill forwarding AND non-preserving magic `rem_u(287)` on spilled values!
        b2.extend_from_slice(&[0x41, 7, 0x6c, 0x41]);
        leb_i32(&mut b2, 256 + i32::from(k) * 4);
        b2.extend_from_slice(&[0x28, 2, 0, 0x6a, 0x20, k, 0x41]);
        leb_i32(&mut b2, 287);
        b2.extend_from_slice(&[0x70, 0x73, 0x20, k, 0x20, k - 1, 0x49, 0x6a]);
    }

    // Populate 6 edge-case (a, b) pairs in data segment at memory offset 0 (96 bytes):
    let pairs: [(u64, u64); 6] = [
        (0, 0),
        (1, u64::MAX),
        (u64::MAX, u64::MAX),
        (0xffff_ffff_0000_0000, 0x0000_0000_ffff_ffff),
        (0x8000_0000_ffff_ffff, 0xdead_beef_cafe_babe),
        (0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff01),
    ];
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, (pairs.len() * 16) as u32);
    for (a, b) in pairs {
        data_payload.extend_from_slice(&a.to_le_bytes());
        data_payload.extend_from_slice(&b.to_le_bytes());
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("mul_wide", 0, 0),
            ("widen_reduce", 0, 1),
            ("spill_stress", 0, 2),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(14, 0x7e)], &b0),
            enc_body(&[(2, 0x7f), (3, 0x7e)], &b1),
            enc_body(&[(18, 0x7f)], &b2),
        ]),
        section(11, &data_payload),
    ]);

    // 1. Verify Stage 2 IR emits `IntBinOp::MulHiU` (>= 4 times in f0), `U32ZextSum` & `U32XorZextSum` in f1!
    let val = wtime_validate::validate(
        &wasm,
        &super::module::x64_validate_features(),
        &super::module::x64_validate_limits(),
    )
    .unwrap();
    let module = super::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..val.decoded().code.len())
        .map(|bi| super::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = super::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        super::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        super::verify::verify_ir(ir, &module).unwrap();
    }
    let mul_hi_cnt = irs[0]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::I64Bin(IntBinOp::MulHiU, _, _)))
        .count();
    assert_eq!(
        mul_hi_cnt, 4,
        "expected all 4 schoolbook mul_wide patterns (runtime, square, const10, const64) to fold to MulHiU"
    );
    let has_zext_sum = irs[1].blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i.op,
            Op::VecReduceLoop {
                kind: VecReduceKind::U32ZextSum,
                ..
            }
        )
    });
    let xor_zext_cnt = irs[1]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::VecReduceLoop {
                    kind: VecReduceKind::U32XorZextSum,
                    ..
                }
            )
        })
        .count();
    assert!(has_zext_sum, "expected VecReduceKind::U32ZextSum in f1 IR");
    assert!(
        xor_zext_cnt >= 2,
        "expected both runtime-mask and const-mask VecReduceKind::U32XorZextSum in f1 IR (got {xor_zext_cnt})"
    );

    // 2. Execute natively across ALL THREE x64 ISA tiers (SSE2 v2, AVX2 v3, AVX-512 v4)!
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        // Reference Rust expectations (100% independent of compiler):
        let expected_mul = |cid: usize| -> u32 {
            let (a, b) = pairs[cid];
            let p0 = u128::from(a) * u128::from(b);
            let lo0 = p0 as u64;
            let hi0 = (p0 >> 64) as u64;
            let sum = lo0.wrapping_add(b);
            let carry = u64::from(sum < lo0);
            let mut acc_lo = sum;
            let mut acc_hi = hi0.wrapping_add(carry);
            let p1 = u128::from(a) * u128::from(a);
            acc_lo ^= p1 as u64;
            acc_hi ^= (p1 >> 64) as u64;
            let p2 = u128::from(a) * 10u128;
            acc_lo = acc_lo.wrapping_add(p2 as u64);
            acc_hi = acc_hi.wrapping_add((p2 >> 64) as u64);
            let p3 = u128::from(a) * 0x1234_5678_9abc_def1u128;
            acc_lo ^= p3 as u64;
            acc_hi ^= (p3 >> 64) as u64;
            (acc_lo ^ (acc_lo >> 32) ^ acc_hi.rotate_left(7) ^ (acc_hi >> 29)) as u32
        };
        let expected_widen = |n: u32| -> u32 {
            let mask = n.wrapping_mul(0x9e37_79b1) | 0x8000_0001;
            let mut s1 = 17u64;
            let mut s2 = 29u64;
            let mut s3 = 41u64;
            for i in 0..n {
                let v = i.wrapping_mul(0x7f4a_7c15) ^ 0x8000_0005;
                s1 = s1.wrapping_add(u64::from(v));
                s2 = s2.wrapping_add(u64::from(v ^ mask));
                s3 = s3.wrapping_add(u64::from(v ^ 0x5a5a_a5a5));
            }
            let f = s1 ^ s2.rotate_left(3) ^ s3.rotate_left(11);
            (f ^ (f >> 32)) as u32
        };
        let expected_spill = |x: u32| -> u32 {
            let mut loc = [0u32; 19];
            for k in 1u32..=18 {
                loc[k as usize] = x.wrapping_mul(k * 2 + 1) ^ (k * 17);
            }
            let mut acc = loc[1];
            for k in 2usize..=18 {
                acc = (acc.wrapping_mul(7).wrapping_add(loc[k]) ^ (loc[k] % 287))
                    .wrapping_add(u32::from(loc[k] < loc[k - 1]));
            }
            acc
        };

        let root = crate::build::create_fresh_test_root("wtime-aot-wave-b");
        let mut configs = vec![
            ("v2", TargetIsa::default()),
            (
                "v3",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: false,
                },
            ),
        ];
        if std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512dq")
            && std::is_x86_feature_detected!("avx512bw")
            && std::is_x86_feature_detected!("avx512vl")
        {
            configs.push((
                "v4",
                TargetIsa {
                    has_abm_bmi1: true,
                    has_bmi2: true,
                    has_avx2: true,
                    has_avx512: true,
                },
            ));
        }
        for (tag, isa) in configs {
            let so = compile_wasm_to_x64_so(
                &wasm,
                &X64CompileOptions {
                    isa,
                    verify: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let path = root.0.join(format!("wave_b_{tag}.so"));
            std::fs::write(&path, so).unwrap();
            let mut child = Command::new(driver)
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = String::new();
            let mut expected = String::from("NEW_OK\n");
            for cid in 0..pairs.len() {
                input.push_str(&format!("call mul_wide {cid:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_mul(cid)));
            }
            for &n in &[0u32, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 67] {
                input.push_str(&format!("call widen_reduce {n:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_widen(n)));
            }
            for &x in &[0u32, 1, 42, 0xdead_beef, 0xffff_ffff] {
                input.push_str(&format!("call spill_stress {x:x}\n"));
                expected.push_str(&format!("CALL 0 {:016x} 0 0\n", expected_spill(x)));
            }
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "wave_b_{tag} failed");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "wave_b_{tag} oracle mismatch"
            );
        }
    }
}

#[test]
fn x64_store_callee_saved_gc_regs_avoid_spills_and_verify() {
    use super::ir::lower_wasm_to_ir;
    use super::module::{X64Target, admit_x64_module_for_target};
    use super::regalloc::{AllocConfig, allocate_with_config};
    use super::verify::verify_alloc_with_config;

    // Memoryless GC Store module with an imported `gc_hook` so `caller` cannot inline it:
    //   type 0: (struct (field i32))
    //   type 1: (func (param i32) (result i32))
    //   type 2: (func (param i32) (result i32))
    // `caller(x)` allocates 3 distinct structs, calls imported `gc_hook(x)` (call safepoint!),
    // then reads fields from all 3 structs and sums them.
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 2);
    // type 0: (struct (field i32))
    ty_body.extend_from_slice(&[0x5f, 0x01, 0x7f, 0x00]);
    // type 1: (func (param i32) (result i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);

    // Import 0: env.gc_hook : type 1
    let mut imp_body = Vec::new();
    leb_u32(&mut imp_body, 1);
    imp_body.push(3);
    imp_body.extend_from_slice(b"env");
    imp_body.push(7);
    imp_body.extend_from_slice(b"gc_hook");
    imp_body.push(0x00); // func
    leb_u32(&mut imp_body, 1);

    // Function 1 (defined 0): caller(x: i32) -> i32
    // Locals: 1, 2, 3 : (ref null 0)
    let mut body = Vec::new();
    leb_u32(&mut body, 1); // 1 local decl group
    body.extend_from_slice(&[3, 0x63, 0x00]); // 3 x (ref null 0)
    // s1 = struct.new 0 (x + 1)
    body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0x00, 0x21, 1]);
    // s2 = struct.new 0 (x + 2)
    body.extend_from_slice(&[0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0x00, 0x21, 2]);
    // s3 = struct.new 0 (x + 3)
    body.extend_from_slice(&[0x20, 0, 0x41, 3, 0x6a, 0xfb, 0x00, 0x00, 0x21, 3]);
    // r = call 0 (x)
    body.extend_from_slice(&[0x20, 0, 0x10, 0]);
    // return r + s1.0 + s2.0 + s3.0
    body.extend_from_slice(&[
        0x20, 1, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s1.0
        0x20, 2, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s2.0
        0x20, 3, 0xfb, 0x02, 0x00, 0x00, 0x6a, // + s3.0
        0x0b,
    ]);
    let mut code_body = Vec::new();
    leb_u32(&mut code_body, 1);
    leb_u32(&mut code_body, body.len() as u32);
    code_body.extend_from_slice(&body);

    let wasm = wasm_module(&[
        section(1, &ty_body),
        section(2, &imp_body),
        func_sec(&[1]),
        export_sec(&[("caller", 0, 1)]),
        section(10, &code_body),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let ir = lower_wasm_to_ir(dec, &module, 1).unwrap();
    let cfg = AllocConfig {
        allow_r12: true,
        allow_r13: false,
        allow_r14: false,
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: 1,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
    }
    .for_function(&ir);
    let alloc = allocate_with_config(&ir, cfg, None).unwrap();
    verify_alloc_with_config(&ir, &alloc, cfg)
        .expect("verify_alloc must accept callee-saved GC regs");

    // All 3 live structs across `call 0` must stay in Rbx, Rbp, R12 with ZERO stack root spills!
    let call_sp = alloc
        .safepoints
        .iter()
        .find(|sp| {
            let bb = &ir.blocks[sp.block_id as usize];
            matches!(
                bb.insts.get(sp.inst_idx as usize).map(|i| i.op),
                Some(Op::Call { func: 0, .. })
            )
        })
        .expect("call safepoint missing");
    assert_eq!(
        call_sp.gc_regs.len(),
        3,
        "expected all 3 live structs in callee-saved regs across call, got regs={:?} slots={:?}",
        call_sp.gc_regs,
        call_sp.gc_slots
    );
    assert!(
        call_sp.gc_slots.is_empty(),
        "expected zero spilled GC slots when 3 callee-saved regs are free, got {:?}",
        call_sp.gc_slots
    );

    // Full StoreCdylib compilation with verify=true must also succeed.
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with callee-saved GC regs must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_wasm_gc_opt_bce_licm_subtype_sra_and_inlining() {
    use super::ir::lower_wasm_to_ir;
    use super::module::{X64Target, admit_x64_module_for_target};
    use super::opt;
    use super::verify::verify_ir;

    // Types:
    //   0: (array (mut i32))
    //   1: (sub (struct (field (mut i32)) (field (mut i32))))
    //   2: (sub final 1 (struct (field (mut i32)) (field (mut i32)) (field i8)))
    //   3: (sub final 1 (struct (field (mut i32)) (field (mut i32))))
    //   4: (func (param (ref null 0)) (result i32))           -- array sum loop (LICM + BCE)
    //   5: (func (param anyref) (result i32))                 -- subtype branch narrowing
    //   6: (func (param (ref null 1) i32 i32) (result i32))   -- per-field StructSet forwarding
    //   7: (func (param i32) (result i32))                    -- SRA on StructNewDefault + i8 pack
    //   8: (func (param i32) (result i32))                    -- return_call wrapper + caller
    let mut ty_body = Vec::new();
    leb_u32(&mut ty_body, 9);
    // 0: (array (mut i32))
    ty_body.extend_from_slice(&[0x5e, 0x7f, 0x01]);
    // 1: (sub (struct (mut i32) (mut i32)))
    ty_body.extend_from_slice(&[0x50, 0x00, 0x5f, 0x02, 0x7f, 0x01, 0x7f, 0x01]);
    // 2: (sub final 1 (struct (mut i32) (mut i32) (i8)))
    ty_body.extend_from_slice(&[
        0x4f, 0x01, 0x01, 0x5f, 0x03, 0x7f, 0x01, 0x7f, 0x01, 0x78, 0x00,
    ]);
    // 3: (sub final 1 (struct (mut i32) (mut i32)))
    ty_body.extend_from_slice(&[0x4f, 0x01, 0x01, 0x5f, 0x02, 0x7f, 0x01, 0x7f, 0x01]);
    // 4: (func ((ref null 0)) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x63, 0x00, 0x01, 0x7f]);
    // 5: (func (anyref) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x6e, 0x01, 0x7f]);
    // 6: (func ((ref null 1), i32, i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x03, 0x63, 0x01, 0x7f, 0x7f, 0x01, 0x7f]);
    // 7: (func (i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);
    // 8: (func (i32) -> (i32))
    ty_body.extend_from_slice(&[0x60, 0x01, 0x7f, 0x01, 0x7f]);

    // f0: sum_arr(a: (ref null 0)) -> i32
    // Pre-check `array.len(a)` (proves non-null before loop), then `for i = 0; i <s array.len(a); i++`
    // sums `array.get 0 (a, i)`.
    // Locals: 1=i(i32), 2=sum(i32)
    let mut b0 = Vec::new();
    // drop(array.len(a)) to establish non-null before loop, then loop calls array.len(a) inside!
    b0.extend_from_slice(&[
        0x20, 0, 0xfb, 0x0f, 0x1a, // drop(array.len(a))
        0x02, 0x40, // block $exit
        0x03, 0x40, // loop $lp
        0x20, 1, 0x20, 0, 0xfb, 0x0f, 0x4e, // i >=s array.len(a)
        0x0d, 1, // br_if $exit
        0x20, 2, 0x20, 0, 0x20, 1, 0xfb, 0x0b, 0x00, // array.get 0 (a, i)
        0x6a, 0x21, 2, // sum += elem
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0, // br $lp
        0x0b, 0x0b, // end loop, end block
        0x20, 2, // return sum
    ]);

    // f1: subtype_narrow(x: anyref) -> i32
    // if ref.test (ref 2) x {
    //   let b = ref.cast (ref 1) x;      // MUST fold away (2 <: 1)!
    //   let bad = ref.test (ref 3) x;    // MUST fold to 0 (2 disjoint from 3)!
    //   return struct.get 1 0 b + bad;
    // } else {
    //   return ref.test (ref 2) x;       // MUST fold to 0!
    // }
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[
        0x20, 0, 0xfb, 0x14, 0x02, // ref.test (ref 2) x
        0x04, 0x7f, // if (result i32)
        0x20, 0, 0xfb, 0x16, 0x01, // ref.cast (ref 1) x
        0xfb, 0x02, 0x01, 0x00, // struct.get 1 0
        0x20, 0, 0xfb, 0x14, 0x03, // ref.test (ref 3) x
        0x6a, // add
        0x05, // else
        0x20, 0, 0xfb, 0x14, 0x02, // ref.test (ref 2) x
        0x0b, // end if
    ]);

    // f2: per_field_fwd(s: (ref null 1), a: i32, b: i32) -> i32
    // s.f0 = a; s.f1 = b; return s.f0 + s.f1;  (both StructGets must forward!)
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[
        0x20, 0, 0x20, 1, 0xfb, 0x05, 0x01, 0x00, // struct.set 1 0 (s, a)
        0x20, 0, 0x20, 2, 0xfb, 0x05, 0x01, 0x01, // struct.set 1 1 (s, b)
        0x20, 0, 0xfb, 0x02, 0x01, 0x00, // struct.get 1 0 s
        0x20, 0, 0xfb, 0x02, 0x01, 0x01, // struct.get 1 1 s
        0x6a,
    ]);

    // f3: sra_struct(x: i32) -> i32
    // let s = struct.new_default 2; s.f0 = x; return s.f0 + struct.get_s 2 2 s;
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[
        0xfb, 0x01, 0x02, 0x21, 1, // s = struct.new_default 2
        0x20, 1, 0x20, 0, 0xfb, 0x05, 0x02, 0x00, // s.f0 = x
        0x20, 1, 0xfb, 0x02, 0x02, 0x00, // s.f0
        0x20, 1, 0xfb, 0x03, 0x02, 0x02, // struct.get_s 2 2 s
        0x6a,
    ]);

    // f4: leaf_impl(x: i32) -> i32 = x + 7
    let b4 = vec![0x20, 0, 0x41, 7, 0x6a];
    // f5: tail_wrap(x: i32) -> i32 = return_call f4 (x + 1)
    let b5 = vec![0x20, 0, 0x41, 1, 0x6a, 0x12, 4];
    // f6: tail_caller(x: i32) -> i32 = call f5 (x)
    let b6 = vec![0x20, 0, 0x10, 5];

    let enc = |locals: &[(u32, &[u8])], body: &[u8]| -> Vec<u8> {
        let mut out = Vec::new();
        leb_u32(&mut out, locals.len() as u32);
        for &(cnt, ty) in locals {
            leb_u32(&mut out, cnt);
            out.extend_from_slice(ty);
        }
        out.extend_from_slice(body);
        out.push(0x0b);
        out
    };
    let bodies = [
        enc(&[(2, &[0x7f])], &b0),
        enc(&[], &b1),
        enc(&[], &b2),
        enc(&[(1, &[0x63, 0x02])], &b3),
        enc(&[], &b4),
        enc(&[], &b5),
        enc(&[], &b6),
    ];
    let mut code_body = Vec::new();
    leb_u32(&mut code_body, bodies.len() as u32);
    for b in &bodies {
        leb_u32(&mut code_body, b.len() as u32);
        code_body.extend_from_slice(b);
    }

    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[4, 5, 6, 7, 8, 8, 8]),
        export_sec(&[
            ("sum_arr", 0, 0),
            ("subtype_narrow", 0, 1),
            ("per_field_fwd", 0, 2),
            ("sra_struct", 0, 3),
            ("tail_caller", 0, 6),
        ]),
        section(10, &code_body),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| {
            let mut ir = lower_wasm_to_ir(dec, &module, bi).unwrap();
            opt::prune_early_block_params(&mut ir, None).unwrap();
            ir
        })
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // 1. f0: ArrayGet inside the counted loop must be marked `checked: true`!
    let has_checked_array_get = irs[0].blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::ArrayGet { checked: true, .. }))
    });
    assert!(
        has_checked_array_get,
        "expected GC ArrayGet inside counted loop to be BCE-checked"
    );

    // 2. f1: inner RefCast (2 <: 1) and disjoint/negated RefTests must all fold away!
    let f1_ref_casts = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::RefCast { .. }))
        .count();
    let f1_ref_tests = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::RefTest { .. }))
        .count();
    assert_eq!(f1_ref_casts, 0, "redundant subtype RefCast must fold away");
    assert_eq!(
        f1_ref_tests, 1,
        "only the outer RefTest should remain; inner disjoint and else RefTests must fold"
    );

    // 3. f2: per-field StructSet epochs must forward BOTH s.f0 and s.f1 (0 StructGets left)!
    let f2_gets = irs[2]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::StructGet { .. }))
        .count();
    assert_eq!(
        f2_gets, 0,
        "writing s.f1 must not invalidate forwarded s.f0"
    );

    // 4. f3: non-escaping StructNewDefault + StructSet + StructGet must be scalar-replaced!
    let f3_allocs = irs[3]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::StructNew { .. } | Op::StructNewDefault(_)))
        .count();
    assert_eq!(
        f3_allocs, 0,
        "non-escaping StructNewDefault must be SRA-eliminated"
    );

    // 5. f6: calling tail_wrap (which uses return_call f4) must inline cleanly (0 Op::Call left)!
    let f6_calls = irs[6]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::Call { .. }))
        .count();
    assert_eq!(
        f6_calls, 0,
        "inlining return_call wrapper + leaf must leave zero Call instructions"
    );

    // Full StoreCdylib compilation with verify=true must pass!
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with all Step 7a GC optimizations must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_edge_opt_br_table_inline_array_sra_alloc_fold_and_stub_dedup() {
    use super::module::{X64Target, admit_x64_module_for_target};
    use super::opt;
    use super::regalloc::{AllocConfig, allocate_with_config};
    use super::{CompileBudget, TargetIsa, build_shared_rodata};

    // Types:
    //  0: (struct (field (mut i32)))
    //  1: (struct (field (ref 0)) (field (ref 0)))
    //  2: (array (mut (ref 0)))
    //  3: (func (param i32) (result i32))
    //  4: (func (param i32) (result (ref 1)))
    //  5: (func (param i32) (result (ref 0)))
    let mut ty_body = vec![6u8];
    // type 0: struct (mut i32)
    ty_body.extend_from_slice(&[0x5f, 1, 0x7f, 1]);
    // type 1: struct ((ref 0), (ref 0))
    ty_body.extend_from_slice(&[0x5f, 2, 0x64, 0, 0, 0x64, 0, 0]);
    // type 2: array (mut (ref 0))
    ty_body.extend_from_slice(&[0x5e, 0x64, 0, 1]);
    // type 3: (i32) -> i32
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    // type 4: (i32) -> (ref 1)
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 1]);
    // type 5: (i32) -> (ref 0)
    ty_body.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 0]);

    // f0: small 3-target br_table switch(x): 0 -> 10, 1 -> 20, 2 -> 30, default -> 40
    let f0 = vec![
        0x02, 0x7f, // block (result i32)
        0x02, 0x40, // block $d
        0x02, 0x40, // block $c
        0x02, 0x40, // block $b
        0x02, 0x40, // block $a
        0x20, 0, // local.get 0
        0x0e, 3, 0, 1, 2, 3,    // br_table 0 1 2 3
        0x0b, // end $a
        0x41, 10, 0x0c, 3,    // i32.const 10; br 3
        0x0b, // end $b
        0x41, 20, 0x0c, 2,    // i32.const 20; br 2
        0x0b, // end $c
        0x41, 30, 0x0c, 1,    // i32.const 30; br 1
        0x0b, // end $d
        0x41, 40,   // i32.const 40
        0x0b, // end block
    ];
    // f1: calls f0(x) + f0(x + 1)
    let f1 = vec![
        0x20, 0, 0x10, 0, // call f0
        0x20, 0, 0x41, 1, 0x6a, 0x10, 0,    // call f0(x + 1)
        0x6a, // i32.add
    ];
    // f2: non-escaping nested ArrayNewFixed([StructNew(x), StructNew(x + 5)]) -> get[0].0 + get[1].0 + array.len
    let f2 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x20, 0, 0x41, 5, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 5)
        0xfb, 0x08, 2, 2, // array.new_fixed 2 2
        0x22, 1, // local.tee $arr
        0x41, 0, 0xfb, 0x0b, 2, // array.get 2 (0)
        0xfb, 0x02, 0, 0, // struct.get 0 0
        0x20, 1, 0x41, 1, 0xfb, 0x0b, 2, // array.get 2 (1)
        0xfb, 0x02, 0, 0,    // struct.get 0 0
        0x6a, // add
        0x20, 1, 0xfb, 0x0f, // array.len
        0x6a, // add
    ];
    // f3: 3 back-to-back escaping fixed allocations -> folded into 1 bump check & 1 safepoint!
    let f3 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x20, 0, 0x41, 1, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 1)
        0xfb, 0x00, 1, // struct.new 1 (a, b)
    ];
    // f4: 2 escaping allocations separated by a global.set (barrier!) sharing identical empty root set -> deduped to 1 safepoint!
    let f4 = vec![
        0x20, 0, 0xfb, 0x00, 0, // struct.new 0 (x)
        0x24,
        0, // global.set 0 (barrier, so not folded; root set at 2nd alloc is still empty!)
        0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0, // struct.new 0 (x + 2)
    ];
    // f5: bounded 16-iteration counted loop -> cancel poll elided!
    let f5 = vec![
        0x41, 0, 0x21, 1, // i = 0
        0x41, 0, 0x21, 2, // acc = 0
        0x03, 0x40, // loop
        0x20, 2, 0x20, 0, 0x6a, 0x20, 1, 0x6a, 0x21, 2, // acc += x + i
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, // i = i + 1
        0x41, 16, 0x48, 0x0d, 0,    // br_if 0 (i <s 16)
        0x0b, // end loop
        0x20, 2,
    ];

    // Global 0: (mut (ref null 0)) = ref.null 0
    let glob_body = vec![1u8, 0x63, 0, 1, 0xd0, 0, 0x0b];
    let enc_f2 = {
        let mut b = vec![1u8, 1, 0x63, 2]; // 1 local of (ref null 2)
        b.extend_from_slice(&f2);
        b.push(0x0b);
        let mut out = vec![b.len() as u8];
        out.extend_from_slice(&b);
        out
    };
    let mut code = vec![6u8];
    code.extend_from_slice(&enc_body(&[], &f0));
    code.extend_from_slice(&enc_body(&[], &f1));
    code.extend_from_slice(&enc_f2);
    code.extend_from_slice(&enc_body(&[], &f3));
    code.extend_from_slice(&enc_body(&[], &f4));
    code.extend_from_slice(&enc_body(&[(2, 0x7f)], &f5));

    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[3, 3, 3, 4, 5, 3]),
        section(6, &glob_body),
        export_sec(&[
            ("sw", 0, 1),
            ("sra", 0, 2),
            ("fold", 0, 3),
            ("dedup", 0, 4),
            ("bounded", 0, 5),
        ]),
        section(10, &code),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    opt::inline_small_helpers(&mut irs, &module, None).unwrap();
    let eff = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // 1. Small br_table helper f0 was inlined into f1 (zero Op::Call left).
    let f1_calls = irs[1]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::Call { .. }))
        .count();
    assert_eq!(f1_calls, 0, "small br_table helper must be inlined into f1");

    // 2. Nested non-escaping ArrayNewFixed + StructNew in f2 both eliminated by SRA!
    let f2_allocs = irs[2]
        .blocks
        .iter()
        .flat_map(|bb| bb.insts.iter())
        .filter(|i| matches!(i.op, Op::ArrayNewFixed { .. } | Op::StructNew { .. }))
        .count();
    assert_eq!(
        f2_allocs,
        0,
        "nested non-escaping ArrayNewFixed + StructNew must both be SRA-eliminated; insts={:?}",
        irs[2].blocks[0]
            .insts
            .iter()
            .map(|i| (i.res, i.op))
            .collect::<Vec<_>>()
    );

    // 3. Lower f3 (3 folded allocs) and f4 (2 deduped stubs) in StoreCdylib mode!
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let shared =
        build_shared_rodata(dec, &module, &layout, None, &CompileBudget::new(None)).unwrap();
    let base_cfg = AllocConfig {
        allow_r12: layout.pinned_global.is_none(),
        allow_r13: false,
        allow_r14: module.memory.is_none(),
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: 0,
        coalesce_joins: false,
        host_ro_mem_mask: 0,
    };
    let cfg3 = base_cfg.for_function(&irs[3]);
    let alloc3 = allocate_with_config(&irs[3], cfg3, None).unwrap();
    let asm3 = super::lower::lower_ir_to_x64(
        &irs[3],
        &alloc3,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    assert_eq!(
        asm3.safepoints.len(),
        1,
        "3 back-to-back fixed GC allocations must fold into 1 safepoint, got {}",
        asm3.safepoints.len()
    );
    // Single-store batch commit: `mov [r11], r10` (`4d 89 13`) must appear only once for all 3 allocs.
    let alloc_ptr_stores = asm3
        .code
        .windows(3)
        .filter(|w| *w == [0x4d, 0x89, 0x13])
        .count();
    assert_eq!(
        alloc_ptr_stores, 1,
        "3 folded fixed GC allocations must commit gc_alloc_ptr once, got {alloc_ptr_stores}"
    );

    let cfg4 = base_cfg.for_function(&irs[4]);
    let alloc4 = allocate_with_config(&irs[4], cfg4, None).unwrap();
    let asm4 = super::lower::lower_ir_to_x64(
        &irs[4],
        &alloc4,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    assert_eq!(
        asm4.safepoints.len(),
        1,
        "2 cold GC stubs with identical root set must deduplicate into 1 shared safepoint, got {}",
        asm4.safepoints.len()
    );

    // 4. Bounded 64-iteration leaf loop `f5` (even after 4x unrolling) elides the cancellation poll.
    let cfg5 = base_cfg.for_function(&irs[5]);
    let alloc5 = allocate_with_config(&irs[5], cfg5, None).unwrap();
    let asm5 = super::lower::lower_ir_to_x64(
        &irs[5],
        &alloc5,
        &module,
        &layout,
        &shared.consts,
        TargetIsa::default(),
    )
    .unwrap();
    let int_word_loads = asm5
        .code
        .windows(4)
        .filter(|w| *w == (super::OFF_STORE_INTERRUPT_WORD).to_le_bytes())
        .count();
    assert_eq!(
        int_word_loads, 0,
        "bounded 64-iter leaf loop must elide cancellation poll even when unrolled, got {int_word_loads}"
    );

    // 5. Branch relaxation must preserve 16-byte loop alignment when a crossing branch sits near +127 B.
    let mut align_asm = Asm::new();
    let lbl_loop = align_asm.new_label();
    let lbl_cold = align_asm.new_label();
    align_asm.test_rr(false, Gp::Rdi, Gp::Rdi);
    align_asm.jcc(Cond::Le, lbl_cold);
    align_asm.xor_rr(false, Gp::Rax, Gp::Rax);
    align_asm.mark_align16(lbl_loop);
    align_asm.bind(lbl_loop);
    align_asm.call_reloc(super::asm::RelocTarget::Func(0));
    for _ in 0..37 {
        align_asm.add_ri(false, Gp::Rax, 1); // ~116..125 bytes crossing loop
    }
    align_asm.cmp_rr(false, Gp::Rax, Gp::Rdi);
    align_asm.jcc(Cond::L, lbl_loop);
    align_asm.ret();
    align_asm.bind(lbl_cold);
    align_asm.xor_rr(false, Gp::Rax, Gp::Rax);
    align_asm.ret();
    align_asm.finish_labels().unwrap();
    let loop_off = align_asm.relocs[0].patch_off - 1;
    assert_eq!(
        loop_off & 15,
        0,
        "crossing branch near +127 B must stay rel32 so loop header stays 16-byte aligned (off={loop_off:#x})"
    );

    // Full StoreCdylib compile with verify=true must succeed cleanly!
    let so = compile_wasm_to_x64_so(
        &wasm,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            opt: true,
            verify: true,
            ..Default::default()
        },
    )
    .expect("StoreCdylib compile with edge opts must succeed");
    assert!(!so.is_empty());
}

#[test]
fn x64_store_memoryless_transitive_import_call_preserves_r13_r14() {
    use super::module::{X64Target, admit_x64_module_for_target};
    use super::regalloc::AllocConfig;
    // Memoryless StoreCdylib module:
    // - import func 0: (i32) -> i32
    // - def 0 (func 1, $mid_import): calls import 0 non-tail (clobbers R13/R14 without restoring)
    // - def 1 (func 2, $outer_calls_mid): calls local func 1 (`callee_may_switch_context == false`,
    //   `callee_may_clobber_mem_regs == true`, so MUST NOT unlock R13/R14)
    // - def 2 (func 3, $pure_leaf): local leaf
    // - def 3 (func 4, $pure_caller): calls local func 3 (MUST still unlock R13 & R14)
    let ty_body = vec![
        2u8, // 2 types
        0x60, 1, 0x7f, 1, 0x7f, // type 0: (i32) -> i32
        0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 1: (i32, i32) -> i32
    ];
    // import "env" "imp" (func (type 0))
    let imp_body = vec![1u8, 3, b'e', b'n', b'v', 3, b'i', b'm', b'p', 0x00, 0];
    let f_mid = [0x20, 0, 0x10, 0, 0x41, 1, 0x6a]; // local.get 0; call 0; i32.const 1; i32.add
    let f_outer = [0x20, 0, 0x10, 1, 0x20, 1, 0x6a]; // local.get 0; call 1; local.get 1; i32.add
    let f_leaf = [0x20, 0, 0x41, 7, 0x6a]; // local.get 0; i32.const 7; i32.add
    let f_pure = [0x20, 0, 0x10, 3, 0x20, 1, 0x6a]; // local.get 0; call 3; local.get 1; i32.add
    let mut code = vec![4u8];
    code.extend_from_slice(&enc_body(&[], &f_mid));
    code.extend_from_slice(&enc_body(&[], &f_outer));
    code.extend_from_slice(&enc_body(&[], &f_leaf));
    code.extend_from_slice(&enc_body(&[], &f_pure));
    let wasm = wasm_module(&[
        section(1, &ty_body),
        section(2, &imp_body),
        func_sec(&[0, 1, 0, 1]),
        export_sec(&[("outer", 0, 2), ("pure", 0, 4)]),
        section(10, &code),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module_for_target(dec, X64Target::StoreCdylib, None).unwrap();
    assert!(module.memory.is_none());
    let mut irs: Vec<IrFunc> = (0..dec.code.len())
        .map(|bi| lower_wasm_to_ir(dec, &module, module.imports.len() + bi).unwrap())
        .collect();
    super::opt::mark_context_switching_functions(
        &mut irs,
        module.imports.len(),
        &CompileBudget::new(None),
    )
    .unwrap();

    let mid_idx = module.imports.len() as u32;
    let pure_leaf_idx = (module.imports.len() + 2) as u32;
    let outer_ir = &irs[1];
    let pure_caller_ir = &irs[3];
    assert!(
        !outer_ir.callee_may_switch_context(mid_idx),
        "non-tail import caller should not force R15 save in caller"
    );
    assert!(
        outer_ir.callee_may_clobber_mem_regs(mid_idx),
        "non-tail import caller MUST be marked as clobbering R13/R14"
    );
    assert!(
        !pure_caller_ir.callee_may_clobber_mem_regs(pure_leaf_idx),
        "pure local callee must not clobber R13/R14"
    );

    let base_cfg = AllocConfig {
        allow_r12: true,
        allow_r13: false,
        allow_r14: true,
        has_bmi2: false,
        allow_xmm16_31: false,
        is_store: true,
        n_imports: module.imports.len(),
        coalesce_joins: false,
        host_ro_mem_mask: 0,
    };
    let outer_cfg = base_cfg.for_function(outer_ir);
    assert!(
        !outer_cfg.allow_r13 && !outer_cfg.allow_r14,
        "transitive import caller must not borrow R13 or R14"
    );
    let pure_cfg = base_cfg.for_function(pure_caller_ir);
    assert!(
        pure_cfg.allow_r13 && pure_cfg.allow_r14,
        "pure local caller in memoryless Store module should still borrow R13 and R14"
    );
}

#[test]
fn squid_cold_section_blocks_inlining_orders_text_and_annotates_c() {
    let custom_sec = |name: &str, data: &[u8]| -> Vec<u8> {
        let mut p = Vec::new();
        leb_u32(&mut p, name.len() as u32);
        p.extend_from_slice(name.as_bytes());
        p.extend_from_slice(data);
        section(0, &p)
    };
    let build_mod = |extra: Option<Vec<u8>>| -> Vec<u8> {
        let ty_body = vec![1u8, 0x60, 1, 0x7f, 1, 0x7f]; // (i32) -> i32
        // f0 (cold helper): x + 111
        let f0 = [0x20, 0, 0x41, 0xef, 0x00, 0x6a];
        // f1 (hot caller): call f0(x) + call f2(x)
        let f1 = [0x20, 0, 0x10, 0, 0x20, 0, 0x10, 2, 0x6a];
        // f2 (hot helper): x + 7
        let f2 = [0x20, 0, 0x41, 7, 0x6a];
        let mut code = vec![3u8];
        code.extend_from_slice(&enc_body(&[], &f0));
        code.extend_from_slice(&enc_body(&[], &f1));
        code.extend_from_slice(&enc_body(&[], &f2));
        let mut secs = vec![
            section(1, &ty_body),
            func_sec(&[0, 0, 0]),
            export_sec(&[("hot", 0, 1)]),
            section(10, &code),
        ];
        if let Some(c) = extra {
            secs.push(c);
        }
        wasm_module(&secs)
    };

    // 1. Valid "squid:cold" v1 marking f0 cold.
    let wasm_cold = build_mod(Some(custom_sec("squid:cold", &[1, 1, 0])));
    let val =
        wtime_validate::validate(&wasm_cold, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    assert_eq!(module.squid_cold_funcs, vec![true, false, false]);

    let mut irs: Vec<Option<IrFunc>> = (0..dec.code.len())
        .map(|bi| Some(lower_wasm_to_ir(dec, &module, bi).unwrap()))
        .collect();
    let in_cycle = vec![false; 3];
    let topo = vec![0, 2, 1];
    let call_counts = vec![1u32, 0, 1];
    let _ = super::opt::inline_small_helpers_subset_parallel_with_pre_and_pgo(
        &mut irs,
        &in_cycle,
        &topo,
        &call_counts,
        &module,
        0,
        super::opt::InlineMode::ColdNoCache,
        1,
        None,
        None,
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let hot_ir = irs[1].as_ref().unwrap();
    let calls_f0 = hot_ir.blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 0, .. }))
    });
    let calls_f2 = hot_ir.blocks.iter().any(|bb| {
        bb.insts
            .iter()
            .any(|i| matches!(i.op, Op::Call { func: 2, .. }))
    });
    assert!(
        calls_f0,
        "squid:cold callee f0 must NOT be inlined into hot caller"
    );
    assert!(
        !calls_f2,
        "non-cold tiny helper f2 SHOULD be inlined into hot caller"
    );

    // 2. Compiled x64 `.so` differs from unannotated build (cold tail + kept call) and matches
    //    incremental cache bit-for-bit.
    let wasm_plain = build_mod(None);
    let so_plain = compile_wasm_to_x64_so(&wasm_plain, &X64CompileOptions::default()).unwrap();
    let so_cold = compile_wasm_to_x64_so(&wasm_cold, &X64CompileOptions::default()).unwrap();
    assert_ne!(
        so_plain, so_cold,
        "squid:cold metadata must affect x64 inlining and .text placement"
    );

    // 3. C backend: cold f0 must NOT become an inline helper and MUST carry WT_COLD.
    let root = crate::build::create_fresh_test_root("wtime-aot-squid-cold-c");
    crate::cgen::generate_c(&wasm_cold, &root.0, crate::cgen::COpt::O2).unwrap();
    let mut all_c = String::new();
    for ent in std::fs::read_dir(&root.0).unwrap() {
        let p = ent.unwrap().path();
        if p.extension().is_some_and(|e| e == "c" || e == "h") {
            all_c.push_str(&std::fs::read_to_string(&p).unwrap());
        }
    }
    assert!(
        all_c.contains("WT_COLD ") && all_c.contains("f0("),
        "C backend must annotate squid:cold function f0 with WT_COLD"
    );
    assert!(
        !all_c.contains("f0_inl("),
        "C backend must NOT emit squid:cold function f0 as static inline helper"
    );

    // 4. Unknown version or truncated squid:cold section is safely ignored.
    for bad in [vec![2, 1, 0], vec![1, 5, 0], vec![]] {
        let wasm_bad = build_mod(Some(custom_sec("squid:cold", &bad)));
        let v =
            wtime_validate::validate(&wasm_bad, &x64_validate_features(), &x64_validate_limits())
                .unwrap();
        let m = admit_x64_module(v.decoded()).unwrap();
        assert!(
            m.squid_cold_funcs.is_empty(),
            "malformed/unknown squid:cold payload {bad:?} must be ignored"
        );
    }
}

#[test]
fn regalloc_loop_depth_tier_and_isqrt_protects_loop_accumulators() {
    use super::regalloc::{AllocConfig, Loc, allocate_with_config};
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
        super::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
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
    use super::regalloc::{AllocConfig, Loc, allocate_with_config};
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
        super::opt::compute_module_effects(std::slice::from_ref(&ir), &module, None).unwrap();
    super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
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

#[test]
fn avx2_byte_mask32_fusion_disasm_vzeroupper_and_native_parity() {
    // Helper to encode a SIMD prefix opcode `0xfd <uleb>`
    let push_simd = |out: &mut Vec<u8>, op: u32| {
        out.push(0xfd);
        leb_u32(out, op);
    };
    // Helper: v128.load align=0 offset=off mem=mem_idx
    let push_v128_load = |out: &mut Vec<u8>, mem: u32, off: u32| {
        out.push(0xfd);
        out.push(0x00);
        if mem == 0 {
            out.push(0x00);
        } else {
            out.push(0x40);
            leb_u32(out, mem);
        }
        leb_u32(out, off);
    };
    // Build a 1-stream 32B scan body using immediate memarg offset +16:
    // (param base: i32, needle: i32) -> i32
    let mut b_scan1 = Vec::new();
    // l2 = i8x16.splat(needle)
    b_scan1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut b_scan1, 0x0f);
    b_scan1.extend_from_slice(&[0x21, 2]);
    // lo = i8x16.bitmask(i8x16.eq(v128.load(base, 0), l2))
    b_scan1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut b_scan1, 0, 0);
    b_scan1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut b_scan1, 0x23);
    push_simd(&mut b_scan1, 0x64);
    // hi = i8x16.bitmask(i8x16.eq(v128.load(base, 16), l2)) << 16
    b_scan1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut b_scan1, 0, 16);
    b_scan1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut b_scan1, 0x23);
    push_simd(&mut b_scan1, 0x64);
    b_scan1.extend_from_slice(&[0x41, 16, 0x74, 0x72]); // shl 16; i32.or

    // Build a 2-stream 32B scan body matching exact `ripgrep/scan.sq` address form:
    // (param ptr: i32, at: i32, off: i32, c0: i32, c1: i32) -> i32
    let build_scan2 = |comb_op: u32, use_add16_form: bool| -> Vec<u8> {
        let mut b = Vec::new();
        // l5 = splat(c0), l6 = splat(c1)
        b.extend_from_slice(&[0x20, 3]);
        push_simd(&mut b, 0x0f);
        b.extend_from_slice(&[0x21, 5]);
        b.extend_from_slice(&[0x20, 4]);
        push_simd(&mut b, 0x0f);
        b.extend_from_slice(&[0x21, 6]);
        // Low 16B:
        // a_lo = v128.load(ptr + at, 0)
        b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a]);
        push_v128_load(&mut b, 0, 0);
        b.extend_from_slice(&[0x20, 5]);
        push_simd(&mut b, 0x23);
        // b_lo = v128.load(ptr + (at + off), 0)
        b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x6a]);
        push_v128_load(&mut b, 0, 0);
        b.extend_from_slice(&[0x20, 6]);
        push_simd(&mut b, 0x23);
        push_simd(&mut b, comb_op);
        push_simd(&mut b, 0x64);
        // High 16B:
        if use_add16_form {
            // a_hi = v128.load(ptr + (at + 16), 0)
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x41, 16, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 0);
        } else {
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a]);
            push_v128_load(&mut b, 0, 16);
        }
        b.extend_from_slice(&[0x20, 5]);
        push_simd(&mut b, 0x23);
        if use_add16_form {
            // b_hi = v128.load(ptr + ((at + off) + 16), 0)
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x41, 16, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 0);
        } else {
            b.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2, 0x6a, 0x6a]);
            push_v128_load(&mut b, 0, 16);
        }
        b.extend_from_slice(&[0x20, 6]);
        push_simd(&mut b, 0x23);
        push_simd(&mut b, comb_op);
        push_simd(&mut b, 0x64);
        b.extend_from_slice(&[0x41, 16, 0x74, 0x72]); // (hi << 16) | lo
        b
    };

    // f0: scan1_off, f1: scan2_minu (add16), f2: scan2_and, f3: scan2_or, f4: scan2_xor, f5: scan2_maxu
    // f6: dispatch(case_id: i32) -> i32 for oracle/native parity testing!
    let b_minu = build_scan2(0x77, true);
    let b_and = build_scan2(0x4e, true);
    let b_or = build_scan2(0x50, false);
    let b_xor = build_scan2(0x51, false);
    let b_maxu = build_scan2(0x79, true);

    // Dispatcher `run(case_id: i32) -> i32` calling f0..f5 on deterministic active-data bytes.
    // Active data at offset 0..80:
    //   byte[i] = b'a' if i in {0, 7, 15, 16, 23, 31, 32, 33} else b'x'
    //   offset 40..80 has overlapping pattern for stream B.
    let mut mem_init = vec![b'x'; 96];
    for &i in &[0usize, 5, 15, 16, 22, 31, 32, 35, 45, 50, 62] {
        mem_init[i] = b'A';
    }
    for &i in &[3usize, 8, 18, 19, 25, 34, 38, 48, 65] {
        mem_init[i] = b'Z';
    }
    let mut b_run = Vec::new();
    let cases: &[(u32, &[i32])] = &[
        (0, &[0, b'A' as i32]), // 0: 1-stream aligned, hits bits 0,5,15,16,22,31
        (0, &[3, b'A' as i32]), // 1: 1-stream unaligned (+3), hits across 16B boundary
        (0, &[0, b'Q' as i32]), // 2: 1-stream zero matches
        (1, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 3: 2-stream min_u (ripgrep pattern!)
        (1, &[2, 1, 3, b'A' as i32, b'Z' as i32]), // 4: 2-stream min_u unaligned
        (2, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 5: 2-stream and
        (3, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 6: 2-stream or
        (4, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 7: 2-stream xor
        (5, &[0, 0, 3, b'A' as i32, b'Z' as i32]), // 8: 2-stream max_u
        (0, &[65505, b'A' as i32]), // 9: OOB trap (65505 + 32 == 65537 > 65536)
        (0, &[65504, b'A' as i32]), // 10: exact last valid 32B window (65504..65536)
    ];
    for (ci, &(fidx, args)) in cases.iter().enumerate() {
        b_run.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b_run, ci as i32);
        b_run.extend_from_slice(&[0x46, 0x04, 0x40]); // i32.eq; if
        for &a in args {
            b_run.push(0x41);
            leb_i32(&mut b_run, a);
        }
        b_run.push(0x10);
        leb_u32(&mut b_run, fidx);
        b_run.extend_from_slice(&[0x0f, 0x0b]); // return; end
    }
    b_run.extend_from_slice(&[0x41, 0]);

    let ty_body = vec![
        3u8, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 0: (i32, i32) -> i32
        0x60, 5, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, // type 1: (5×i32) -> i32
        0x60, 1, 0x7f, 1, 0x7f, // type 2: (i32) -> i32
    ];
    let mut code = vec![7u8];
    code.extend_from_slice(&enc_body(&[(1, 0x7b)], &b_scan1));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_minu));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_and));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_or));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_xor));
    code.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_maxu));
    code.extend_from_slice(&enc_body(&[], &b_run));
    let mut data_payload = vec![1u8, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, mem_init.len() as u32);
    data_payload.extend_from_slice(&mem_init);
    // Memory with explicit max=2 (< 65536 so add16 wrap-free proof applies!)
    let mem_sec = section(5, &[1, 1, 1, 2]);
    let wasm = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0, 1, 1, 1, 1, 1, 2]),
        mem_sec,
        export_sec(&[
            ("scan1", 0, 0),
            ("scan2_minu", 0, 1),
            ("scan2_and", 0, 2),
            ("scan2_or", 0, 3),
            ("scan2_xor", 0, 4),
            ("scan2_maxu", 0, 5),
            ("run", 0, 6),
        ]),
        section(10, &code),
        section(11, &data_payload),
    ]);

    // 1. Verify Stage 2 emits `Op::Avx2ByteMask32` on ALL 6 scan functions!
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let dec = val.decoded();
    let module = admit_x64_module(dec).unwrap();
    let irs_raw: Vec<IrFunc> = (0..6)
        .map(|bi| lower_wasm_to_ir(dec, &module, bi).unwrap())
        .collect();
    let effects = super::opt::compute_module_effects(&irs_raw, &module, None).unwrap();
    for (bi, raw) in irs_raw.iter().enumerate() {
        let mut ir = raw.clone();
        super::opt::optimize_func_stage2(&mut ir, &module, &effects, None).unwrap();
        verify_ir(&ir, &module).unwrap();
        assert!(
            ir.blocks.iter().any(|bb| bb
                .insts
                .iter()
                .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
            "expected func {bi} to emit Op::Avx2ByteMask32"
        );
    }

    // 2. Wrap-guard negative test: memory with max=65536 (no explicit max) must NOT fuse
    //    `addr + 16` (wrap risk at 0xffff_fff0), while immediate memarg `offset=16` STILL fuses!
    let wasm_4gib = wasm_module(&[
        section(1, &ty_body),
        func_sec(&[0, 1]),
        section(5, &[1, 0, 1]), // min=1, no max -> eff_max = 65536
        export_sec(&[("scan1", 0, 0), ("scan2_minu", 0, 1)]),
        section(10, &{
            let mut c = vec![2u8];
            c.extend_from_slice(&enc_body(&[(1, 0x7b)], &b_scan1));
            c.extend_from_slice(&enc_body(&[(2, 0x7b)], &b_minu));
            c
        }),
    ]);
    let val4 =
        wtime_validate::validate(&wasm_4gib, &x64_validate_features(), &x64_validate_limits())
            .unwrap();
    let mod4 = admit_x64_module(val4.decoded()).unwrap();
    let ir4: Vec<IrFunc> = (0..2)
        .map(|bi| lower_wasm_to_ir(val4.decoded(), &mod4, bi).unwrap())
        .collect();
    let eff4 = super::opt::compute_module_effects(&ir4, &mod4, None).unwrap();
    let mut ir4_0 = ir4[0].clone();
    super::opt::optimize_func_stage2(&mut ir4_0, &mod4, &eff4, None).unwrap();
    assert!(
        ir4_0.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
        "memarg offset+16 must still fuse when max_pages == 65536"
    );
    let mut ir4_1 = ir4[1].clone();
    super::opt::optimize_func_stage2(&mut ir4_1, &mod4, &eff4, None).unwrap();
    assert!(
        !ir4_1.blocks.iter().any(|bb| bb
            .insts
            .iter()
            .any(|i| matches!(i.op, Op::Avx2ByteMask32 { .. }))),
        "wrapping addr+16 must NOT fuse when max_pages == 65536"
    );

    // 3. Compile x64-v2 (SSE2 fallback) and x64-v3 (AVX2) and inspect AVX2 disassembly!
    let isa_v2 = TargetIsa::default();
    let isa_v3 = TargetIsa {
        has_abm_bmi1: true,
        has_bmi2: true,
        has_avx2: true,
        has_avx512: false,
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

    // Verify `objdump` decodes valid AVX2 instructions including `vinserti128`, `vpcmpeqb`,
    // `vpminub`, `vpmovmskb`, and `vzeroupper`!
    let root = crate::build::create_fresh_test_root("wtime-aot-avx2-bytemask32");
    let v3_path = root.0.join("v3.so");
    std::fs::write(&v3_path, &so_v3).unwrap();
    if let Ok(od) = std::process::Command::new("objdump")
        .args(["-d", v3_path.to_str().unwrap()])
        .output()
        && od.status.success()
    {
        let dis = String::from_utf8_lossy(&od.stdout);
        for mnem in [
            "vinserti128",
            "vpcmpeqb",
            "vpminub",
            "vpand",
            "vpor",
            "vpxor",
            "vpmaxub",
            "vpmovmskb",
            "vzeroupper",
        ] {
            assert!(
                dis.contains(mnem),
                "expected AVX2 disassembly to contain `{mnem}`"
            );
        }
    }

    // 4. Verify live native execution parity against `wtime-runtime` on BOTH x64-v2 & x64-v3!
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
    for ci in 0..cases.len() {
        match store.invoke(run_fn, &[wtime_runtime::Value::I32(ci as i32)]) {
            Ok(wtime_runtime::RunOutcome::Returned(vals)) => match vals[0] {
                wtime_runtime::Value::I32(x) => expected.push(Ok(x as u32)),
                other => panic!("unexpected return: {other:?}"),
            },
            Err(e) if e.trap_code == Some(wtime_types::TrapCode::MemoryOutOfBounds) => {
                expected.push(Err(2));
            }
            other => panic!("unexpected oracle outcome on case {ci}: {other:?}"),
        }
    }
    assert_eq!(expected[9], Err(2), "case 9 must trap OOB");
    assert!(
        expected[0].unwrap() != 0 && expected[3].unwrap() != 0,
        "cases 0 and 3 must produce non-zero 32-bit match masks"
    );

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let mut script = String::new();
        for ci in 0..cases.len() {
            script.push_str(&format!("call run {ci:x}\n"));
        }
        for (name, bytes, req_avx2) in [("v2.so", &so_v2, false), ("v3.so", &so_v3, true)] {
            if req_avx2 && !std::arch::is_x86_feature_detected!("avx2") {
                continue;
            }
            let so_path = root.0.join(name);
            std::fs::write(&so_path, bytes).unwrap();
            let mut child = Command::new(driver)
                .arg(&so_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{name} oracle driver failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = std::str::from_utf8(&out.stdout).unwrap();
            let mut lines = stdout.lines();
            assert_eq!(lines.next(), Some("NEW_OK"), "{name}: {stdout}");
            for (ci, &exp) in expected.iter().enumerate() {
                let line = lines.next().expect("missing CALL line");
                let parts: Vec<&str> = line.split_whitespace().collect();
                assert_eq!(parts[0], "CALL", "{name} case {ci}: {line}");
                let rc: i32 = parts[1].parse().unwrap();
                let res = u64::from_str_radix(parts[2], 16).unwrap();
                let trap: u8 = parts[3].parse().unwrap();
                match exp {
                    Ok(v) => assert_eq!(
                        (rc, trap, res),
                        (0, 0, u64::from(v)),
                        "{name} case {ci} mismatch"
                    ),
                    Err(tr) => {
                        assert_ne!(rc, 0, "{name} case {ci} should trap");
                        assert_eq!(trap, tr, "{name} case {ci} trap mismatch");
                    }
                }
            }
        }
    }
}

#[test]
fn x64_jump_table_targets_shared_trap_bodies() {
    use super::{TRAP_DIV_ZERO, TRAP_INDIRECT_CALL, TRAP_INVALID_CONV, TRAP_OOB};
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[])]),
        func_sec(&[0]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[], &[])]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    let mut ir = lower_wasm_to_ir_unopt(val.decoded(), &module, 0).unwrap();
    ir.blocks.truncate(1);
    let codes = [
        TRAP_DIV_ZERO,
        TRAP_INDIRECT_CALL,
        TRAP_OOB,
        TRAP_INVALID_CONV,
    ]
    .repeat(2);
    let targets: Vec<_> = codes
        .iter()
        .map(|&code| {
            let bid = BlockId(ir.blocks.len() as u32);
            ir.blocks.push(Block {
                params: vec![],
                insts: vec![Inst {
                    res: None,
                    op: Op::Trap(code),
                }],
                term: Term::Unreachable,
                is_loop_header: false,
                preds: 1,
            });
            (bid, ValRange::EMPTY)
        })
        .collect();
    ir.blocks[0].term = Term::BrTable {
        idx: ir.params[0],
        table_idx: 0,
    };
    ir.br_tables.push(super::ir::BrTableData {
        default: targets[0],
        unique_edges: targets.clone(),
        targets,
    });
    let alloc = allocate(&ir).unwrap();
    let asm = super::lower::lower_ir_to_x64_with_outline(
        &ir,
        &alloc,
        &module,
        &layout,
        &super::RodataConsts::default(),
        TargetIsa::default(),
        None,
        None,
        None,
        None,
        true,
        false,
    )
    .unwrap();
    let ranges = asm.block_range_offsets().unwrap();
    let entries = asm.try_export_jt_entries().unwrap();
    assert_eq!(entries.len(), codes.len());
    for (&code, &(_, _, offset)) in codes.iter().zip(&entries) {
        let mut stub = Asm::new();
        stub.mov_ri32(Gp::R11, u32::from(code));
        assert!(asm.code[offset as usize..].starts_with(&stub.code));
        assert_eq!(
            asm.code
                .windows(stub.code.len())
                .filter(|w| *w == stub.code)
                .count(),
            1
        );
    }
    assert!(ranges[1..].iter().all(|r| r.is_empty()));
}

#[test]
fn x64_dominated_gc_guards_and_dynamic_array_scratch() {
    use super::module::{X64Target, admit_x64_module_for_target};
    let wasm = wasm_module(&[
        section(
            1,
            &[3, 0x5e, 0x7f, 0, 0x5f, 1, 0x7f, 0, 0x60, 1, 0x7f, 1, 0x7f],
        ),
        func_sec(&[2, 2]),
        export_sec(&[("array", 0, 0), ("struct", 0, 1)]),
        code_sec(&[
            // array.new followed by two ref.as_non_null guards and array.len
            enc_body(&[], &[0x41, 9, 0x20, 0, 0xfb, 6, 0, 0xd4, 0xd4, 0xfb, 15]),
            // struct.new followed by two ref.as_non_null guards and struct.get
            enc_body(&[], &[0x20, 0, 0xfb, 0, 1, 0xd4, 0xd4, 0xfb, 2, 1, 0]),
        ]),
    ]);
    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module_for_target(val.decoded(), X64Target::StoreCdylib, None).unwrap();
    let layout = CtxLayout::compute(&module, Vec::new()).unwrap();
    for func in 0..2 {
        let ir = lower_wasm_to_ir_unopt(val.decoded(), &module, func).unwrap();
        let config = super::regalloc::AllocConfig {
            is_store: true,
            ..Default::default()
        }
        .for_function(&ir);
        let alloc = super::regalloc::allocate_with_config(&ir, config, None).unwrap();
        let asm = super::lower::lower_ir_to_x64_with_outline(
            &ir,
            &alloc,
            &module,
            &layout,
            &super::RodataConsts::default(),
            TargetIsa::default(),
            None,
            None,
            None,
            None,
            true,
            false,
        )
        .unwrap();
        let ranges = asm.block_range_offsets().unwrap();
        // R15-relative disp8 memory operands in the array allocation used to read
        // or write offset 0x40 on both sides of the collection safepoint.
        let accesses = asm
            .code
            .windows(4)
            .filter(|w| {
                (w[0] & 0xf9) == 0x49
                    && matches!(w[1], 0x89 | 0x8b | 0x03 | 0x2b)
                    && w[2] & 0xc7 == 0x47
                    && w[3] == super::OFF_SCRATCH_TMP as u8
            })
            .count();
        if func == 0 {
            assert_eq!(accesses, 0);
        }
        let mut dominated_guards = 0;
        for (&bid, range) in alloc.block_order.iter().zip(ranges) {
            let bb = &ir.blocks[bid as usize];
            if bid != 0 && bb.insts.is_empty() && matches!(bb.term, Term::CmpBranch { .. }) {
                dominated_guards += 1;
                let code = &asm.code[range.start as usize..range.end as usize];
                assert!(
                    code.is_empty() || matches!(code, [0xeb, _] | [0xe9, _, _, _, _]),
                    "redundant null guard: {code:02x?}"
                );
            }
        }
        assert_eq!(dominated_guards, 1);
    }
}

fn spill_test_alloc(wasm: &[u8], func: usize) -> (IrFunc, super::regalloc::AllocResult) {
    use super::regalloc::{AllocConfig, allocate_with_config};
    use super::verify::verify_alloc_with_config;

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

pub(super) fn x64_elf_text(image: &[u8]) -> &[u8] {
    // The second ELF64 program header describes the executable .text segment.
    let read = |off| u64::from_le_bytes(image[off..off + 8].try_into().unwrap()) as usize;
    let ph = read(32) + 56;
    let offset = read(ph + 8);
    &image[offset..offset + read(ph + 32)]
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
    if let Some(driver) = super::tests_oracle::get_oracle_driver() {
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

pub(super) fn spill_gc_wasm() -> Vec<u8> {
    // Type 0: a mutable i64 box. Type 1: a mutable i32 array for heap churn.
    // Functions 0 and 1 are an allocation-heavy callee and the exported caller.
    let types = [
        4, 0x5f, 1, 0x7e, 1, 0x5e, 0x7f, 1, 0x60, 0, 0, 0x60, 1, 0x7e, 1, 0x7e,
    ];
    let mut churn = Vec::new();
    for len in [1024; 48].into_iter().chain([70_000]) {
        churn.push(0x41); // i32.const len
        leb_i32(&mut churn, len);
        churn.extend_from_slice(&[0xfb, 0x07, 1, 0x1a]); // array.new_default 1; drop
    }

    let mut body = Vec::new();
    let hash_local = 37;
    for (phase, locals) in [(0, 1..13), (1, 13..25), (2, 25..37)] {
        for local in locals.clone() {
            body.extend_from_slice(&[0x20, 0, 0x42]); // local.get arg; i64.const local
            leb_i64(&mut body, i64::from(local));
            body.push(0x85); // i64.xor
            if phase != 0 {
                body.extend_from_slice(&[0xfb, 0x00, 0]); // struct.new 0
            }
            if phase == 2 {
                body.extend_from_slice(&[0xfb, 0x1b]); // extern.convert_any
            }
            body.extend_from_slice(&[0x21, local]); // local.set
        }
        body.extend_from_slice(&[0x10, 0]); // call churn with all 12 values live
        if phase == 0 {
            // Compare all live-across-call scalars before their first reload, including spills.
            for local in locals.clone() {
                body.extend([0x20, local, 0x42]);
                leb_i64(&mut body, 0x1234);
                body.extend([0x51, 0x04, 0x40, 0x00, 0x0b]); // i64.eq; if; unreachable; end
            }
        }
        for local in locals {
            // Multiply the running hash so swapping any two roots changes the result.
            body.extend_from_slice(&[0x20, hash_local, 0x42, 31, 0x7e, 0x20, local]);
            if phase == 2 {
                body.extend_from_slice(&[0xfb, 0x1a]); // any.convert_extern
            }
            if phase != 0 {
                body.extend_from_slice(&[0xfb, 0x16, 0, 0xfb, 0x02, 0, 0]); // cast; struct.get
            }
            body.extend_from_slice(&[0x7c, 0x21, hash_local]); // i64.add; local.set
        }
    }
    body.extend_from_slice(&[0x20, hash_local]);
    wasm_module(&[
        section(1, &types),
        func_sec(&[2, 3]),
        export_sec(&[("run", 0, 1)]),
        code_sec(&[
            enc_body(&[], &churn),
            enc_body(&[(12, 0x7e), (12, 0x6e), (12, 0x6f), (1, 0x7e)], &body),
        ]),
    ])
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
        target: super::module::X64Target::StoreCdylib,
        store_context_restore: super::StoreContextRestore::Shared,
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

pub(super) fn size_gc_simd_wasm(functions: u32, loops: u8) -> Vec<u8> {
    let push_const = |body: &mut Vec<u8>, value| {
        body.push(0x41);
        leb_i32(body, value);
    };
    let push_simd = |body: &mut Vec<u8>, opcode| {
        body.push(0xfd);
        leb_u32(body, opcode);
    };
    let mut helper = vec![0x20, 0];
    for i in 0..5 {
        // Mix the seed through wrapping multiplication, unsigned shifts, and XOR.
        helper.extend([0x41, i + 3, 0x6c, 0x20, 0, 0x41, 2 * i + 1, 0x76, 0x73]);
    }
    let mut bodies = vec![enc_body(&[], &helper)];
    let names: Vec<_> = (0..functions).map(|i| format!("f{i}")).collect();
    let exports: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), 0, i as u32 + 1))
        .collect();
    for i in 0..functions {
        // Fixed struct and array, then variable-sized array. Global writes keep the
        // allocations observable and prevent scalar replacement or adjacent batching.
        let mut body = vec![
            0x20, 0, 0xfb, 0, 1, 0x24, 0, 0x20, 0, 0x41, 3, 0xfb, 6, 2, 0x24, 1, 0x20, 0, 0x41, 15,
            0x71, 0xfb, 7, 2, 0x24, 1, 0x20, 0, 0x10, 0, 0x21, 1,
        ];
        for j in 0..loops {
            body.extend([0x41, 4, 0x21, 2, 0x03, 0x40]);
            body.extend([0x20, 2, 0x41, 4, 0x74]);
            push_simd(&mut body, 0);
            body.extend([4, 0]);
            push_const(&mut body, 128 + 16 * i32::from(j));
            push_simd(&mut body, 0);
            body.extend([4, 0]);
            push_simd(&mut body, 174); // i32x4.add
            push_simd(&mut body, 27); // i32x4.extract_lane
            body.extend([j % 4, 0x21, 3]);
            body.extend([0x20, 1, 0x20, 3, 0x6a, 0x20, 0, 0x45, 0x04, 0x7f]);
            push_const(&mut body, ((i + u32::from(j)) % 49 + 1) as i32);
            body.extend([0x05, 0x20, 2, 0x0b, 0x73, 0x21, 1]);
            body.extend([
                0x20, 2, 0x41, 1, 0x6b, 0x22, 2, 0x41, 0, 0x4a, 0x0d, 0, 0x0b,
            ]);
        }
        // Keep the first allocation live across later allocation safepoints.
        body.extend([0x20, 1, 0x23, 0, 0xfb, 2, 1, 0, 0x6a]);
        bodies.push(enc_body(&[(3, 0x7f)], &body));
    }
    let cold_functions: Vec<_> = (10..=functions).step_by(10).collect();
    let mut cold = Vec::new();
    enc_str(&mut cold, "squid:cold");
    cold.push(1);
    leb_u32(&mut cold, cold_functions.len() as u32);
    for f in cold_functions {
        leb_u32(&mut cold, f);
    }
    wasm_module(&[
        section(
            1,
            &[3, 0x60, 1, 0x7f, 1, 0x7f, 0x5f, 1, 0x7f, 1, 0x5e, 0x7f, 1],
        ),
        func_sec(&vec![0; bodies.len()]),
        section(5, &[1, 1, 1, 1]),
        section(
            6,
            &[2, 0x63, 1, 1, 0xd0, 1, 0x0b, 0x63, 2, 1, 0xd0, 2, 0x0b],
        ),
        export_sec(&exports),
        code_sec(&bodies),
        section(0, &cold),
    ])
}

#[test]
fn x64_size_mode_separates_cache_entries_and_survives_warm_reuse() {
    // The GC pipeline does not use function caching. Use a scalar/loop module
    // here so this test exercises both the validation index and native bodies.
    let wasm = super::tests_oracle::build_stage9_loop_opt_test_wasm();
    let cache = crate::build::create_fresh_test_root("wtime-aot-size-cache");
    let opts = X64CompileOptions {
        jobs: 1,
        verify: true,
        ..Default::default()
    };
    let cached = |optimize_for_size| X64CompileOptions {
        optimize_for_size,
        inc_cache_dir: Some(cache.0.clone()),
        cache_key_salt: Some([0x42; 32]),
        ..opts.clone()
    };
    let speed = compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap();
    let size = compile_wasm_to_x64_so(&wasm, &cached(true)).unwrap();
    assert!(x64_elf_text(&size).len() < x64_elf_text(&speed).len());
    assert_eq!(
        speed,
        compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap()
    );
    assert_eq!(size, compile_wasm_to_x64_so(&wasm, &cached(true)).unwrap());
    let uncached = X64CompileOptions {
        optimize_for_size: true,
        ..opts.clone()
    };
    assert_eq!(size, compile_wasm_to_x64_so(&wasm, &uncached).unwrap());
    // Change the multiplier in one loop while preserving the Wasm shell.
    let mut changed = wasm.clone();
    let mul = changed
        .windows(9)
        .position(|bytes| bytes == [0x20, 1, 0x41, 5, 0x6c, 0x20, 0, 0x20, 2])
        .unwrap();
    changed[mul + 3] = 7;
    let rebuilt = compile_wasm_to_x64_so(&changed, &cached(true)).unwrap();
    assert_ne!(rebuilt, size);
    assert_eq!(
        rebuilt,
        compile_wasm_to_x64_so(&changed, &uncached).unwrap()
    );
    assert_eq!(
        speed,
        compile_wasm_to_x64_so(&wasm, &cached(false)).unwrap()
    );
    let unoptimized = X64CompileOptions { opt: false, ..opts };
    assert_eq!(
        compile_wasm_to_x64_so(&wasm, &unoptimized).unwrap(),
        compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                optimize_for_size: true,
                ..unoptimized
            }
        )
        .unwrap()
    );
}

//! Wave 1 deep compiler verification tests for `--backend x64`:
//! - Opt-in `.eh_frame` unwind tables & DWARF `.debug_line` (`readelf` + `x64-inc` parity)
//! - Opt-in native backedge fuel metering (`consume_fuel` native `StoreCdylib` execution & zero diff)
//! - Mid-end IR verification: multi-block WasmGC SRA & partial-escape allocation sinking,
//!   general integer SLP (`i32x4` & `i64x2`), and single-block loop list scheduler
//! - Resident in-memory `WtimeAotSession` (256-fn cold vs 1-fn warm rebuild in RAM, 100% ELF parity)

use std::process::Command;
use std::time::Instant;

use super::*;
use crate::x64::compile::WtimeAotSession;
use crate::x64::ir::{LoadKind, StoreKind};
use crate::x64::module::X64Target;
use crate::x64::opt;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::x64::store_rt::{STORE_OFF_FUEL, TRAP_OUT_OF_FUEL};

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

fn verify_readelf_dwarf(label: &str, elf: &[u8], expected_min_fdes: usize) {
    let dir =
        std::env::temp_dir().join(format!("wtime-x64-dwarf-{}-{}", std::process::id(), label));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("out.elf");
    std::fs::write(&path, elf).unwrap();

    let frames = Command::new("readelf")
        .args(["--debug-dump=frames", path.to_str().unwrap()])
        .output()
        .expect("readelf must be installed to verify .eh_frame");
    let lines = Command::new("readelf")
        .args(["--debug-dump=decodedline", path.to_str().unwrap()])
        .output()
        .expect("readelf must be installed to verify .debug_line");
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        frames.status.success(),
        "{label}: readelf --debug-dump=frames failed: {}",
        String::from_utf8_lossy(&frames.stderr)
    );
    let frames_stderr = String::from_utf8_lossy(&frames.stderr);
    assert!(
        !frames_stderr.contains("Warning:") && !frames_stderr.contains("Error:"),
        "{label}: readelf --debug-dump=frames reported warnings/errors:\n{frames_stderr}"
    );
    let frames_out = String::from_utf8_lossy(&frames.stdout);
    assert!(
        frames_out.contains("CIE"),
        "{label}: missing CIE in .eh_frame:\n{frames_out}"
    );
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
        "{label}: readelf --debug-dump=decodedline reported warnings/errors:\n{lines_stderr}"
    );
    let lines_out = String::from_utf8_lossy(&lines.stdout);
    assert!(
        lines_out.contains("module.wasm"),
        "{label}: missing module.wasm in .debug_line:\n{lines_out}"
    );
}

#[test]
fn x64_dwarf_eh_frame_and_debug_line_readelf_and_inc_parity() {
    let make_wasm = |delta: i32| {
        let mut b0 = Vec::new();
        b0.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b0, delta);
        b0.push(0x6a); // x + delta

        let mut b1 = Vec::new();
        // calls f0(x) + f0(x + 1) so f1 has a real frame, callee-saved regs, and stack check.
        b1.extend_from_slice(&[0x20, 0, 0x10, 0, 0x20, 0, 0x41, 1, 0x6a, 0x10, 0, 0x6a]);

        // f2: simple loop with local accumulator
        let b2 = vec![
            0x41, 0, 0x21, 1, // acc = 0
            0x03, 0x40, // loop
            0x20, 0, 0x45, 0x0d, 1, // if n == 0 br exit
            0x20, 1, 0x20, 0, 0x6a, 0x21, 1, // acc += n
            0x20, 0, 0x41, 1, 0x6b, 0x21, 0, // n -= 1
            0x0c, 0, // br loop
            0x0b, 0x20, 1,
        ];
        let mut b2_wrapped = vec![0x02, 0x40];
        b2_wrapped.extend_from_slice(&b2[..b2.len() - 2]);
        b2_wrapped.push(0x0b);
        b2_wrapped.extend_from_slice(&[0x20, 1]);

        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f]), (&[], &[])]),
            func_sec(&[0, 0, 0, 1]),
            export_sec(&[("f0", 0, 0), ("f1", 0, 1), ("f2", 0, 2), ("_start", 0, 3)]),
            code_sec(&[
                enc_body(&[], &b0),
                enc_body(&[], &b1),
                enc_body(&[(1, 0x7f)], &b2_wrapped),
                enc_body(&[], &[]),
            ]),
        ])
    };

    let wasm_v1 = make_wasm(7);
    let wasm_v2 = make_wasm(19);

    for (tag, target) in [
        ("cdylib", X64Target::Cdylib),
        ("store", X64Target::StoreCdylib),
        ("exec", X64Target::StandaloneExec),
    ] {
        let base_opts = X64CompileOptions {
            target,
            debug_info: false,
            ..Default::default()
        };
        let no_dbg = compile_wasm_to_x64_so(&wasm_v1, &base_opts).unwrap();
        assert!(
            has_elf_section(&no_dbg, b".eh_frame").is_none(),
            "{tag}: default debug_info=false must NOT emit .eh_frame"
        );
        assert!(
            has_elf_section(&no_dbg, b".debug_line").is_none(),
            "{tag}: default debug_info=false must NOT emit .debug_line"
        );

        let dbg_opts = X64CompileOptions {
            target,
            debug_info: true,
            ..Default::default()
        };
        let with_dbg = compile_wasm_to_x64_so(&wasm_v1, &dbg_opts).unwrap();
        let (eh_ty, eh_flags, eh_addr, eh_size) =
            has_elf_section(&with_dbg, b".eh_frame").expect(".eh_frame missing");
        assert_eq!(eh_ty, 0x7000_0001, "{tag}: expected SHT_X86_64_UNWIND");
        assert_ne!(eh_flags & 2, 0, "{tag}: .eh_frame must be SHF_ALLOC");
        assert_ne!(eh_addr, 0, "{tag}: .eh_frame must have non-zero vaddr");
        assert!(eh_size > 32, "{tag}: .eh_frame unexpectedly tiny");

        let (dl_ty, dl_flags, _dl_addr, dl_size) =
            has_elf_section(&with_dbg, b".debug_line").expect(".debug_line missing");
        assert_eq!(dl_ty, 1, "{tag}: .debug_line must be SHT_PROGBITS");
        assert_eq!(dl_flags, 0, "{tag}: .debug_line must be non-ALLOC");
        assert!(dl_size > 24, "{tag}: .debug_line unexpectedly tiny");

        verify_readelf_dwarf(tag, &with_dbg, 4);
    }

    // Verify 100% byte-for-byte cold vs warm `x64-inc` parity with `debug_info: true`!
    let cache_dir =
        std::env::temp_dir().join(format!("wtime-x64-dwarf-inc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let inc_opts = X64CompileOptions {
        target: X64Target::Cdylib,
        debug_info: true,
        inc_cache_dir: Some(cache_dir.clone()),
        cache_key_salt: Some([0x44u8; 32]),
        ..Default::default()
    };
    let _cold_v1 = compile_wasm_to_x64_so(&wasm_v1, &inc_opts).unwrap();
    let warm_v2 = compile_wasm_to_x64_so(&wasm_v2, &inc_opts).unwrap();
    let cold_v2 = compile_wasm_to_x64_so(
        &wasm_v2,
        &X64CompileOptions {
            target: X64Target::Cdylib,
            debug_info: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);
    assert_eq!(
        warm_v2, cold_v2,
        "x64-inc warm build with debug_info=true must match cold ELF byte-for-byte"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn x64_store_consume_fuel_native_traps_and_zero_overhead_when_disabled() {
    // Module with:
    //   f0: sum_loop(n: i32) -> i32  (tight counting loop summing 1..=n)
    //   f1: call_sum(n: i32) -> i32  (nested call to sum_loop(n) + 1)
    //   f2: spin(x: i32) -> i32      (empty infinite loop `(loop (br 0))`)
    let make_wasm = |add_const: i32| {
        let sum_body = vec![
            0x41, 0, 0x21, 1, // acc = 0
            0x02, 0x40, // block $done
            0x03, 0x40, // loop $lp
            0x20, 0, 0x41, 0, 0x4c, 0x0d, 1, // if n <=s 0 br $done
            0x20, 1, 0x20, 0, 0x6a, 0x21, 1, // acc += n
            0x20, 0, 0x41, 1, 0x6b, 0x21, 0, // n -= 1
            0x0c, 0, // br $lp
            0x0b, 0x0b, 0x20, 1,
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
    let wasm_v2 = make_wasm(5);

    // 1. Zero codegen diff when `consume_fuel: false`.
    let default_opts = X64CompileOptions {
        target: X64Target::StoreCdylib,
        ..Default::default()
    };
    let explicit_false_opts = X64CompileOptions {
        target: X64Target::StoreCdylib,
        consume_fuel: false,
        ..Default::default()
    };
    let elf_default = compile_wasm_to_x64_so(&wasm_v1, &default_opts).unwrap();
    let elf_false = compile_wasm_to_x64_so(&wasm_v1, &explicit_false_opts).unwrap();
    assert_eq!(
        elf_default, elf_false,
        "consume_fuel=false must produce 100% byte-identical ELF"
    );

    // 2. Compile with `consume_fuel: true` and verify `x64-inc` cold vs warm ELF parity.
    let cache_dir = std::env::temp_dir().join(format!("wtime-x64-fuel-inc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let fuel_inc_opts = X64CompileOptions {
        target: X64Target::StoreCdylib,
        consume_fuel: true,
        inc_cache_dir: Some(cache_dir.clone()),
        cache_key_salt: Some([0x55u8; 32]),
        ..Default::default()
    };
    let elf_fuel_v1 = compile_wasm_to_x64_so(&wasm_v1, &fuel_inc_opts).unwrap();
    assert_ne!(
        elf_fuel_v1, elf_default,
        "consume_fuel=true must emit fuel metering checks"
    );
    let elf_fuel_v2_warm = compile_wasm_to_x64_so(&wasm_v2, &fuel_inc_opts).unwrap();
    let elf_fuel_v2_cold = compile_wasm_to_x64_so(
        &wasm_v2,
        &X64CompileOptions {
            target: X64Target::StoreCdylib,
            consume_fuel: true,
            ..Default::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);
    assert_eq!(
        elf_fuel_v2_warm, elf_fuel_v2_cold,
        "x64-inc warm build with consume_fuel=true must match cold ELF byte-for-byte"
    );

    // 3. Execute the compiled x64 `StoreCdylib` natively and check fuel decrements & exact traps!
    let dir = std::env::temp_dir().join(format!("wtime-x64-fuel-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let so_path = dir.join("fuel.so");
    let c_path = dir.join("runner.c");
    let bin_path = dir.join("runner");
    std::fs::write(&so_path, &elf_fuel_v1).unwrap();

    let c_src = format!(
        r#"#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
typedef struct {{
    uint32_t version, flags;
    size_t ctx_size;
    const uint8_t *guest_start, *guest_end, *safepoints, *rodata, *metadata;
    size_t metadata_size;
    const void *init;
    const int32_t *defs, *host_tramps, *export_tramps;
}} StoreDesc;
typedef uint32_t (*store_invoke)(void *, const void *, const uint64_t *, uint64_t *);
static _Alignas(16) uint8_t store_state[240];
static void put_u64(void *p, size_t off, uint64_t v) {{ memcpy((uint8_t*)p + off, &v, 8); }}
static int64_t get_i64(void *p, size_t off) {{ int64_t v; memcpy(&v, (uint8_t*)p + off, 8); return v; }}
int main(int argc, char **argv) {{
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) {{ fprintf(stderr, "dlopen: %s\n", dlerror()); return 2; }}
    void (*get)(StoreDesc*) = (void(*)(StoreDesc*))dlsym(dl, "wt_store_get_desc");
    if (!get) return 3;
    StoreDesc desc = {{0}};
    get(&desc);
    void *ctx = calloc(1, desc.ctx_size < 256 ? 256 : desc.ctx_size);
    uint64_t mem_desc[4] = {{0, 0, 0, 0}};
    uint32_t interrupt = 0;
    put_u64(ctx, 24, (uintptr_t)mem_desc);
    put_u64(ctx, 144, (uintptr_t)store_state);
    put_u64(ctx, 216, (uintptr_t)&interrupt);
    store_invoke invoke = (store_invoke)((const uint8_t*)desc.export_tramps + desc.export_tramps[0]);

    // Case 1: sum_loop(100) with ample fuel 10000 -> ok, res=5050, fuel decremented
    put_u64(store_state, {STORE_OFF_FUEL}, (uint64_t)10000);
    uint64_t arg = 100, res = 0;
    uint32_t t1 = invoke(ctx, (const uint8_t*)desc.defs + desc.defs[0], &arg, &res);
    int64_t f1 = get_i64(store_state, {STORE_OFF_FUEL});
    printf("C1 %u %llu %lld\n", t1, (unsigned long long)res, (long long)f1);

    // Case 2: sum_loop(100) with small fuel 25 -> TRAP_OUT_OF_FUEL, fuel intact >= 0
    put_u64(store_state, {STORE_OFF_FUEL}, (uint64_t)25);
    arg = 100; res = 999;
    uint32_t t2 = invoke(ctx, (const uint8_t*)desc.defs + desc.defs[0], &arg, &res);
    int64_t f2 = get_i64(store_state, {STORE_OFF_FUEL});
    printf("C2 %u %lld\n", t2, (long long)f2);

    // Case 3: spin(0) with fuel 50 -> TRAP_OUT_OF_FUEL, fuel == 0
    put_u64(store_state, {STORE_OFF_FUEL}, (uint64_t)50);
    arg = 0; res = 999;
    uint32_t t3 = invoke(ctx, (const uint8_t*)desc.defs + desc.defs[2], &arg, &res);
    int64_t f3 = get_i64(store_state, {STORE_OFF_FUEL});
    printf("C3 %u %lld\n", t3, (long long)f3);

    // Case 4: nested call_sum(100) with fuel 25 -> TRAP_OUT_OF_FUEL propagated
    put_u64(store_state, {STORE_OFF_FUEL}, (uint64_t)25);
    arg = 100; res = 999;
    uint32_t t4 = invoke(ctx, (const uint8_t*)desc.defs + desc.defs[1], &arg, &res);
    int64_t f4 = get_i64(store_state, {STORE_OFF_FUEL});
    printf("C4 %u %lld\n", t4, (long long)f4);

    // Case 5: negative initial fuel (i64::MIN) -> immediate TRAP_OUT_OF_FUEL, i64::MIN intact
    int64_t neg_min = INT64_MIN;
    memcpy((uint8_t*)store_state + {STORE_OFF_FUEL}, &neg_min, 8);
    arg = 1; res = 999;
    uint32_t t5 = invoke(ctx, (const uint8_t*)desc.defs + desc.defs[0], &arg, &res);
    int64_t f5 = get_i64(store_state, {STORE_OFF_FUEL});
    printf("C5 %u %d\n", t5, f5 == INT64_MIN ? 1 : 0);

    free(ctx);
    dlclose(dl);
    return 0;
}}"#
    );
    std::fs::write(&c_path, c_src).unwrap();
    let cc = Command::new("cc")
        .args([
            "-O2",
            c_path.to_str().unwrap(),
            "-ldl",
            "-o",
            bin_path.to_str().unwrap(),
        ])
        .output()
        .expect("cc required for native x64 fuel test");
    assert!(
        cc.status.success(),
        "cc failed: {}",
        String::from_utf8_lossy(&cc.stderr)
    );
    let run = Command::new(&bin_path)
        .arg(&so_path)
        .output()
        .expect("failed to execute native x64 fuel runner");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        run.status.success(),
        "runner failed (status={:?}): stdout={:?} stderr={:?}",
        run.status,
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let out = String::from_utf8_lossy(&run.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 5, "unexpected runner output:\n{out}");

    // C1: ok, 5050, fuel < 10000 and >= 0
    let c1: Vec<&str> = lines[0].split_whitespace().collect();
    assert_eq!(c1[1], "0", "C1 must succeed: {out}");
    assert_eq!(c1[2], "5050", "C1 sum(100) must equal 5050: {out}");
    let f1: i64 = c1[3].parse().unwrap();
    assert!(
        (0..10_000).contains(&f1),
        "C1 fuel must decrement deterministically, got {f1}"
    );

    // C2: TRAP_OUT_OF_FUEL, fuel intact in 0..=25
    let c2: Vec<&str> = lines[1].split_whitespace().collect();
    assert_eq!(c2[1].parse::<u32>().unwrap(), TRAP_OUT_OF_FUEL);
    let f2: i64 = c2[2].parse().unwrap();
    assert!(
        (0..=25).contains(&f2),
        "C2 remaining fuel must be intact (>= 0), got {f2}"
    );

    // C3: spin(0) traps with fuel == 0 intact
    let c3: Vec<&str> = lines[2].split_whitespace().collect();
    assert_eq!(c3[1].parse::<u32>().unwrap(), TRAP_OUT_OF_FUEL);
    assert_eq!(c3[2].parse::<i64>().unwrap(), 0);

    // C4: nested call propagates TRAP_OUT_OF_FUEL cleanly with fuel intact
    let c4: Vec<&str> = lines[3].split_whitespace().collect();
    assert_eq!(c4[1].parse::<u32>().unwrap(), TRAP_OUT_OF_FUEL);
    let f4: i64 = c4[2].parse().unwrap();
    assert!(
        (0..=25).contains(&f4),
        "C4 remaining fuel must be intact (>= 0), got {f4}"
    );

    // C5: i64::MIN traps immediately without signed-subtraction overflow
    let c5: Vec<&str> = lines[4].split_whitespace().collect();
    assert_eq!(c5[1].parse::<u32>().unwrap(), TRAP_OUT_OF_FUEL);
    assert_eq!(c5[2], "1", "C5 must leave i64::MIN intact");
}

#[test]
fn x64_midend_multiblock_gc_pea_sra_and_allocation_sinking() {
    // Module with:
    //   type 0: (struct (field (mut i32)) (field (mut i32)))
    //   type 1: (func (param i32 i32 i32) (result i32))         [diamond_sra]
    //   type 2: (func (param i32 i32 i32) (result (ref null 0))) [partial_escape_sink]
    let mut tsec = Vec::new();
    leb_u32(&mut tsec, 3);
    tsec.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x7f, 1]); // type 0
    tsec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f]); // type 1
    tsec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x63, 0]); // type 2

    // f0 (diamond_sra):
    //   let s = struct.new 0 (a, b);
    //   if cond != 0 { struct.set s.0 = a + 10; } else { struct.set s.0 = b + 20; }
    //   return struct.get s.0 + struct.get s.1;
    let b0 = vec![
        0x20, 1, 0x20, 2, 0xfb, 0x00, 0, 0x21, 3, // local 3 = struct.new 0 (a, b)
        0x20, 0, 0x04, 0x40, // if cond
        0x20, 3, 0x20, 1, 0x41, 10, 0x6a, 0xfb, 0x05, 0, 0,    // s.0 = a + 10
        0x05, // else
        0x20, 3, 0x20, 2, 0x41, 20, 0x6a, 0xfb, 0x05, 0, 0,    // s.0 = b + 20
        0x0b, // end if
        0x20, 3, 0xfb, 0x02, 0, 0, // s.0
        0x20, 3, 0xfb, 0x02, 0, 1,    // s.1
        0x6a, // add
    ];

    // f1 (partial_escape_sink):
    //   let s = struct.new 0 (a, b);
    //   struct.set s.0 = struct.get s.0 + 3;
    //   if cond != 0 { return s; }   // slow escaping branch
    //   return ref.null 0;           // hot non-escaping branch (must allocate ZERO GC objects!)
    let b1 = vec![
        0x20, 1, 0x20, 2, 0xfb, 0x00, 0, 0x21, 3, // s = struct.new 0 (a, b)
        0x20, 3, 0x20, 3, 0xfb, 0x02, 0, 0, 0x41, 3, 0x6a, 0xfb, 0x05, 0, 0, // s.0 += 3
        0x20, 0, 0x04, 0x40, // if cond
        0x20, 3, 0x0f, // return s
        0x0b, // end if
        0xd0, 0, // ref.null 0
    ];

    let wasm = wasm_module(&[
        section(1, &tsec),
        func_sec(&[1, 2]),
        export_sec(&[("diamond_sra", 0, 0), ("partial_escape_sink", 0, 1)]),
        code_sec(&[
            enc_body(&[(1, 0x63), (0, 0)], &[]), // dummy placeholder replaced below
        ]),
    ]);
    let _ = wasm;

    // Encode `(local (ref null 0))` properly (1 local of type `0x63 0x00`):
    let enc_body_gc = |code: &[u8]| -> Vec<u8> {
        let mut b = vec![1, 1, 0x63, 0]; // 1 decl: count=1, (ref null 0)
        b.extend_from_slice(code);
        b.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, b.len() as u32);
        out.extend_from_slice(&b);
        out
    };
    let wasm = wasm_module(&[
        section(1, &tsec),
        func_sec(&[1, 2]),
        export_sec(&[("diamond_sra", 0, 0), ("partial_escape_sink", 0, 1)]),
        code_sec(&[enc_body_gc(&b0), enc_body_gc(&b1)]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = crate::x64::module::admit_x64_module_for_target(
        val.decoded(),
        X64Target::StoreCdylib,
        None,
    )
    .unwrap();
    let mut irs: Vec<IrFunc> = (0..2)
        .map(|i| lower_wasm_to_ir(val.decoded(), &module, i).unwrap())
        .collect();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // f0: Multi-block diamond SRA must completely eliminate all GC alloc/get/set ops!
    let f0_gc_ops: usize = irs[0]
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| {
            matches!(
                i.op,
                Op::StructNew { .. }
                    | Op::StructNewDefault(_)
                    | Op::StructGet { .. }
                    | Op::StructSet { .. }
            )
        })
        .count();
    assert_eq!(
        f0_gc_ops, 0,
        "multi-block diamond SRA must eliminate StructNew/StructGet/StructSet"
    );

    // f1: Allocation sinking must remove StructNew from bb0 (entry) and sink it strictly into the
    // escaping successor block so the hot path executes ZERO GC allocation!
    let bb0_allocs = irs[1].blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i.op, Op::StructNew { .. } | Op::StructNewDefault(_)))
        .count();
    let non_entry_allocs: usize = irs[1]
        .blocks
        .iter()
        .skip(1)
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, Op::StructNew { .. } | Op::StructNewDefault(_)))
        .count();
    assert_eq!(
        bb0_allocs, 0,
        "allocation sinking must move StructNew out of entry block bb0"
    );
    assert_eq!(
        non_entry_allocs, 1,
        "allocation sinking must place exactly one StructNew in the escaping branch"
    );
}

#[test]
fn x64_midend_general_integer_slp_i32x4_and_i64x2_ir_reduction() {
    // f0 (i32x4 in-place): for k in 0..4: mem[p + 4*k] = (mem[p + 4*k] + mem[q + 4*k]) ^ 0x55
    let mut b0 = Vec::new();
    for k in 0..4u32 {
        let off = k * 4;
        b0.extend_from_slice(&[0x20, 0]); // dst addr p
        b0.extend_from_slice(&[0x20, 0, 0x28, 2]);
        leb_u32(&mut b0, off); // i32.load p+off
        b0.extend_from_slice(&[0x20, 1, 0x28, 2]);
        leb_u32(&mut b0, off); // i32.load q+off
        b0.push(0x6a); // i32.add
        b0.extend_from_slice(&[0x41]);
        leb_i32(&mut b0, 0x55);
        b0.push(0x73); // i32.xor
        b0.extend_from_slice(&[0x36, 2]);
        leb_u32(&mut b0, off); // i32.store p+off
    }

    // f1 (i64x2 in-place): for k in 0..2: mem[p + 8*k] = (mem[p + 8*k] - mem[q + 8*k]) << 3
    let mut b1 = Vec::new();
    for k in 0..2u32 {
        let off = k * 8;
        b1.extend_from_slice(&[0x20, 0]); // dst addr p
        b1.extend_from_slice(&[0x20, 0, 0x29, 3]);
        leb_u32(&mut b1, off); // i64.load p+off
        b1.extend_from_slice(&[0x20, 1, 0x29, 3]);
        leb_u32(&mut b1, off); // i64.load q+off
        b1.push(0x7d); // i64.sub
        b1.extend_from_slice(&[0x42, 3, 0x86]); // i64.shl 3
        b1.extend_from_slice(&[0x37, 3]);
        leb_u32(&mut b1, off); // i64.store p+off
    }

    // Put loads BEFORE stores so arbitrary distinct pointers `p` and `q` have zero load-store
    // aliasing between lanes!
    let mut b0_non_interleaved = Vec::new();
    for k in 0..4u32 {
        let off = k * 4;
        b0_non_interleaved.extend_from_slice(&[0x20, 0, 0x28, 2]);
        leb_u32(&mut b0_non_interleaved, off);
        b0_non_interleaved.extend_from_slice(&[0x20, 1, 0x28, 2]);
        leb_u32(&mut b0_non_interleaved, off);
        b0_non_interleaved.push(0x6a);
        b0_non_interleaved.push(0x41);
        leb_i32(&mut b0_non_interleaved, 0x55);
        b0_non_interleaved.push(0x73);
        b0_non_interleaved.extend_from_slice(&[0x21, (2 + k) as u8]);
    }
    for k in 0..4u32 {
        let off = k * 4;
        b0_non_interleaved.extend_from_slice(&[0x20, 0, 0x20, (2 + k) as u8, 0x36, 2]);
        leb_u32(&mut b0_non_interleaved, off);
    }

    let mut b1_non_interleaved = Vec::new();
    for k in 0..2u32 {
        let off = k * 8;
        b1_non_interleaved.extend_from_slice(&[0x20, 0, 0x29, 3]);
        leb_u32(&mut b1_non_interleaved, off);
        b1_non_interleaved.extend_from_slice(&[0x20, 1, 0x29, 3]);
        leb_u32(&mut b1_non_interleaved, off);
        b1_non_interleaved.push(0x7d);
        b1_non_interleaved.extend_from_slice(&[0x42, 3, 0x86]);
        b1_non_interleaved.extend_from_slice(&[0x21, (2 + k) as u8]);
    }
    // Repeat the i64 pack at the same offsets, with the high lane first in
    // both groups. The second pack must skip the already claimed high lane.
    let mut repeated = b1_non_interleaved.clone();
    for (body, order) in [(&mut b1_non_interleaved, [0, 1]), (&mut repeated, [1, 0])] {
        for k in order {
            body.extend_from_slice(&[0x20, 0, 0x20, 2 + k, 0x37, 3, 8 * k]);
        }
    }
    // Copy q to p so load forwarding cannot turn the first pack into a multi-use tree.
    let group_len = repeated.len();
    repeated.extend_from_slice(&[0x20, 0, 0x20, 1, 0x41, 16, 0xfc, 10, 0, 0]);
    repeated.extend_from_within(..group_len);

    let _ = (b0, b1);
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f, 0x7f], &[])]),
        func_sec(&[0, 0, 0]),
        section(5, &[1, 0, 1]), // memory min=1
        export_sec(&[("slp_i32x4", 0, 0), ("slp_i64x2", 0, 1)]),
        code_sec(&[
            enc_body(&[(4, 0x7f)], &b0_non_interleaved),
            enc_body(&[(2, 0x7e)], &b1_non_interleaved),
            enc_body(&[(2, 0x7e)], &repeated),
        ]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    let module = admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<IrFunc> = (0..3)
        .map(|i| lower_wasm_to_ir(val.decoded(), &module, i).unwrap())
        .collect();
    let before_ops: Vec<usize> = irs
        .iter()
        .map(|ir| ir.blocks.iter().map(|b| b.insts.len()).sum())
        .collect();
    let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
        verify_ir(ir, &module).unwrap();
    }

    // f0 (`i32x4`): must emit 2× Load(V128), V128Bin(0xfdae add), V128Bin(0xfd51 xor), Store(V128)!
    let f0_v128_loads = irs[0].blocks[0]
        .insts
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                Op::Load {
                    kind: LoadKind::V128,
                    ..
                }
            )
        })
        .count();
    let f0_v128_stores = irs[0].blocks[0]
        .insts
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                Op::Store {
                    kind: StoreKind::V128,
                    ..
                }
            )
        })
        .count();
    let f0_v128_bins = irs[0].blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i.op, Op::V128Bin { .. }))
        .count();
    assert_eq!(
        f0_v128_loads, 2,
        "i32x4 SLP must pack both 4-lane i32 loads"
    );
    assert_eq!(
        f0_v128_stores, 1,
        "i32x4 SLP must pack in-place 4-lane i32 store"
    );
    assert_eq!(f0_v128_bins, 2, "i32x4 SLP must emit i32x4.add + v128.xor");
    assert!(
        irs[0].blocks[0].insts.len() < before_ops[0],
        "i32x4 SLP must strictly reduce IR instruction count ({} -> {})",
        before_ops[0],
        irs[0].blocks[0].insts.len()
    );

    // f1 (`i64x2`): must emit 2× Load(V128), V128Bin(0xfdd1 sub), V128Shift(0xfdcb shl), Store(V128)!
    let f1_v128_loads = irs[1].blocks[0]
        .insts
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                Op::Load {
                    kind: LoadKind::V128,
                    ..
                }
            )
        })
        .count();
    let f1_v128_stores = irs[1].blocks[0]
        .insts
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                Op::Store {
                    kind: StoreKind::V128,
                    ..
                }
            )
        })
        .count();
    let f1_v128_shifts = irs[1].blocks[0]
        .insts
        .iter()
        .filter(|i| matches!(i.op, Op::V128Shift { op: 0xfdcb, .. }))
        .count();
    assert_eq!(
        f1_v128_loads, 2,
        "i64x2 SLP must pack both 2-lane i64 loads"
    );
    assert_eq!(
        f1_v128_stores, 1,
        "i64x2 SLP must pack in-place 2-lane i64 store"
    );
    assert_eq!(f1_v128_shifts, 1, "i64x2 SLP must emit i64x2.shl");
    let packed = irs[2].blocks[0]
        .insts
        .iter()
        .filter(|i| {
            matches!(
                i.op,
                Op::Store {
                    kind: StoreKind::V128,
                    ..
                }
            )
        })
        .count();
    assert_eq!(packed, 2, "both reordered i64x2 groups must be packed");
}

#[test]
fn x64_midend_loop_list_scheduler_hoists_loads_and_preserves_trap_order() {
    // Construct an inner loop block directly with:
    //   0: t0 = f64.add acc, c1   (pure, independent of load)
    //   1: t1 = f64.mul t0, c2    (pure, independent of load)
    //   2: v  = f64.load [ptr + 0] (checked: true, latency 5!)
    //   3: t2 = f64.mul v, c2     (depends on v)
    //   4: t3 = f64.add t1, t2    (depends on t1, t2)
    //   5: ptr2 = i32.add ptr, 8  (pure)
    // The list scheduler MUST hoist `v = f64.load` ahead of `t0`/`t1` to hide load-use latency!
    let mut ir = IrFunc {
        func_index: 0,
        memory64: false,
        uses_gc: false,
        context_switching_funcs: None,
        params: vec![Val(0), Val(1)], // (ptr: i32, limit: i32)
        result_tys: vec![Ty::F64],
        val_tys: vec![
            Ty::I32, // 0: ptr param
            Ty::I32, // 1: limit param
            Ty::F64, // 2: init acc
            Ty::F64, // 3: c1
            Ty::F64, // 4: c2
            Ty::I32, // 5: bb1 param ptr
            Ty::F64, // 6: bb1 param acc
            Ty::F64, // 7: t0
            Ty::F64, // 8: t1
            Ty::F64, // 9: v (load)
            Ty::F64, // 10: t2
            Ty::F64, // 11: t3
            Ty::I32, // 12: ptr2
        ],
        val_ref_kinds: Vec::new(),
        blocks: vec![
            Block {
                params: Vec::new(),
                insts: vec![
                    Inst {
                        res: Some(Val(2)),
                        op: Op::ConstF64(1.0f64.to_bits()),
                    },
                    Inst {
                        res: Some(Val(3)),
                        op: Op::ConstF64(2.5f64.to_bits()),
                    },
                    Inst {
                        res: Some(Val(4)),
                        op: Op::ConstF64(1.25f64.to_bits()),
                    },
                ],
                term: Term::Jump {
                    target: BlockId(1),
                    args: ValRange { start: 0, len: 2 },
                },
                is_loop_header: false,
                preds: 0,
            },
            Block {
                params: vec![Val(5), Val(6)],
                insts: vec![
                    Inst {
                        res: Some(Val(7)),
                        op: Op::F64Bin(crate::x64::ir::FloatBinOp::Add, Val(6), Val(3)),
                    },
                    Inst {
                        res: Some(Val(8)),
                        op: Op::F64Bin(crate::x64::ir::FloatBinOp::Mul, Val(7), Val(4)),
                    },
                    Inst {
                        res: Some(Val(9)),
                        op: Op::Load {
                            kind: LoadKind::F64,
                            addr: Val(5),
                            offset: 0,
                            checked: true,
                        },
                    },
                    Inst {
                        res: Some(Val(10)),
                        op: Op::F64Bin(crate::x64::ir::FloatBinOp::Mul, Val(9), Val(4)),
                    },
                    Inst {
                        res: Some(Val(11)),
                        op: Op::F64Bin(crate::x64::ir::FloatBinOp::Add, Val(8), Val(10)),
                    },
                    Inst {
                        res: Some(Val(12)),
                        op: Op::I32BinImm(IntBinOp::Add, Val(5), 8),
                    },
                ],
                term: Term::CmpBranch {
                    kind: crate::x64::ir::CmpBranchKind::I32(crate::x64::ir::CmpOp::LtU),
                    a: Val(12),
                    b: Val(1),
                    then_bb: BlockId(1),
                    then_args: ValRange { start: 2, len: 2 },
                    else_bb: BlockId(2),
                    else_args: ValRange { start: 4, len: 1 },
                },
                is_loop_header: true,
                preds: 2,
            },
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
        val_pool: vec![Val(0), Val(2), Val(12), Val(11), Val(11)],
        v128_consts: Vec::new(),
        br_tables: Vec::new(),
        cont_handlers: Vec::new(),
        wide_chains: Vec::new(),
        outer_simd_loops: Vec::new(),
        needs_stack_check: false,
        elided_callee_stack_bytes: 0,
        early_pruned: 0,
    };
    let dom = opt::CfgDom::compute_with_budget(&ir, None).unwrap();
    let changed = opt::schedule_loop_block_list_for_test(&mut ir, &dom);
    assert!(
        changed,
        "list scheduler must reorder latency-stalled loop body"
    );
    let load_pos = ir.blocks[1]
        .insts
        .iter()
        .position(|i| matches!(i.op, Op::Load { .. }))
        .unwrap();
    assert!(
        load_pos < 2,
        "list scheduler must hoist load ahead of independent FP ops (got pos {load_pos})"
    );

    // Trap-order preservation test: an unchecked load after a trapping `i32.div_s` MUST NOT
    // hoist above the `i32.div_s`!
    let mut trap_ir = ir.clone();
    trap_ir.blocks[1].insts = vec![
        Inst {
            res: Some(Val(12)),
            op: Op::I32Bin(IntBinOp::DivS, Val(5), Val(1)),
        },
        Inst {
            res: Some(Val(7)),
            op: Op::F64Bin(crate::x64::ir::FloatBinOp::Add, Val(6), Val(3)),
        },
        Inst {
            res: Some(Val(8)),
            op: Op::F64Bin(crate::x64::ir::FloatBinOp::Mul, Val(7), Val(4)),
        },
        Inst {
            res: Some(Val(9)),
            op: Op::Load {
                kind: LoadKind::F64,
                addr: Val(5),
                offset: 0,
                checked: false,
            },
        },
        Inst {
            res: Some(Val(10)),
            op: Op::F64Bin(crate::x64::ir::FloatBinOp::Mul, Val(9), Val(4)),
        },
        Inst {
            res: Some(Val(11)),
            op: Op::F64Bin(crate::x64::ir::FloatBinOp::Add, Val(8), Val(10)),
        },
    ];
    let _ = opt::schedule_loop_block_list_for_test(&mut trap_ir, &dom);
    let div_pos = trap_ir.blocks[1]
        .insts
        .iter()
        .position(|i| matches!(i.op, Op::I32Bin(IntBinOp::DivS, ..)))
        .unwrap();
    let unchecked_ld_pos = trap_ir.blocks[1]
        .insts
        .iter()
        .position(|i| matches!(i.op, Op::Load { checked: false, .. }))
        .unwrap();
    assert!(
        div_pos < unchecked_ld_pos,
        "list scheduler must NEVER reorder unchecked load ahead of trapping DivS (div={div_pos}, load={unchecked_ld_pos})"
    );
}

#[test]
fn x64_resident_session_256fn_cold_vs_warm_1fn_in_ram_parity() {
    const N_FUNCS: usize = 256;
    let build_module = |edit_idx: usize, edit_delta: i32| -> Vec<u8> {
        let mut func_types = Vec::with_capacity(N_FUNCS);
        let mut bodies = Vec::with_capacity(N_FUNCS);
        let mut exports = Vec::new();
        for i in 0..N_FUNCS {
            func_types.push(0u32);
            let k = if i == edit_idx {
                edit_delta
            } else {
                (i as i32) * 3 + 7
            };
            // Non-trivial body with a small loop + arithmetic so compilation does real work.
            let mut body = Vec::new();
            body.extend_from_slice(&[0x41, 0, 0x21, 1]); // acc = 0
            body.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
            body.extend_from_slice(&[0x20, 0, 0x41, 0, 0x4c, 0x0d, 1]);
            body.extend_from_slice(&[0x20, 1, 0x20, 0, 0x6a, 0x41]);
            leb_i32(&mut body, k);
            body.extend_from_slice(&[0x73, 0x21, 1]); // acc = (acc + n) ^ k
            body.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0, 0x0b, 0x0b]);
            body.extend_from_slice(&[0x20, 1]);
            bodies.push(enc_body(&[(1, 0x7f)], &body));
        }
        exports.push(("f0", 0u8, 0u32));
        exports.push(("f127", 0u8, 127u32));
        exports.push(("f255", 0u8, 255u32));
        wasm_module(&[
            type_sec(&[(&[0x7f], &[0x7f])]),
            func_sec(&func_types),
            export_sec(&exports),
            code_sec(&bodies),
        ])
    };

    let wasm_v1 = build_module(127, 127 * 3 + 7);
    let wasm_v2 = build_module(127, 0x12345);
    let opts = X64CompileOptions {
        target: X64Target::Cdylib,
        inc_cache_dir: None, // STRICTLY in-RAM: zero disk cache dir!
        cache_key_salt: None,
        ..Default::default()
    };

    let session = WtimeAotSession::new();
    let t_cold = Instant::now();
    let cold_v1 = session.compile_x64(&wasm_v1, &opts).unwrap();
    let d_cold = t_cold.elapsed();
    assert_eq!(session.last_reused_funcs(), 0);
    assert!(!cold_v1.is_empty());

    let t_warm = Instant::now();
    let warm_v2 = session.compile_x64(&wasm_v2, &opts).unwrap();
    let d_warm = t_warm.elapsed();
    assert_eq!(
        session.last_reused_funcs(),
        N_FUNCS - 1,
        "1-fn edit in WtimeAotSession must reuse 255/256 functions in RAM"
    );

    let fresh_cold_v2 = compile_wasm_to_x64_so(&wasm_v2, &opts).unwrap();
    assert_eq!(
        warm_v2, fresh_cold_v2,
        "WtimeAotSession in-RAM warm 1-fn rebuild must match fresh cold ELF byte-for-byte"
    );

    // 0-fn edit (identical module) must reuse 256/256 functions!
    let warm_v2_repeat = session.compile_x64(&wasm_v2, &opts).unwrap();
    assert_eq!(session.last_reused_funcs(), N_FUNCS);
    assert_eq!(warm_v2_repeat, fresh_cold_v2);

    eprintln!(
        "WtimeAotSession 256-fn: cold={:.2}ms warm_1fn={:.2}ms speedup={:.2}x (reused=255/256, 100% ELF parity)",
        d_cold.as_secs_f64() * 1000.0,
        d_warm.as_secs_f64() * 1000.0,
        d_cold.as_secs_f64() / d_warm.as_secs_f64().max(1e-6),
    );
}

#[test]
fn x64_midend_loop_gc_sroa_dead_alloc_reftest_refeq_and_call_ref_devirt() {
    // Types:
    //   0: (struct (field (mut i32)) (field (mut i8)))
    //   1: (func (param i32 i32) (result i32))
    //   2: (struct (field (ref 1)) (field i32))
    //   3: (func (param i32 (ref null 0)) (result i32))
    //   4: (func (param i32) (result i32))
    let mut tsec = Vec::new();
    leb_u32(&mut tsec, 5);
    tsec.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x78, 1]); // type 0
    tsec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // type 1
    tsec.extend_from_slice(&[0x5f, 2, 0x64, 1, 0, 0x7f, 0]); // type 2
    tsec.extend_from_slice(&[0x60, 2, 0x7f, 0x63, 0, 1, 0x7f]); // type 3
    tsec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 4

    // Table 0: 2 funcref initialized with [f0, f1] (also makes f0, f1 valid for ref.func).
    let tbl_sec = section(4, &[1, 0x70, 0x00, 2]);
    let elem_sec = section(9, &[1, 0x00, 0x41, 0, 0x0b, 2, 0, 1]);

    // f0: (a, b) -> a + b
    let b0 = enc_body(&[], &[0x20, 0, 0x20, 1, 0x6a]);
    // f1: (a, b) -> a * b + 3
    let b1 = enc_body(&[], &[0x20, 0, 0x20, 1, 0x6c, 0x41, 3, 0x6a]);

    // f2 (loop_struct_sroa):
    //   locals: (local 2: (ref null 0)) (local 3: i32)
    //   s = struct.new 0 (0, 0);
    //   i = 0; loop { s.0 += i; s.1 += 7; i += 1; br_if 0 (i < n); }
    //   return s.0 + struct.get_s 0 1 s + ref.test (ref 0) s + ref.eq(s, s) - ref.eq(s, param1)
    let mut b2_raw = vec![2, 1, 0x63, 0, 1, 0x7f];
    b2_raw.extend_from_slice(&[
        0x41, 0, 0x41, 0, 0xfb, 0x00, 0, 0x21, 2, // s = struct.new 0 (0, 0)
        0x41, 0, 0x21, 3, // i = 0
        0x03, 0x40, // loop
        0x20, 2, 0x20, 2, 0xfb, 0x02, 0, 0, 0x20, 3, 0x6a, 0xfb, 0x05, 0, 0, // s.0 += i
        0x20, 2, 0x20, 2, 0xfb, 0x03, 0, 1, 0x41, 7, 0x6a, 0xfb, 0x05, 0, 1, // s.1 += 7
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x20, 0, 0x48, 0x0d, 0,    // br_if 0 (++i <s n)
        0x0b, // end loop
        0x20, 2, 0xfb, 0x02, 0, 0, // s.0
        0x20, 2, 0xfb, 0x03, 0, 1,    // struct.get_s s.1
        0x6a, // +
        0x20, 2, 0xfb, 0x14, 0,    // ref.test (ref 0) s
        0x6a, // +
        0x20, 2, 0x20, 2, 0xd3, // ref.eq(s, s)
        0x6a, // +
        0x20, 2, 0x20, 1, 0xd3, // ref.eq(s, param1)
        0x6b, // -
        0x0b,
    ]);
    let mut b2 = Vec::new();
    leb_u32(&mut b2, b2_raw.len() as u32);
    b2.extend_from_slice(&b2_raw);

    // f3 (dead_write_only_alloc): s = struct.new_default 0; s.0 = p0 + 9; return p0 + 1
    let mut b3_raw = vec![1, 1, 0x63, 0];
    b3_raw.extend_from_slice(&[
        0xfb, 0x01, 0, 0x21, 1, // s = struct.new_default 0
        0x20, 1, 0x20, 0, 0x41, 9, 0x6a, 0xfb, 0x05, 0, 0, // s.0 = p0 + 9
        0x20, 0, 0x41, 1, 0x6a, // return p0 + 1
        0x0b,
    ]);
    let mut b3 = Vec::new();
    leb_u32(&mut b3, b3_raw.len() as u32);
    b3.extend_from_slice(&b3_raw);

    // f4 (closure_call_ref_loop):
    //   c = struct.new 2 (ref.func 0, 5)
    //   acc = 0; i = 0; loop { acc = call_ref 1 (acc, c.1 + i, c.0); i += 1; br_if 0 (i < n); }
    let mut b4_raw = vec![2, 1, 0x63, 2, 2, 0x7f]; // local 1: (ref null 2), local 2: acc, local 3: i
    b4_raw.extend_from_slice(&[
        0xd2, 0, 0x41, 5, 0xfb, 0x00, 2, 0x21, 1, // c = struct.new 2 (ref.func 0, 5)
        0x03, 0x40, // loop
        0x20, 2, // acc
        0x20, 1, 0xfb, 0x02, 2, 1, 0x20, 3, 0x6a, // c.1 + i
        0x20, 1, 0xfb, 0x02, 2, 0, // c.0 (ref 1)
        0x14, 1, // call_ref 1
        0x21, 2, // acc = ...
        0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x20, 0, 0x48, 0x0d, 0, // br_if 0 (++i <s n)
        0x0b, 0x20, 2, 0x0b,
    ]);
    let mut b4 = Vec::new();
    leb_u32(&mut b4, b4_raw.len() as u32);
    b4.extend_from_slice(&b4_raw);

    // f5 (const_call_indirect): call_indirect type 1 table 0 (p0, 7, idx=1)
    let b5 = enc_body(&[], &[0x20, 0, 0x41, 7, 0x41, 1, 0x11, 1, 0]);

    // f6 (return_call_ref_devirt): return_call_ref 1 (p0, p1, ref.func 1)
    let b6 = enc_body(&[], &[0x20, 0, 0x20, 1, 0xd2, 1, 0x15, 1]);

    let wasm = wasm_module(&[
        section(1, &tsec),
        func_sec(&[1, 1, 3, 4, 4, 4, 1]),
        tbl_sec,
        export_sec(&[
            ("loop_struct_sroa", 0, 2),
            ("dead_write_only", 0, 3),
            ("closure_call_ref_loop", 0, 4),
            ("const_call_indirect", 0, 5),
            ("return_call_ref_devirt", 0, 6),
        ]),
        elem_sec,
        code_sec(&[b0, b1, b2, b3, b4, b5, b6]),
    ]);

    let val =
        wtime_validate::validate(&wasm, &x64_validate_features(), &x64_validate_limits()).unwrap();
    for target in [X64Target::Cdylib, X64Target::StoreCdylib] {
        let module =
            crate::x64::module::admit_x64_module_for_target(val.decoded(), target, None).unwrap();
        let mut irs: Vec<IrFunc> = (0..7)
            .map(|i| {
                let mut ir = lower_wasm_to_ir(val.decoded(), &module, i).unwrap();
                opt::prune_early_block_params(&mut ir, None).unwrap();
                let _ =
                    opt::devirtualize_static_single_target_indirect_calls_in_func(&mut ir, &module)
                        .unwrap();
                ir
            })
            .collect();
        opt::inline_small_helpers(&mut irs, &module, None).unwrap();
        let effects = opt::compute_module_effects(&irs, &module, None).unwrap();
        for ir in &mut irs {
            opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
            verify_ir(ir, &module).unwrap();
        }

        // f2: cyclic loop-carried GC SROA + RefTest/RefEq folding must eliminate every GC op!
        let f2_gc_ops: usize = irs[2]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| {
                matches!(
                    i.op,
                    Op::StructNew { .. }
                        | Op::StructNewDefault(_)
                        | Op::StructGet { .. }
                        | Op::StructSet { .. }
                        | Op::RefTest { .. }
                        | Op::RefEq(_, _)
                )
            })
            .count();
        assert_eq!(
            f2_gc_ops, 0,
            "{target:?}: loop GC SROA must eliminate StructNew/Get/Set/RefTest/RefEq"
        );

        // f3: dead/write-only GC allocation must be completely eliminated!
        let f3_gc_ops: usize = irs[3]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| {
                matches!(
                    i.op,
                    Op::StructNew { .. } | Op::StructNewDefault(_) | Op::StructSet { .. }
                )
            })
            .count();
        assert_eq!(
            f3_gc_ops, 0,
            "{target:?}: dead write-only GC allocation must be eliminated"
        );

        // f4: closure struct + call_ref must be completely devirtualized and scalar-replaced!
        let f4_bad: usize = irs[4]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| {
                matches!(
                    i.op,
                    Op::StructNew { .. } | Op::StructGet { .. } | Op::CallIndirect { .. }
                )
            })
            .count();
        assert_eq!(
            f4_bad, 0,
            "{target:?}: closure StructNew + call_ref must eliminate StructNew/StructGet/CallIndirect"
        );

        // f5: constant-index call_indirect on static table must devirtualize directly!
        let f5_indirect: usize = irs[5]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| matches!(i.op, Op::CallIndirect { .. }))
            .count();
        assert_eq!(
            f5_indirect, 0,
            "{target:?}: constant-index call_indirect must devirtualize without CallIndirect"
        );

        // f6: return_call_ref of ref.func must eliminate ReturnCallIndirect!
        let f6_indirect_tail: usize = irs[6]
            .blocks
            .iter()
            .filter(|b| matches!(b.term, crate::x64::ir::Term::ReturnCallIndirect { .. }))
            .count();
        assert_eq!(
            f6_indirect_tail, 0,
            "{target:?}: return_call_ref(ref.func) must eliminate ReturnCallIndirect"
        );
    }
}

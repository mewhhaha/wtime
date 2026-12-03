use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::abi::c_escape_str;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use super::elf64_has_x86_shstk_property;
use super::sources::generate_c_sources;
use super::{
    COpt, build_c_cdylib, build_c_cdylib_with_info, cc_target_fingerprint_with_deadline,
    detect_cc_with_deadline, find_in_path, generate_c, verify_cc_unchanged,
};

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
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

fn leb_i32(out: &mut Vec<u8>, mut v: i32) {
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

fn section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

/// Builds a Wasm module testing:
/// - `fma_off`: `(1.0000001f * 1.0000001f) - 1.0000002f` (FMA vs IEEE separate rounding!)
/// - `mat_slot`: selective `materialize` regression (pending slot 0 reads `sv_i32_1` while `local.set` materializes slot 1)
/// - `cstore_ok` / `cstore_oob`: coalesced constant 32-bit store run (12 words) + exact partial-OOB trap prefix
/// - `vstore_load`: coalesced variable store run (6 words) + coalesced load run (6 words)
/// - `ci_sum`: 5-target `call_indirect` static table returning `Pair32` (`(i32, i32)`)
/// - `outlined_big`: > 3,000-insn function with non-zero baseline stack height + outer `br` + `return`
fn sample_c_backend_wasm() -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    // Types:
    // t0: () -> (i32)
    // t1: (i32) -> (i32)
    // t2: (i32) -> (i32, i32)
    wasm.extend(section(
        1,
        &[
            3, 0x60, 0, 1, 0x7f, // t0
            0x60, 1, 0x7f, 1, 0x7f, // t1
            0x60, 1, 0x7f, 2, 0x7f, 0x7f, // t2
        ],
    ));
    // Functions:
    // f0: fma_off (t0)
    // f1: mat_slot (t1)
    // f2: cstore_run (t1: base -> sum or OOB trap)
    // f3: vstore_load (t1: base -> sum)
    // f4: ci_sum (t1: idx -> a+b)
    // f5..f9: indirect targets (t2)
    // f10: outlined_big (t1: mode -> result)
    // f11: recurse (t1: depth -> depth, tests real calling-thread stack exhaustion trap)
    // f12: big_frame (t0: 20,000 i64 locals = 160 KiB frame, tests pre-prologue stub on 128 KiB pthread)
    // f13: byte_signs (t1: address -> i8x16.bitmask)
    // f14: byte_pair_signs (t1: address -> consecutive i8x16.bitmask words)
    wasm.extend(section(
        3,
        &[18, 0, 1, 1, 1, 1, 2, 2, 2, 2, 2, 1, 1, 0, 1, 1, 1, 0, 1],
    ));
    // Table 0: funcref min=8 max=8
    wasm.extend(section(4, &[1, 0x70, 0x01, 8, 8]));
    // Memory 0: one initial page with two more pages reserved for growth.
    // Memory 1 is the read-only, empty host binding used by the trap regression.
    wasm.extend(section(5, &[2, 0x01, 1, 3, 0x01, 0, 1]));
    // Global 0: mut i32 = 0
    wasm.extend(section(6, &[1, 0x7f, 1, 0x41, 0, 0x0b]));
    // Exports (including tricky control+hex and trigraph names to verify C99 octal escaping)
    let exports = [
        ("fma_off", 0u32),
        ("\x01a", 0),
        ("mat_slot", 1),
        ("a??=b", 1),
        ("cstore_run", 2),
        ("vstore_load", 3),
        ("ci_sum", 4),
        ("outlined_big", 10),
        ("recurse", 11),
        ("big_frame", 12),
        ("byte_signs", 13),
        ("byte_pair_signs", 14),
        ("global_before_view_load", 15),
        ("read_global", 16),
        ("host_byte_cutoff", 17),
    ];
    let mut exp = vec![exports.len() as u8 + 1];
    for (name, idx) in exports {
        push_str(&mut exp, name);
        exp.push(0x00);
        leb_u32(&mut exp, idx);
    }
    push_str(&mut exp, "squid:host_ro");
    exp.extend_from_slice(&[0x02, 1]);
    wasm.extend(section(7, &exp));
    // Elements: table 0 at offset 1 -> [f5, f6, f7, f8, f9]
    wasm.extend(section(9, &[1, 0x00, 0x41, 1, 0x0b, 5, 5, 6, 7, 8, 9]));

    // f0: fma_off -> reinterpret(f32_from_bits(0x3f800001) * f32_from_bits(0x3f800001) + (-f32_from_bits(0x3f800002)))
    // Separate mul+add: 0x3f800001 * 0x3f800001 rounds to 0x3f800002, minus 0x3f800002 = 0.0 (0x00000000).
    // With FMA3 fusion, exact product is 1 + 2^-22 + 2^-46, minus (1 + 2^-22) = 2^-46 != 0!
    let mut f0 = vec![0u8]; // 0 locals
    f0.push(0x43);
    f0.extend_from_slice(&0x3f80_0001u32.to_le_bytes());
    f0.push(0x43);
    f0.extend_from_slice(&0x3f80_0001u32.to_le_bytes());
    f0.push(0x94); // f32.mul
    f0.push(0x43);
    f0.extend_from_slice(&0xbf80_0002u32.to_le_bytes());
    f0.push(0x92); // f32.add
    f0.push(0xbc); // i32.reinterpret_f32
    f0.push(0x0b);

    // f1: mat_slot(p0) -> exercises selective materialize when slot 0 references sv_i32_1
    // and slot 1 is a pending local read materialized by `local.set`.
    // Store 100 at [0] and 200 at [4]; load [0] (sv_i32_0), load [4] (sv_i32_1), i32.add -> slot 0 pending `(sv_i32_0 + sv_i32_1)`;
    // local.get 0 -> slot 1 pending `l0`; i32.const 7; local.set 0 (must materialize slot 0 BEFORE slot 1 overwrites sv_i32_1!);
    // i32.add -> returns (100 + 200) + p0.
    let f1: Vec<u8> = vec![
        0, // 0 extra locals
        0x41, 0, 0x41, 0xe4, 0x00, 0x36, 2, 0, // [0] = 100
        0x41, 4, 0x41, 0xc8, 0x01, 0x36, 2, 0, // [4] = 200
        0x41, 0, 0x28, 2, 0, // load [0] -> sv_i32_0 = 100
        0x41, 4, 0x28, 2, 0,    // load [4] -> sv_i32_1 = 200
        0x6a, // slot 0 = pending (sv_i32_0 + sv_i32_1)
        0x20, 0, // slot 1 = pending l0
        0x41, 7, 0x21,
        0,    // l0 = 7 (materializes slot 1 -> sv_i32_1 = old l0; must save slot 0 first!)
        0x6a, // slot 0 + slot 1 = 300 + old l0
        0x0b,
    ];

    // f2: cstore_run(base) -> 12 consecutive constant stores at base + 0..48, returns load(base+44).
    let mut f2 = vec![0u8];
    for k in 0..12u32 {
        f2.extend_from_slice(&[0x20, 0]);
        f2.push(0x41);
        leb_i32(&mut f2, (k as i32 + 1) * 10);
        f2.extend_from_slice(&[0x36, 2]);
        leb_u32(&mut f2, k * 4);
    }
    f2.extend_from_slice(&[0x20, 0, 0x28, 2, 44, 0x0b]);

    // f3: vstore_load(base) -> 6 variable/const stores then 6 loads into locals, returns sum.
    let mut f3 = vec![1u8, 6, 0x7f]; // 6 extra i32 locals (l1..l6)
    // Initialize l1 = 11, l2 = 22
    f3.extend_from_slice(&[0x41, 11, 0x21, 1, 0x41, 22, 0x21, 2]);
    for k in 0..6u32 {
        f3.extend_from_slice(&[0x20, 0]);
        if k % 2 == 0 {
            f3.extend_from_slice(&[0x20, 1]); // l1 (11)
        } else {
            f3.push(0x41);
            leb_i32(&mut f3, (k as i32) * 3); // 3, 9, 15
        }
        f3.extend_from_slice(&[0x36, 2]);
        leb_u32(&mut f3, k * 4);
    }
    for k in 0..6u32 {
        f3.extend_from_slice(&[0x20, 0, 0x28, 2]);
        leb_u32(&mut f3, k * 4);
        f3.extend_from_slice(&[0x21, (k + 1) as u8]);
    }
    f3.extend_from_slice(&[
        0x20, 1, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a, 0x20, 6, 0x6a, 0x0b,
    ]);

    // f4: ci_sum(idx) -> call_indirect t2 (10, idx) -> a + b
    let f4 = vec![0u8, 0x41, 10, 0x20, 0, 0x11, 2, 0, 0x6a, 0x0b];

    // f5..f9: target k -> (p0 + k, p0 * k)
    let mk_target = |k: i32| -> Vec<u8> {
        let mut b = vec![0u8, 0x20, 0, 0x41];
        leb_i32(&mut b, k);
        b.extend_from_slice(&[0x6a, 0x20, 0, 0x41]);
        leb_i32(&mut b, k);
        b.extend_from_slice(&[0x6c, 0x0b]);
        b
    };

    // f10: outlined_big(mode) -> > 3,000 insns, pushes base value 1000 on operand stack
    // at the start (testing non-zero baseline stack height!), runs 700 blocks updating
    // shared local l1, tests early outer `br` when mode==1 and early `return` when mode==2.
    let mut f10 = vec![1u8, 2, 0x7f]; // l1, l2
    f10.push(0x41);
    leb_i32(&mut f10, 1000); // stays on stack slot 0 across outlined chunks!
    f10.extend_from_slice(&[0x02, 0x40]); // outer block $exit
    for step in 0..750u32 {
        // l1 = l1 + 1 (4 insns -> 3,000+ insns total)
        f10.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1]);
        if step == 350 {
            // if mode == 1 -> br $exit (outer br from inside outlined chunk!)
            f10.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x0d, 0]);
        }
        if step == 500 {
            // if mode == 2 -> return 7777 (function return from inside outlined chunk!)
            f10.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40, 0x41]);
            leb_i32(&mut f10, 7777);
            f10.extend_from_slice(&[0x0f, 0x0b]);
        }
    }
    f10.push(0x0b); // end outer block $exit
    f10.extend_from_slice(&[0x20, 1, 0x6a, 0x0b]); // return 1000 + l1

    // f11: recurse(n) -> if n == 0 { 0 } else { 1 + recurse(n - 1) }
    let f11: Vec<u8> = vec![
        0, // 0 extra locals
        0x20, 0, 0x45, 0x04, 0x7f, // if local.get 0 == 0 -> i32
        0x41, 0,    // 0
        0x05, // else
        0x20, 0, 0x41, 1, 0x6b, 0x10, 11, 0x41, 1, 0x6a, // recurse(n - 1) + 1
        0x0b, 0x0b,
    ];

    // f12: big_frame() -> 20,000 i64 locals (160 KiB C stack frame at -O0 because >= DEBUG_INIT_MIN_LOCALS).
    let mut f12 = vec![1u8]; // 1 local group
    leb_u32(&mut f12, 20_000);
    f12.push(0x7e); // i64
    f12.extend_from_slice(&[0x42, 42, 0x21, 0]); // l0 = 42
    f12.push(0x42);
    leb_i32(&mut f12, 99);
    f12.push(0x21);
    leb_u32(&mut f12, 19_999); // l19999 = 99
    f12.extend_from_slice(&[0x20, 0, 0x20]);
    leb_u32(&mut f12, 19_999);
    f12.extend_from_slice(&[0x7c, 0xa7, 0x0b]); // i32.wrap_i64(l0 + l19999) == 141

    let f13 = vec![
        0, // 0 extra locals
        0x20, 0, // local.get address
        0xfd, 0, 0, 0, // v128.load align=1 offset=0
        0xfd, 0x64, // i8x16.bitmask
        0x0b,
    ];

    let f14 = vec![
        2, 1, 0x7f, 2, 0x7b, // i32 address temp, two v128 loads
        0x20, 0, 0xfd, 0, 0, 0, 0x21, 2, // l2 = v128.load(arg)
        0x20, 0, 0x41, 16, 0x6a, 0x21, 1, // l1 = arg + 16
        0x20, 1, 0xfd, 0, 0, 0, 0x21, 3, // l3 = v128.load(l1)
        0x20, 2, 0xfd, 0x64, // i8x16.bitmask(l2)
        0x20, 3, 0xfd, 0x64, 0x41, 16, 0x74, // i8x16.bitmask(l3) << 16
        0x72, 0x0b, // bitwise or, end
    ];

    let f15 = vec![
        0, // No extra locals.
        0x23, 0, 0x41, 42, 0x6a, 0x24, 0, // global[0] += 42
        0x20, 0, 0xfd, 0, 0x44, 1, 0, // v128.load memory=1
        0xfd, 0x64, 0x0b, // i8x16.bitmask, end
    ];
    let f16 = vec![0, 0x23, 0, 0x0b]; // Return global[0].
    // Return the first signed byte in packed 32-byte groups, or the cursor
    // at the cutoff. The success arm changes the cursor and exits the loop.
    let f17 = vec![
        1, 2, 0x7f, // locals: cursor, mask
        0x02, 0x40, 0x03, 0x40, // block, loop
        0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // br_if cursor >= cutoff
        0x20, 1, 0x24, 0, // record cursor before possible trap
        0x20, 1, 0xfd, 0, 0x40, 1, 0, 0xfd, 0x64, // mask [cursor, cursor + 16)
        0x20, 1, 0xfd, 0, 0x40, 1, 16, 0xfd, 0x64, // mask [cursor + 16, cursor + 32)
        0x41, 16, 0x74, 0x72, 0x22, 2, // combine and store mask
        0x04, 0x40, // if mask is nonzero
        0x20, 1, 0x20, 2, 0x68, 0x6a, 0x21, 1, // cursor += ctz(mask)
        0x0c, 2, 0x0b, // exit and end if
        0x20, 1, 0x41, 32, 0x6a, 0x21, 1, // advance cursor by 32
        0x0c, 0, 0x0b, 0x0b, 0x20, 1, 0x0b,
    ];
    let bodies = [
        f0,
        f1,
        f2,
        f3,
        f4,
        mk_target(1),
        mk_target(2),
        mk_target(3),
        mk_target(4),
        mk_target(5),
        f10,
        f11,
        f12,
        f13,
        f14,
        f15,
        f16,
        f17,
    ];
    let mut code = vec![bodies.len() as u8];
    for b in &bodies {
        leb_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    wasm.extend(section(10, &code));
    wasm
}

#[test]
fn c_backend_spectre_mitigations_are_opt_in() {
    let wasm = crate::x64::tests_unit::spectre_mitigations_wasm();
    let root = crate::build::create_fresh_test_root("wtime-aot-cgen-spectre");
    let cache = root.0.join("cache");
    for spectre_mitigations in [false, true] {
        let generated =
            generate_c_sources(&wasm, COpt::O2, spectre_mitigations, false, None).unwrap();
        assert_eq!(
            generated
                .rt_h
                .starts_with("#define WT_SPECTRE_MITIGATIONS 1\n"),
            spectre_mitigations
        );
    }
    let cc_info = match detect_cc_with_deadline("native", Some(&cache), None) {
        Ok(info) => info,
        Err(err)
            if std::env::var_os("WTIME_AOT_REQUIRE_NATIVE_TESTS").is_some_and(|v| v == "1") =>
        {
            panic!("host C compiler probe failed: {err}");
        }
        Err(_) => return,
    };
    let cc_target = cc_target_fingerprint_with_deadline(&cc_info, "native", None).unwrap();
    let so = root.0.join("hardened.so");
    build_c_cdylib_with_info(
        &wasm,
        &cache,
        "native",
        Some(1),
        COpt::O2,
        true,
        &cc_info,
        &cc_target,
        Some(Instant::now() + Duration::from_secs(120)),
        &so,
    )
    .unwrap();
    assert!(so.is_file());
}

#[test]
fn c_backend_compiles_and_executes_semantics_outlining_and_traps() {
    let root_guard = crate::build::create_fresh_test_root("wtime-aot-cgen-test");
    let root = &root_guard.0;
    let cache = root.join("cache");
    let src_dir = root.join("src");
    let so_path = root.join("libtest.so");
    crate::build::assert_inside_test_root(root, &cache);
    crate::build::assert_inside_test_root(root, &src_dir);
    crate::build::assert_inside_test_root(root, &so_path);
    let cc_info = match detect_cc_with_deadline("native", Some(&cache), None) {
        Ok(info) => info,
        Err(err) => {
            if std::env::var_os("WTIME_AOT_REQUIRE_NATIVE_TESTS").is_some_and(|v| v == "1") {
                panic!(
                    "WTIME_AOT_REQUIRE_NATIVE_TESTS=1 is set, but host C compiler probe failed: {err}"
                );
            }
            return;
        }
    };
    assert_eq!(cc_info.cc_sha256.len(), 64);
    assert_eq!(cc_info.linker_sha256.len(), 64);
    assert_eq!(cc_info.sys_headers_sha256.len(), 64);
    assert_eq!(cc_info.link_env_sha256.len(), 64);
    assert!(!cc_info.watched_files.is_empty());
    if let Some(lld_prog) = find_in_path("ld.lld")
        && Command::new(&lld_prog)
            .arg("--version")
            .status()
            .is_ok_and(|s| s.success())
    {
        assert!(
            cc_info.has_lld,
            "expected ld.lld probe to preserve argv[0] for multicall lld"
        );
    }
    let wasm = sample_c_backend_wasm();

    // Verify source generation triggers structured outlining on `f10` and coalescing on `f2`/`f3`.
    generate_c(&wasm, &src_dir, COpt::Auto).unwrap();
    assert!(
        src_dir.join("f10_st.h").is_file(),
        "expected f10 to be outlined"
    );

    if usize::BITS >= 64 {
        let generated = generate_c_sources(&wasm, COpt::Auto, false, false, None).unwrap();
        assert!(
            generated
                .shards
                .iter()
                .any(|(_, source, _, _)| { source.contains("WT_SPEC_CLAMP_MEM(wt_sa, 32u,") })
        );
    }

    let generated = generate_c_sources(&wasm, COpt::Auto, false, false, None).unwrap();
    assert!(
        generated
            .shards
            .iter()
            .any(|(_, source, _, _)| { source.contains("memcpy(&wt_span_v128, wt_ro_ptr_1 +") }),
        "expected the exclusive cutoff host scan to version its affine loads"
    );

    // Compile to shared library and execute via a tiny C test driver.
    build_c_cdylib(
        &wasm,
        &cache,
        "native",
        Some(2),
        COpt::Auto,
        Some(Duration::from_secs(120)),
        &so_path,
    )
    .unwrap();
    assert!(so_path.is_file());
    verify_cc_unchanged(&cc_info, None).unwrap();

    let driver_c = root.join("driver.c");
    let driver_bin = root.join("driver");
    crate::build::assert_inside_test_root(root, &driver_c);
    crate::build::assert_inside_test_root(root, &driver_bin);
    fs::write(
            &driver_c,
            r#"
#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <dlfcn.h>
#include <pthread.h>
#if defined(__linux__)
#include <errno.h>
#include <sys/mman.h>
#include <unistd.h>
#endif

typedef void *(*fn_new)(void *, void *, uint64_t, uint8_t *);
typedef void (*fn_drop)(void *);
typedef int32_t (*fn_call)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
typedef void (*fn_mem)(void *, uint8_t **, size_t *);

static int call_i32(fn_call call, void *h, const char *name, uint64_t arg, uint64_t *res, uint8_t *tr) {
    *res = 0; *tr = 0;
    return call(h, (const uint8_t *)name, strlen(name), arg, res, tr);
}

typedef struct {
    fn_call call;
    void *h;
    int rc;
} SmallStackArg;

static void *small_stack_worker(void *p) {
    SmallStackArg *a = (SmallStackArg *)p;
    uint64_t res = 0;
    uint8_t tr = 0;
    // Shallow recursion succeeds on a 128 KiB host pthread.
    if (call_i32(a->call, a->h, "recurse", 5, &res, &tr) != 0 || (int32_t)res != 5) {
        fprintf(stderr, "small-stack recurse(5) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        a->rc = 20;
        return NULL;
    }
    // Deep recursion traps cleanly with TRAP_CALL_STACK (8) without hitting the 128 KiB guard page.
    if (call_i32(a->call, a->h, "recurse", 200000, &res, &tr) != 1 || tr != 8) {
        fprintf(stderr, "small-stack recurse(200000) did not trap call stack: tr=%u\n", tr);
        a->rc = 21;
        return NULL;
    }
    // 160 KiB prologue function traps cleanly via pre-prologue entry stub on 128 KiB pthread!
    if (call_i32(a->call, a->h, "big_frame", 0, &res, &tr) != 1 || tr != 8) {
        fprintf(stderr, "small-stack big_frame() did not trap call stack: tr=%u\n", tr);
        a->rc = 22;
        return NULL;
    }
    a->rc = 0;
    return NULL;
}

int main(int argc, char **argv) {
    void *dl = dlopen(argv[1], RTLD_NOW);
    if (!dl) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 1; }
    fn_new cdylib_new = (fn_new)dlsym(dl, "wtime_aot_new");
    fn_drop cdylib_drop = (fn_drop)dlsym(dl, "wtime_aot_drop");
    fn_call cdylib_call = (fn_call)dlsym(dl, "wtime_aot_call_export");
    fn_mem cdylib_mem = (fn_mem)dlsym(dl, "wtime_aot_mem_data");
    uint8_t tr = 0;
    void *h = cdylib_new(NULL, NULL, 16, &tr);
    if (!h) { fprintf(stderr, "new failed trap=%u\n", tr); return 2; }
    uint64_t res = 0;

    // 1. FMA-off IEEE-754 exactness + tricky C99 escaped export names (`\x01a`, `a??=b`)
    if (call_i32(cdylib_call, h, "fma_off", 0, &res, &tr) != 0 || res != 0) {
        fprintf(stderr, "fma_off failed: res=0x%llx tr=%u\n", (unsigned long long)res, tr);
        return 3;
    }
    if (call_i32(cdylib_call, h, "\001a", 0, &res, &tr) != 0 || res != 0) {
        fprintf(stderr, "escaped \\001a export failed: res=0x%llx tr=%u\n", (unsigned long long)res, tr);
        return 14;
    }
    // 2. Selective materialize regression
    if (call_i32(cdylib_call, h, "mat_slot", 42, &res, &tr) != 0 || (int32_t)res != 342) {
        fprintf(stderr, "mat_slot failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 4;
    }
    if (call_i32(cdylib_call, h, "a\?\?=b", 42, &res, &tr) != 0 || (int32_t)res != 342) {
        fprintf(stderr, "escaped trigraph a\?\?=b export failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 15;
    }
    // 3. Coalesced constant store (in-bounds)
    if (call_i32(cdylib_call, h, "cstore_run", 256, &res, &tr) != 0 || (int32_t)res != 120) {
        fprintf(stderr, "cstore_run ok failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 5;
    }
    // 4. Coalesced constant store partial OOB: base=65528 writes words 0 (10) & 1 (20), traps on word 2!
    if (call_i32(cdylib_call, h, "cstore_run", 65528, &res, &tr) != 1 || tr != 2) {
        fprintf(stderr, "cstore_run oob trap failed: tr=%u\n", tr);
        return 6;
    }
    uint8_t *mp = NULL; size_t ml = 0;
    cdylib_mem(h, &mp, &ml);
    uint32_t w0 = 0, w1 = 0;
    memcpy(&w0, mp + 65528, 4); memcpy(&w1, mp + 65532, 4);
    if (w0 != 10 || w1 != 20) {
        fprintf(stderr, "cstore_run partial OOB prefix mismatch: w0=%u w1=%u\n", w0, w1);
        return 7;
    }
    // 5. Coalesced variable store + load run: 11+3+11+9+11+15 = 60
    if (call_i32(cdylib_call, h, "vstore_load", 512, &res, &tr) != 0 || (int32_t)res != 60) {
        fprintf(stderr, "vstore_load failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 8;
    }

    // Every sign-bit pattern from an unaligned vector load. Low bits vary
    // independently to check that only each lane's high bit contributes.
    for (unsigned signs = 0; signs <= 0xffff; ++signs) {
        for (unsigned lane = 0; lane < 16; ++lane) {
            mp[1023 + lane] = (uint8_t)((((signs >> lane) & 1u) << 7) | ((lane * 41u) & 127));
        }
        if (call_i32(cdylib_call, h, "byte_signs", 1023, &res, &tr) != 0 || res != signs) {
            fprintf(stderr, "byte_signs failed: signs=0x%x res=0x%llx tr=%u\n",
                    signs, (unsigned long long)res, tr);
            return 17;
        }
    }

    // Two v128 loads can share one guard, including unaligned and last-byte accesses.
    for (unsigned lane = 0; lane < 32; ++lane) {
        uint8_t value = (uint8_t)((((0xd625e184u >> lane) & 1) << 7) | (lane * 3u));
        mp[2049 + lane] = value;
        mp[ml - 32 + lane] = value;
    }
    if (call_i32(cdylib_call, h, "byte_pair_signs", 2049, &res, &tr) != 0 || res != 0xd625e184u ||
        call_i32(cdylib_call, h, "byte_pair_signs", ml - 32, &res, &tr) != 0 || res != 0xd625e184u ||
        call_i32(cdylib_call, h, "byte_pair_signs", ml - 31, &res, &tr) != 1 || tr != 2 ||
        call_i32(cdylib_call, h, "byte_pair_signs", 0xfffffff0u, &res, &tr) != 1 || tr != 2) {
        fprintf(stderr, "byte_pair_signs failed: res=0x%llx tr=%u\n",
                (unsigned long long)res, tr);
        return 23;
    }

    // 6. call_indirect static table (slot 3 -> f7 -> (10+3)+(10*3) = 43; slot 7 -> trap 4)
    if (call_i32(cdylib_call, h, "ci_sum", 3, &res, &tr) != 0 || (int32_t)res != 43) {
        fprintf(stderr, "ci_sum(3) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 9;
    }
    if (call_i32(cdylib_call, h, "ci_sum", 7, &res, &tr) != 1 || tr != 4) {
        fprintf(stderr, "ci_sum(7) trap failed: tr=%u\n", tr);
        return 10;
    }
    // 7. Outlined big function with non-zero baseline stack height:
    // mode=0: normal fallthrough -> 1000 + 750 = 1750
    // mode=1: outer br at step 350 -> 1000 + 351 = 1351
    // mode=2: return inside chunk at step 500 -> 7777
    if (call_i32(cdylib_call, h, "outlined_big", 0, &res, &tr) != 0 || (int32_t)res != 1750) {
        fprintf(stderr, "outlined_big(0) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 11;
    }
    if (call_i32(cdylib_call, h, "outlined_big", 1, &res, &tr) != 0 || (int32_t)res != 1351) {
        fprintf(stderr, "outlined_big(1) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 12;
    }
    if (call_i32(cdylib_call, h, "outlined_big", 2, &res, &tr) != 0 || (int32_t)res != 7777) {
        fprintf(stderr, "outlined_big(2) failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 13;
    }
    // 8. Large-frame function succeeds on the main 8 MiB stack, and both deep recursion and
    // large-frame entry trap cleanly with TRAP_CALL_STACK (8) on a 128 KiB worker pthread.
    if (call_i32(cdylib_call, h, "big_frame", 0, &res, &tr) != 0 || (int32_t)res != 141) {
        fprintf(stderr, "main-stack big_frame() failed: res=%lld tr=%u\n", (long long)(int32_t)res, tr);
        return 16;
    }
    pthread_t th;
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    if (pthread_attr_setstacksize(&attr, 128 * 1024) != 0) {
        fprintf(stderr, "pthread_attr_setstacksize(128 KiB) failed\n");
        return 17;
    }
    SmallStackArg sarg = { cdylib_call, h, -1 };
    if (pthread_create(&th, &attr, small_stack_worker, &sarg) != 0) {
        fprintf(stderr, "pthread_create failed\n");
        return 18;
    }
    pthread_attr_destroy(&attr);
    pthread_join(th, NULL);
    if (sarg.rc != 0) return sarg.rc;
#if defined(__linux__)
    uintptr_t base = (uintptr_t)mp;
#endif
    // An unbound host read traps after the global write. The next call sees the write.
    if (call_i32(cdylib_call, h, "global_before_view_load", 0, &res, &tr) != 1 || tr != 2 ||
        call_i32(cdylib_call, h, "read_global", 0, &res, &tr) != 0 || res != 42) {
        fprintf(stderr, "global before a view load trap was lost: res=%llu tr=%u\n",
                (unsigned long long)res, tr);
        return 24;
    }
    int (*bind_ro)(void *, uint32_t, const void *, size_t) = dlsym(dl, "wtime_aot_bind_ro_memory");
    int (*unbind_ro)(void *, uint32_t) = dlsym(dl, "wtime_aot_unbind_ro_memory");
    uint8_t bytes[64] = {0};
    bytes[47] = 128;
    if (!bind_ro || !unbind_ro || bind_ro(h, 1, bytes, sizeof bytes) ||
        call_i32(cdylib_call, h, "host_byte_cutoff", 33, &res, &tr) != 0 || res != 47 ||
        call_i32(cdylib_call, h, "host_byte_cutoff", 32, &res, &tr) != 0 || res != 32 ||
        unbind_ro(h, 1) || bind_ro(h, 1, bytes, 31) ||
        call_i32(cdylib_call, h, "host_byte_cutoff", 1, &res, &tr) != 1 || tr != 2 ||
        call_i32(cdylib_call, h, "read_global", 0, &res, &tr) != 0 || res != 0 ||
        unbind_ro(h, 1) || bind_ro(h, 1, bytes, 63) ||
        call_i32(cdylib_call, h, "host_byte_cutoff", 33, &res, &tr) != 1 || tr != 2 ||
        call_i32(cdylib_call, h, "read_global", 0, &res, &tr) != 0 || res != 32 ||
        unbind_ro(h, 1) || bind_ro(h, 1, bytes, sizeof bytes) ||
        call_i32(cdylib_call, h, "host_byte_cutoff", 64, &res, &tr) != 0 || res != 47 ||
        unbind_ro(h, 1)) {
        fprintf(stderr, "host-byte cutoff loop failed: res=%llu tr=%u\n",
                (unsigned long long)res, tr);
        return 25;
    }
    cdylib_drop(h);
#if defined(__linux__)
    if (argc > 2) {
        // Check that drop releases both the live memory and the growth reservation.
        size_t page = (size_t)sysconf(_SC_PAGESIZE);
        unsigned char resident;
        if (mincore((void *)base, page, &resident) != -1 || errno != ENOMEM ||
            mincore((void *)(base + 3 * ml - page), page, &resident) != -1 || errno != ENOMEM) {
            fprintf(stderr, "linear memory mapping survived drop\n");
            return 24;
        }
    }
#endif
    dlclose(dl);
    return 0;
}
"#,
        )
        .unwrap();
    let st = Command::new(&cc_info.cc_path)
        .args(["-O1", "-o"])
        .arg(&driver_bin)
        .arg(&driver_c)
        .args(["-ldl", "-pthread"])
        .status()
        .unwrap();
    assert!(st.success(), "driver compile failed");
    let run = Command::new(&driver_bin).arg(&so_path).output().unwrap();
    assert!(
        run.status.success(),
        "driver failed ({}): {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    #[cfg(target_os = "linux")]
    {
        let mut sources: Vec<_> = fs::read_dir(&src_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "c"))
            .collect();
        sources.sort();
        let mapped_so = root.join("mapped.so");
        let build = Command::new(&cc_info.cc_path)
            .args([
                "-O2",
                "-shared",
                "-fPIC",
                "-ffp-contract=off",
                "-DWT_LINEAR_MEMORY_NO_THP",
                "-o",
            ])
            .arg(&mapped_so)
            .args(sources)
            .args(["-lm", "-pthread"])
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "mapped C build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&driver_bin)
            .args([&mapped_so, Path::new("check-mapping")])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "mapped driver failed ({}): {}",
            run.status,
            String::from_utf8_lossy(&run.stderr)
        );
    }
    // Verify C fallback `.so` carries `GNU_PROPERTY_X86_FEATURE_1_SHSTK` when compiler supports `-fcf-protection=return`,
    // and verify `c-obj` cached shards were published immutable (`0o444`) with `.o.sha256` sidecars.
    let obj_dir = cache.join("c-obj");
    let mut saw_obj = 0usize;
    for entry in fs::read_dir(&obj_dir).unwrap().flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "o") {
            saw_obj += 1;
            let sha = p.with_extension("o.sha256");
            assert!(
                crate::build::verified_cached_artifact_bytes(&p, &sha).is_some(),
                "c-obj shard {} missing immutable/digest verification",
                p.display()
            );
        }
    }
    assert!(saw_obj > 0, "expected cached .o shards under c-obj");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if cc_info.has_cet_return {
        let so_bytes = fs::read(&so_path).unwrap();
        assert!(
            elf64_has_x86_shstk_property(&so_bytes),
            "expected C fallback .so to advertise GNU_PROPERTY_X86_FEATURE_1_SHSTK"
        );
    }
}

#[test]
fn c_escape_str_avoids_hex_absorption_and_trigraphs() {
    assert_eq!(c_escape_str("\x01a"), "\"\\001a\"");
    assert_eq!(c_escape_str("\x017"), "\"\\0017\"");
    assert_eq!(c_escape_str("a??=b"), "\"a\\?\\?=b\"");
    assert_eq!(c_escape_str("\u{00e9}f"), "\"\\303\\251f\"");
}

#[test]
fn c_spectre_header_fails_closed_on_unsupported_architectures() {
    let hdr = super::runtime::WTIME_AOT_RT_H;
    assert!(
        hdr.contains(
            "#error \"WT_SPECTRE_MITIGATIONS requires x86-64 or AArch64 hardware speculation barriers\""
        ),
        "expected fail-closed #error for unsupported architectures under WT_SPECTRE_MITIGATIONS"
    );
    assert!(
        !hdr.contains("#define WT_SPEC_BARRIER() __asm__ __volatile__(\"\" ::: \"memory\")"),
        "C header must not degrade WT_SPEC_BARRIER() to an empty compiler barrier"
    );
}

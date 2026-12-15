"""Run original x64 Library Protocol C drivers against both native producers.

Extract the original Wasm builders into a standalone test-only Rust program.
The C drivers run verbatim, including their C and Rust backend comparisons.
Each x64 producer builds its own C and Rust comparison libraries.
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from aot_library import between, compare_rejection, extended_views, library_probe, view_cases


def builders(reference, tmp):
    directory = reference / "tools/wtime-aot/src/x64"
    src = (directory / "tests_abi_faults.rs").read_text()
    helpers = (directory / "tests_unit/helpers.rs").read_text()
    pieces = [helpers[:helpers.index("pub(crate)")],
              between(src, "fn build_abi18_wasm()", "#[test]"), "fn main() {"]
    # Source function, first and last builder markers, and Wasm variables
    # consumed by the corresponding dlopen driver in argument order.
    cases = {
        "abi18": ("abi18_full_", "let oob_init_wasm =", "let zero_x64_so =", ["abi18", "oob_init_wasm", "zero_mem_wasm"]),
        "xmm": ("stage2_host_callback_", "let mut imp_p =", "let so_path =", ["wasm"]),
        "parity": ("rust_c_x64_cdylib_", "let mut imp_p =", "let wasm_path =", ["wasm"]),
        "stack": ("rust_c_x64_small_stack_", "fn leb(", "let wasm_path =", ["wasm"]),
        "guards": ("x64_cdylib_guard_pages_", "let mut imp_a =", "let so_a_default =",
                   ["wasm_a", "wasm_b", "wasm_zero", "wasm_start_oob"]),
        "mem64": ("cdylib_memory64_", "let ty_body =", "let root =", ["wasm"]),
    }
    modules = {}
    for case, (function, start, end, variables) in cases.items():
        test = src[src.index("fn " + function):]
        chunk = between(test, start, end)
        if case == "abi18":
            chunk = ("let abi18 = build_abi18_wasm();\n" + chunk[:chunk.index("let oob_init_so =")]
                     + chunk[chunk.index("let mut z_glob"):])
        pieces += ["{", chunk]
        modules[case] = []
        for v in variables:
            name = f"{case}_{v}.wasm"
            pieces.append(f'std::fs::write("{name}", {v}).unwrap();')
            modules[case].append(tmp / name)
        pieces.append("}")
        driver = re.search(r'const \w+_C: &str = r#"(.*?)"#;', test, re.S)
        if not driver or driver.start() > test.find("\n#[test]") > 0:
            raise RuntimeError(f"Missing original {case} driver")
        c = tmp / f"{case}.c"
        c.write_text(driver[1])
        subprocess.run(["cc", "-O1", "-Wno-trigraphs", "-o", tmp / case, c, "-ldl", "-pthread"],
                       check=True, timeout=60)
    pieces.append("}")
    source = tmp / "builders.rs"
    source.write_text("\n".join(pieces).replace("super::tests_unit::", ""))
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "builders"], check=True, timeout=60)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True, timeout=30)
    return modules


def auxiliary(reference, oracle, tmp, wasm, backend):
    flags = ["--c-opt", "O1"] if backend == "c" and wasm.stem.startswith("stack_") else []
    cmd = [oracle, "build", wasm, "--backend", backend, "--cdylib", "--cache", tmp / "cache",
           "--rt", reference / "tools/wtime-aot/rt", *flags]
    return Path(subprocess.check_output(cmd, text=True, timeout=300).strip())


def guard_metadata(compiler, wasm, guarded):
    plain = wasm.with_suffix(".plain.so")
    subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", "-o", plain],
                   check=True, timeout=60)
    for path, want in ((plain, False), (guarded, True)):
        dynamic = subprocess.check_output(["readelf", "-d", path], text=True,
                                          env=dict(os.environ, LC_ALL="C"))
        if ("NODELETE" in dynamic) != want:
            raise RuntimeError(f"Unexpected DF_1_NODELETE in {path}")


def check(reference, oracle, aot, tmp):
    modules = builders(reference, tmp)
    for case, files in modules.items():
        for compiler in (oracle, aot):
            extra = []
            if case in ("abi18", "parity", "stack", "mem64"):
                extra.append(auxiliary(reference, compiler, tmp, files[0], "c"))
            if case == "abi18":
                extra.append(auxiliary(reference, compiler, tmp, files[2], "c"))
            if case in ("parity", "stack"):
                extra.append(auxiliary(reference, compiler, tmp, files[0], "rust"))
            libs = []
            for wasm in files:
                lib = wasm.with_suffix(".so")
                flags = ["--guard-pages"] if case == "guards" else []
                subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", *flags, "-o", lib],
                               check=True, timeout=60)
                libs.append(lib)
            if case == "guards":
                guard_metadata(compiler, files[0], libs[0])
            print(f"{compiler} x64 vs original {case} driver", flush=True)
            subprocess.run([tmp / case, *libs, *extra], check=True, timeout=60)
    print("All six original x64 library drivers passed for both producers", flush=True)


def check_views(reference, oracle, aot, tmp):
    rejected = view_cases(reference, tmp)
    if len(rejected) != 18:
        raise RuntimeError("Unexpected original host view fixture count")
    for index, reason in rejected:
        compare_rejection((oracle, aot), [tmp / f"bad-{index}.wasm", "--backend", "x64",
                          "--cdylib", "-o", tmp / "bad.so"], reason, 4)
        for backend in ("c", "rust"):
            compare_rejection((oracle, aot), [tmp / f"bad-{index}.wasm", "--backend", backend,
                              "--cdylib", "-o", tmp / f"bad-{backend}"], reason, 1)
    for compiler in (oracle, aot):
        extended_views(reference, tmp, compiler, "x64")
        extended_views(reference, tmp, compiler, "c")
        extended_views(reference, tmp, compiler, "rust")
        subprocess.run([compiler, tmp / "ok.wasm", "--backend", "x64", "--cdylib",
                        "-o", tmp / "ok.so"], check=True, timeout=60)
    for backend in ("x64", "aarch64"):
        compare_rejection((oracle, aot), [tmp / "ok.wasm", "--backend", backend, "-o", tmp / "bad"],
                          "squid:host_rw requires a cdylib", 4)
    print(f"{len(rejected)} invalid host view modules matched exactly, one accepted by both libraries", flush=True)
    for case in ("ro", "worker", "rw"):
        wasm = tmp / f"{case}.wasm"
        for compiler in (oracle, aot):
            c_lib = auxiliary(reference, compiler, tmp, wasm, "c")
            if case == "rw":
                subprocess.run([tmp / case, c_lib, "c"], check=True, timeout=60)
                rust = auxiliary(reference, compiler, tmp, wasm, "rust")
                subprocess.run([tmp / case, rust, "rust"], check=True, timeout=60)
            libs = []
            modes = {"x64": []}
            if case != "worker":
                modes["x64-hardened"] = ["--spectre-mitigations"]
            if case == "rw":
                modes["x64-guard"] = ["--guard-pages"]
            for mode, flags in modes.items():
                lib = tmp / f"{case}_{mode}.so"
                subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", *flags, "-o", lib],
                               check=True, timeout=60)
                libs.append(lib)
                if case == "rw":
                    subprocess.run([tmp / case, lib, mode], check=True, timeout=60)
            if case != "rw":
                subprocess.run([tmp / case, *libs, c_lib], check=True, timeout=60)
            print(f"{compiler} passed the original {case} driver", flush=True)


def check_host_ro_var_step(reference, oracle, aot, tmp):
    """Verify multi-cursor variable-step host_ro loop versioning and exact OOB trap parity (576ad4fb)."""
    def leb_u32(v):
        out = bytearray()
        while True:
            b = v & 0x7f
            v >>= 7
            if v:
                out.append(b | 0x80)
            else:
                out.append(b)
                return bytes(out)

    def sec(sid, payload):
        return bytes([sid]) + leb_u32(len(payload)) + payload

    body = bytes([
        1, 6, 0x7f,
        0x20, 0, 0xa7, 0x21, 1,
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2,
        0x02, 0x40, 0x03, 0x40,
        0x20, 3, 0x20, 1, 0x4b, 0x0d, 1,
        0x20, 4, 0x20, 2, 0x4b, 0x0d, 1,
        0x20, 3, 0xfd, 0x00, 0x40, 1, 0,
        0xfd, 0x64, 0x41, 16, 0x72, 0x68, 0x41, 15, 0x71, 0x21, 5,
        0x20, 6, 0x20, 3, 0x20, 5, 0x6a, 0x29, 0x40, 1, 1, 0xa7, 0x6a,
        0x20, 4, 0x2d, 0x40, 1, 0, 0x6a, 0x21, 6,
        0x20, 3, 0x20, 5, 0x6a, 0x41, 1, 0x6a, 0x21, 3,
        0x20, 4, 0x41, 1, 0x6a, 0x21, 4,
        0x0c, 0, 0x0b, 0x0b,
        0x20, 6, 0x0b,
    ])
    ex = bytearray([3])
    for name, kind, idx in (("scan", 0x00, 0), ("squid:host_ro", 0x02, 1), ("squid:host_rw", 0x02, 2)):
        nb = name.encode()
        ex += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)
    wasm = tmp / "host_ro_var_step.wasm"
    wasm.write_bytes(
        b"\0asm\x01\0\0\0"
        + sec(1, bytes([1, 0x60, 1, 0x7e, 1, 0x7f]))
        + sec(3, bytes([1, 0]))
        + sec(5, bytes([3, 0x01, 1, 1, 0x01, 0, 1, 0x01, 0, 1]))
        + sec(7, bytes(ex))
        + sec(10, bytes([1]) + leb_u32(len(body)) + body)
    )
    drv_c = tmp / "host_ro_var_step.c"
    drv_c.write_text(r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef int32_t (*BindRoFn)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*UnbindRoFn)(void *, uint32_t);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
static uint32_t ref_scan(const uint8_t *ro, size_t len, uint32_t lim_a, uint32_t lim_b, int *oob) {
    uint32_t pa = 0, pb = 0, sum = 0;
    *oob = 0;
    while (pa <= lim_a && pb <= lim_b) {
        if ((size_t)pa + 16 > len) { *oob = 1; return 0; }
        uint32_t mask = 0;
        for (unsigned k = 0; k < 16; k++) if (ro[pa + k] & 0x80u) mask |= 1u << k;
        uint32_t step = (uint32_t)__builtin_ctz(mask | 16u) & 15u;
        size_t qp = (size_t)(pa + step) + 1;
        if (qp + 8 > len || (size_t)pb >= len) { *oob = 1; return 0; }
        uint64_t q = 0;
        memcpy(&q, ro + qp, 8);
        sum += (uint32_t)q + (uint32_t)ro[pb];
        pa += step + 1;
        pb += 1;
    }
    return sum;
}
int main(int argc, char **argv) {
    uint8_t ro[65536];
    for (size_t i = 0; i < sizeof(ro); i++) ro[i] = (uint8_t)(i * 13u + 19u);
    int oob1 = 0, oob2 = 0, oob3 = 0;
    uint32_t e1 = ref_scan(ro, sizeof(ro), 1000, 1000, &oob1);
    uint32_t e2 = ref_scan(ro, sizeof(ro), 65515, 65515, &oob2);
    ref_scan(ro, sizeof(ro), 65530, 65530, &oob3);
    if (oob1 || oob2 || !oob3) return 2;
    for (int i = 1; i < argc; i++) {
        void *dl = dlopen(argv[i], RTLD_NOW);
        if (!dl) { fprintf(stderr, "dlopen %s: %s\n", argv[i], dlerror()); return 3; }
        NewFn fnew = (NewFn)dlsym(dl, "wtime_aot_new");
        DropFn fdrop = (DropFn)dlsym(dl, "wtime_aot_drop");
        BindRoFn fbind = (BindRoFn)dlsym(dl, "wtime_aot_bind_ro_memory");
        UnbindRoFn funbind = (UnbindRoFn)dlsym(dl, "wtime_aot_unbind_ro_memory");
        CallFn fcall = (CallFn)dlsym(dl, "wtime_aot_call_export");
        uint8_t trap = 0; uint64_t res = 0;
        void *h = fnew(NULL, NULL, 0, &trap);
        if (!h || fbind(h, 1, ro, sizeof(ro)) != 0) return 4;
        uint64_t p1 = ((uint64_t)1000u << 32) | 1000u;
        uint64_t p2 = ((uint64_t)65515u << 32) | 65515u;
        uint64_t p3 = ((uint64_t)65530u << 32) | 65530u;
        if (fcall(h, (const uint8_t *)"scan", 4, p1, &res, &trap) != 0 || (uint32_t)res != e1) return 10;
        if (fcall(h, (const uint8_t *)"scan", 4, p2, &res, &trap) != 0 || (uint32_t)res != e2) return 11;
        if (fcall(h, (const uint8_t *)"scan", 4, p3, &res, &trap) != 1 || trap != 2) return 12;
        funbind(h, 1);
        fdrop(h);
        dlclose(dl);
    }
    return 0;
}
""")
    drv = tmp / "host_ro_var_step"
    subprocess.run(["cc", "-O1", "-o", drv, drv_c, "-ldl"], check=True, timeout=60)
    for label, compiler in (("oracle", oracle), ("goose", aot)):
        x64_so = tmp / f"hrvs_{label}_x64.so"
        x64_sp = tmp / f"hrvs_{label}_x64_sp.so"
        subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", "-o", x64_so], check=True, timeout=60)
        subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", "--spectre-mitigations", "-o", x64_sp], check=True, timeout=60)
        c_so = auxiliary(reference, compiler, tmp, wasm, "c")
        subprocess.run([drv, x64_so, x64_sp, c_so], check=True, timeout=60)
    # Also verify Goose C emits both direct-limit multi-cursor guards (+24ULL<=n1 and +1ULL<=n1).
    c_dir = tmp / "hrvs_goose_c"
    subprocess.run([aot, wasm, "--backend", "c", "--cdylib", "-o", c_dir], check=True, timeout=60)
    c_src = "".join(p.read_text() for p in sorted(c_dir.glob("*.c")))
    if "+24ULL<=n1" not in c_src or "+1ULL<=n1" not in c_src:
        raise AssertionError("missing multi-cursor direct-limit +24/+1 guards in Goose C output")

    # Verify 6946bfe6 multi-exit join and slice-window unreachable trap hoisting parity.
    join_body = bytes([
        1, 7, 0x7f,
        0x20, 0, 0xa7, 0x21, 1,
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2,
        0x02, 0x40, 0x03, 0x40,
        0x20, 3, 0x20, 1, 0x4b, 0x04, 0x40, 0x41, 1, 0x21, 6, 0x0c, 2, 0x0b,
        0x20, 4, 0x20, 1, 0x4b, 0x04, 0x40, 0x41, 2, 0x21, 6, 0x0c, 2, 0x0b,
        0x20, 2, 0x41, 16, 0x49, 0x20, 3, 0x20, 2, 0x41, 16, 0x6b, 0x4b, 0x72, 0x04, 0x40, 0x00, 0x0b,
        0x20, 3, 0xfd, 0x00, 0x40, 1, 0, 0xfd, 0x64, 0x41, 16, 0x72, 0x68, 0x41, 15, 0x71, 0x41, 1, 0x6a, 0x21, 7,
        0x20, 5, 0x20, 7, 0x6a, 0x21, 5,
        0x20, 3, 0x20, 7, 0x6a, 0x21, 3,
        0x20, 4, 0x41, 1, 0x6a, 0x21, 4,
        0x0c, 0, 0x0b, 0x0b,
        0x20, 5, 0x20, 3, 0x6a, 0x20, 6, 0x6a, 0x0b,
    ])
    jex = bytearray([3])
    for name, kind, idx in (("scan_join", 0x00, 0), ("squid:host_ro", 0x02, 1), ("squid:host_rw", 0x02, 2)):
        nb = name.encode()
        jex += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)
    jwasm = tmp / "host_ro_join.wasm"
    jwasm.write_bytes(
        b"\0asm\x01\0\0\0"
        + sec(1, bytes([1, 0x60, 1, 0x7e, 1, 0x7f]))
        + sec(3, bytes([1, 0]))
        + sec(5, bytes([3, 0x01, 1, 1, 0x01, 0, 1, 0x01, 0, 1]))
        + sec(7, bytes(jex))
        + sec(10, bytes([1]) + leb_u32(len(join_body)) + join_body)
    )
    jdrv_c = tmp / "host_ro_join.c"
    jdrv_c.write_text(r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef int32_t (*BindRoFn)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*UnbindRoFn)(void *, uint32_t);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
static uint32_t ref_join(const uint8_t *ro, size_t len, uint32_t lim, uint32_t slen, uint8_t *trap) {
    uint32_t pa = 0, pb = 0, sum = 0, res = 0;
    *trap = 0;
    for (;;) {
        if (pa > lim) { res = 1; break; }
        if (pb > lim) { res = 2; break; }
        if (slen < 16 || pa > slen - 16) { *trap = 1; return 0; }
        if ((size_t)pa + 16 > len) { *trap = 2; return 0; }
        uint32_t mask = 0;
        for (unsigned k = 0; k < 16; k++) if (ro[pa + k] & 0x80u) mask |= 1u << k;
        uint32_t step = ((uint32_t)__builtin_ctz(mask | 16u) & 15u) + 1u;
        sum += step; pa += step; pb += 1;
    }
    return sum + pa + res;
}
int main(int argc, char **argv) {
    uint8_t ro[65536];
    for (size_t i = 0; i < sizeof(ro); i++) ro[i] = (uint8_t)(i * 13u + 19u);
    uint8_t t1 = 0, t2 = 0, t3 = 0, t4 = 0;
    uint32_t e1 = ref_join(ro, sizeof(ro), 500, 1024, &t1);
    ref_join(ro, sizeof(ro), 500, 10, &t2);
    ref_join(ro, sizeof(ro), 500, 505, &t3);
    ref_join(ro, sizeof(ro), 65530, 70000, &t4);
    if (t1 != 0 || t2 != 1 || t3 != 1 || t4 != 2) return 2;
    for (int i = 1; i < argc; i++) {
        void *dl = dlopen(argv[i], RTLD_NOW);
        if (!dl) { fprintf(stderr, "dlopen %s: %s\n", argv[i], dlerror()); return 3; }
        NewFn fnew = (NewFn)dlsym(dl, "wtime_aot_new");
        DropFn fdrop = (DropFn)dlsym(dl, "wtime_aot_drop");
        BindRoFn fbind = (BindRoFn)dlsym(dl, "wtime_aot_bind_ro_memory");
        UnbindRoFn funbind = (UnbindRoFn)dlsym(dl, "wtime_aot_unbind_ro_memory");
        CallFn fcall = (CallFn)dlsym(dl, "wtime_aot_call_export");
        uint8_t trap = 0; uint64_t res = 0;
        void *h = fnew(NULL, NULL, 0, &trap);
        if (!h || fbind(h, 1, ro, sizeof(ro)) != 0) return 4;
        uint64_t p1 = ((uint64_t)1024u << 32) | 500u;
        uint64_t p2 = ((uint64_t)10u << 32) | 500u;
        uint64_t p3 = ((uint64_t)505u << 32) | 500u;
        uint64_t p4 = ((uint64_t)70000u << 32) | 65530u;
        if (fcall(h, (const uint8_t *)"scan_join", 9, p1, &res, &trap) != 0 || (uint32_t)res != e1) return 10;
        if (fcall(h, (const uint8_t *)"scan_join", 9, p2, &res, &trap) != 1 || trap != 1) return 11;
        if (fcall(h, (const uint8_t *)"scan_join", 9, p3, &res, &trap) != 1 || trap != 1) return 12;
        if (fcall(h, (const uint8_t *)"scan_join", 9, p4, &res, &trap) != 1 || trap != 2) return 13;
        funbind(h, 1); fdrop(h); dlclose(dl);
    }
    return 0;
}
""")
    jdrv = tmp / "host_ro_join"
    subprocess.run(["cc", "-O1", "-o", jdrv, jdrv_c, "-ldl"], check=True, timeout=60)
    for label, compiler in (("oracle", oracle), ("goose", aot)):
        jx64 = tmp / f"hrj_{label}_x64.so"
        jx64_sp = tmp / f"hrj_{label}_x64_sp.so"
        subprocess.run([compiler, jwasm, "--backend", "x64", "--cdylib", "-o", jx64], check=True, timeout=60)
        subprocess.run([compiler, jwasm, "--backend", "x64", "--cdylib", "--spectre-mitigations", "-o", jx64_sp], check=True, timeout=60)
        jc = auxiliary(reference, compiler, tmp, jwasm, "c")
        subprocess.run([jdrv, jx64, jx64_sp, jc], check=True, timeout=60)
    jc_dir = tmp / "hrj_goose_c"
    subprocess.run([aot, jwasm, "--backend", "c", "--cdylib", "-o", jc_dir], check=True, timeout=60)
    jc_src = "".join(p.read_text() for p in sorted(jc_dir.glob("*.c")))
    if "+16ULL<=(uint32_t)lu2" not in jc_src or "+16ULL<=n1" not in jc_src:
        raise AssertionError("missing hoisted slice-window +16 guard in Goose C output")
    print("Multi-cursor variable-step host_ro loop versioning and multi-exit slice-trap hoisting passed on both x64 and C producers", flush=True)


def check_simd_shuffle_lowering(oracle, aot, tmp):
    """Verify in-register x64 SIMD shuffle, swizzle, cmp, shift, mul and bitselect parity."""
    def leb_u32(v):
        out = bytearray()
        while True:
            b = v & 0x7F
            v >>= 7
            out.append(b | (0x80 if v else 0))
            if not v:
                return bytes(out)

    def sec(sid, payload):
        return bytes([sid]) + leb_u32(len(payload)) + payload

    def vconst(bs):
        assert len(bs) == 16
        return bytes([0xFD, 0x0C]) + bytes(bs)

    def shuf(lanes):
        assert len(lanes) == 16
        return bytes([0xFD, 0x0D]) + bytes(lanes)

    # Locals: 0=len(i64), 1=pos(i32), 2=end(i32), 3=acc(i64),
    #         4=v, 5=digits, 6=w0, 7=w1, 8=t0, 9=t1, 10=zero, 11=weights (all v128)
    body = bytearray()
    body += bytes([3, 2, 0x7F, 1, 0x7E, 8, 0x7B])
    body += vconst([0] * 16) + bytes([0x21, 10])
    body += vconst([100, 0, 10, 0, 1, 0, 0, 0, 100, 0, 10, 0, 1, 0, 0, 0]) + bytes([0x21, 11])
    body += bytes([0x20, 0, 0xA7, 0x41, 16, 0x6B, 0x21, 2])  # end = wrap(len) - 16
    body += bytes([0x02, 0x40, 0x03, 0x40])  # block; loop
    body += bytes([0x20, 1, 0x20, 2, 0x4B, 0x0D, 1])  # br_if done (pos >u end)
    body += bytes([0x20, 1, 0xFD, 0x00, 0x40, 1, 0, 0x21, 4])  # v = v128.load mem1(pos)
    # 1. Single-source pshufb + i8x16.sub
    body += bytes([0x20, 4, 0x20, 4]) + shuf([1, 2, 4, 5, 9, 10, 12, 13, 1, 2, 4, 5, 9, 10, 12, 13])
    body += vconst([48] * 16) + bytes([0xFD, 0x71, 0x21, 5])  # digits
    # 2. Zero-operand pshufb
    body += bytes([0x20, 5]) + vconst([0] * 16) + shuf([0, 16, 1, 16, 2, 16, 16, 16, 4, 16, 5, 16, 6, 16, 16, 16]) + bytes([0x21, 6])
    # 3. Zero-operand pmovzxbw + psrldq + pslldq
    body += bytes([0x20, 5]) + vconst([0] * 16) + shuf([0, 16, 1, 16, 2, 16, 3, 16, 4, 16, 5, 16, 6, 16, 7, 16])
    body += vconst([0] * 16) + shuf([3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 16, 16])
    body += vconst([0] * 16) + shuf([16, 16, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13])
    body += bytes([0x20, 6, 0xFD, 0xAE, 0x01, 0x21, 6])  # w0 += shifted
    # 4. Two-source pshufb + pshufd + palignr
    body += bytes([0x20, 4, 0x20, 5]) + shuf([0, 16, 8, 20, 1, 17, 9, 21, 2, 18, 10, 22, 4, 19, 12, 23]) + bytes([0x21, 7])
    body += bytes([0x20, 7, 0x20, 7]) + shuf([4, 5, 6, 7, 0, 1, 2, 3, 12, 13, 14, 15, 8, 9, 10, 11]) + bytes([0x21, 7])
    body += bytes([0x20, 7, 0x20, 6]) + shuf([3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18]) + bytes([0x21, 7])
    # 5. punpcklbw + pmaddwd x2
    body += bytes([0x20, 5, 0x20, 10]) + shuf([0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23]) + bytes([0x21, 8])
    body += bytes([0x20, 6, 0x20, 11, 0xFD, 0xBA, 0x01, 0x20, 8, 0x20, 11, 0xFD, 0xBA, 0x01, 0xFD, 0xAE, 0x01, 0x21, 6])
    # 6. swizzle + i8x16.gt_s + bitselect + i32x4.mul + i32x4.shr_u
    body += bytes([0x20, 4]) + vconst([1, 2, 4, 16, 9, 10, 12, 200, 0, 15, 3, 17, 5, 6, 7, 255]) + bytes([0xFD, 0x0E])
    body += bytes([0x20, 7, 0x20, 4]) + vconst([48] * 16) + bytes([0xFD, 0x27, 0xFD, 0x52, 0x21, 9])
    body += bytes([0x20, 9, 0x20, 11, 0xFD, 0xB5, 0x01, 0x41, 16, 0xFD, 0xAD, 0x01, 0x20, 6, 0xFD, 0xAE, 0x01, 0x21, 6])
    # Accumulate all 4 i32 lanes into acc
    body += bytes([0x20, 3, 0x20, 6, 0xFD, 0x1B, 0, 0x20, 6, 0xFD, 0x1B, 1, 0x6A,
                   0x20, 6, 0xFD, 0x1B, 2, 0x20, 6, 0xFD, 0x1B, 3, 0x6A, 0x6A, 0xAC, 0x7C, 0x21, 3])
    body += bytes([0x20, 1, 0x41, 16, 0x6A, 0x21, 1, 0x0C, 0, 0x0B, 0x0B, 0x20, 3, 0x0B])

    ex = bytearray([2])
    for name, kind, idx in (("parse_simd", 0x00, 0), ("squid:host_ro", 0x02, 1)):
        nb = name.encode()
        ex += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)
    wasm = tmp / "simd_shuf.wasm"
    wasm.write_bytes(
        b"\0asm\x01\0\0\0"
        + sec(1, bytes([1, 0x60, 1, 0x7E, 1, 0x7E]))
        + sec(3, bytes([1, 0]))
        + sec(5, bytes([2, 0x01, 1, 1, 0x01, 0, 16]))
        + sec(7, bytes(ex))
        + sec(10, bytes([1]) + leb_u32(len(body)) + body)
    )
    drv_c = tmp / "simd_shuf.c"
    drv_c.write_text(r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef int32_t (*BindRoFn)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*UnbindRoFn)(void *, uint32_t);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);
int main(int argc, char **argv) {
    uint8_t buf[65536];
    for (size_t i = 0; i < sizeof(buf); i++) buf[i] = (uint8_t)('0' + ((i * 17u + 3u) % 40u));
    uint64_t first = 0;
    for (int i = 1; i < argc; i++) {
        void *dl = dlopen(argv[i], RTLD_NOW);
        if (!dl) { fprintf(stderr, "dlopen %s: %s\n", argv[i], dlerror()); return 2; }
        NewFn fnew = (NewFn)dlsym(dl, "wtime_aot_new");
        DropFn fdrop = (DropFn)dlsym(dl, "wtime_aot_drop");
        BindRoFn fbind = (BindRoFn)dlsym(dl, "wtime_aot_bind_ro_memory");
        UnbindRoFn funbind = (UnbindRoFn)dlsym(dl, "wtime_aot_unbind_ro_memory");
        CallFn fcall = (CallFn)dlsym(dl, "wtime_aot_call_export");
        uint8_t trap = 0; uint64_t res = 0;
        void *h = fnew(NULL, NULL, 0, &trap);
        if (!h || fbind(h, 1, buf, sizeof(buf)) != 0) return 3;
        if (fcall(h, (const uint8_t *)"parse_simd", 10, (uint64_t)sizeof(buf), &res, &trap) != 0) return 4;
        if (i == 1) first = res;
        else if (res != first) { fprintf(stderr, "mismatch %llu != %llu\n", (unsigned long long)res, (unsigned long long)first); return 5; }
        funbind(h, 1); fdrop(h); dlclose(dl);
    }
    return 0;
}
""")
    drv = tmp / "simd_shuf_drv"
    subprocess.run(["cc", "-O1", "-o", drv, drv_c, "-ldl"], check=True, timeout=60)
    sos = []
    for label, compiler in (("oracle", oracle), ("goose", aot)):
        so = tmp / f"simd_shuf_{label}.so"
        subprocess.run([compiler, wasm, "--backend", "x64", "--cdylib", "-o", so], check=True, timeout=60)
        sos.append(so)
    subprocess.run([drv, *sos], check=True, timeout=60)
    dis = subprocess.check_output(["objdump", "-d", sos[1]], text=True, env=dict(os.environ, LC_ALL="C"))
    for mn in ("pshufb", "pshufd", "palignr", "punpcklbw", "pmovzxbw", "psrldq", "pslldq", "pmaddwd", "pmulld"):
        if f"\t{mn}" not in dis:
            raise AssertionError(f"missing expected in-register SIMD instruction {mn} in Goose x64 output")
    print("In-register x64 SIMD shuffle/swizzle/shift/mul/bitselect parity and codegen checks passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    parser.add_argument("--runner", type=Path, help="Goose wtime-run for the Store admission check")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        for compiler in (args.oracle, args.aot):
            library_probe(tmp, None, compiler.resolve(), None, "x64")
        check(args.reference.resolve(), args.oracle.resolve(), args.aot.resolve(), tmp)
        check_views(args.reference.resolve(), args.oracle.resolve(), args.aot.resolve(), tmp)
        check_host_ro_var_step(args.reference.resolve(), args.oracle.resolve(), args.aot.resolve(), tmp)
        check_simd_shuffle_lowering(args.oracle.resolve(), args.aot.resolve(), tmp)
        if args.runner:
            reference_runner = args.reference / "tools/wtime-component-host/target/debug/wtime-run"
            compare_rejection((reference_runner, args.runner), ["compile", tmp / "ok.wasm",
                              "-o", tmp / "store.cwasm"], "squid:host_rw requires a cdylib", 1)


if __name__ == "__main__":
    main()

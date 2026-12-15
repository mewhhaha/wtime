"""Replay main's C emitter fixtures and native callers through the public CLI."""
import argparse
import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile

from aot_library import between


def fixtures(reference, tmp):
    directory = reference / "tools/wtime-aot/src"
    tests = (directory / "cgen/tests.rs").read_text()
    helpers = (directory / "x64/tests_unit/helpers.rs").read_text()
    source = tmp / "builders.rs"
    source.write_text(between(tests, "fn leb_u32(", "#[test]") + "\nmod shared {\n" +
                      helpers[:helpers.index("pub(crate) fn spectre_bulk_and_scrub_wasm")] + """
}
fn main() {
    std::fs::write("semantics.wasm",sample_c_backend_wasm()).unwrap();
    std::fs::write("barriers.wasm",shared::spectre_mitigations_wasm()).unwrap();
}
""")
    subprocess.run(["rustc", "--edition=2024", "-Adead_code", source, "-o", tmp / "builders"], check=True, timeout=60)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True, timeout=30)
    driver = tmp / "driver.c"
    driver.write_text(between(tests, 'r#"\n#include <stdio.h>', '"#,').split('r#"', 1)[1])
    subprocess.run(["cc", "-O1", "-o", tmp / "driver", driver, "-ldl", "-pthread"],
                   check=True, timeout=60)
    names = tmp / "names.wat"
    names.write_text(r'(module (func (export "\01a") (export "\017") (export "a??=b") (export "éf")))')
    subprocess.run(["wat2wasm", names, "-o", tmp / "names.wasm"], check=True, timeout=30)

    # Guard-page & variable-step host_range fixtures ported from 448c0e2d.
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

    def leb_i32(v):
        out = bytearray()
        while True:
            b = v & 0x7f
            v >>= 7
            if (v == 0 and (b & 0x40) == 0) or (v == -1 and (b & 0x40) != 0):
                out.append(b)
                return bytes(out)
            out.append(b | 0x80)

    def sec(sid, payload):
        return bytes([sid]) + leb_u32(len(payload)) + payload

    def build_guard_wasm(min_pages, max_pages):
        ex = bytearray([5])
        for name, idx in (("load32", 0), ("store32_at", 1), ("grow", 2), ("dead_load", 3), ("load_then_store", 4)):
            nb = name.encode()
            ex += leb_u32(len(nb)) + nb + bytes([0x00]) + leb_u32(idx)
        bodies = [
            bytes([0, 0x20, 0, 0x28, 2, 0, 0x0b]),
            bytes([0, 0x20, 0, 0x41]) + leb_i32(0x12345678) + bytes([0x36, 2, 0, 0x41, 1, 0x0b]),
            bytes([0, 0x20, 0, 0x40, 0, 0x0b]),
            bytes([0, 0x20, 0, 0x28, 2, 0, 0x1a, 0x41]) + leb_i32(77) + bytes([0x0b]),
            bytes([0, 0x20, 0, 0x28, 2, 0, 0x1a, 0x41, 0, 0x41]) + leb_i32(-559038737) + bytes([0x36, 2, 0, 0x41]) + leb_i32(99) + bytes([0x0b]),
        ]
        code = bytearray(leb_u32(len(bodies)))
        for b in bodies:
            code += leb_u32(len(b)) + b
        return (
            b"\0asm\x01\0\0\0"
            + sec(1, bytes([1, 0x60, 1, 0x7f, 1, 0x7f]))
            + sec(3, bytes([5, 0, 0, 0, 0, 0]))
            + sec(5, bytes([1, 0x01, min_pages, max_pages]))
            + sec(7, bytes(ex))
            + sec(10, bytes(code))
        )

    (tmp / "guard1.wasm").write_bytes(build_guard_wasm(1, 3))
    (tmp / "guard0.wasm").write_bytes(build_guard_wasm(0, 2))

    # Variable-step DirectLimit host_range + bounded ctz + scalar i64.load fixture.
    hr_mems = bytes([2, 0x01, 1, 2, 0x01, 0]) + leb_u32(65536)
    hr_ex = bytearray([2])
    for name, kind, idx in (("squid:host_ro", 0x02, 1), ("scan", 0x00, 0)):
        nb = name.encode()
        hr_ex += leb_u32(len(nb)) + nb + bytes([kind]) + leb_u32(idx)
    hr_body = bytes([
        3, 3, 0x7f, 1, 0x7e, 1, 0x7b,
        0x41, ord(";"), 0xfd, 0x0f, 0x21, 5,
        0x02, 0x40, 0x03, 0x40,
        0x20, 1, 0x20, 0, 0x4d, 0x04, 0x40, 0x05, 0x0c, 2, 0x0b,
        0x20, 1, 0xfd, 0x00, 0x40, 1, 0, 0x20, 5, 0xfd, 0x23, 0xfd, 0x64, 0x21, 2,
        0x20, 2, 0x41, 0, 0x46, 0x04, 0x40, 0x0c, 2, 0x0b,
        0x02, 0x40, 0x20, 2, 0x68, 0x21, 3, 0x0b,
        0x20, 4, 0x20, 1, 0x20, 3, 0x6a, 0x41, 1, 0x6a, 0x29, 0x40, 1, 0, 0x7c, 0x21, 4,
        0x20, 1, 0x20, 3, 0x6a, 0x41, 9, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
        0x20, 4, 0x0b,
    ])
    hr_code = bytes([1]) + leb_u32(len(hr_body)) + hr_body
    (tmp / "host_range_var.wasm").write_bytes(
        b"\0asm\x01\0\0\0"
        + sec(1, bytes([1, 0x60, 1, 0x7f, 1, 0x7e]))
        + sec(3, bytes([1, 0]))
        + sec(5, hr_mems)
        + sec(7, bytes(hr_ex))
        + sec(10, hr_code)
    )

    # Vector wt_v128 + static mem0 inbounds fixture (matching 576ad4fb).
    vi_ex = bytearray([3])
    for name, idx in (("inbounds", 0), ("oob", 1), ("simd_ops", 2)):
        nb = name.encode()
        vi_ex += leb_u32(len(nb)) + nb + bytes([0x00]) + leb_u32(idx)
    vi_b0 = (
        bytes([0, 0x20, 0, 0xa7, 0x41, 15, 0x71, 0x41, 3, 0x74, 0x41]) + leb_i32(256)
        + bytes([0x6a, 0x20, 0, 0x37, 3, 0, 0x20, 0, 0xa7, 0x41, 15, 0x71, 0x41, 3, 0x74, 0x41])
        + leb_i32(256) + bytes([0x6a, 0x29, 3, 0, 0x0b])
    )
    vi_b1 = bytes([0, 0x20, 0, 0xa7, 0x41, 15, 0x71, 0x41]) + leb_i32(65536) + bytes([0x6a, 0x29, 3, 0, 0x0b])
    vi_b2 = bytes([
        1, 1, 0x7b,
        0x41, 0, 0x20, 0, 0xa7, 0x36, 2, 0,
        0x41, 0, 0xfd, 0x5c, 2, 0,
        0xfd, 0x0c, *([0x0f] * 16),
        0xfd, 0x4e, 0x22, 1,
        0xfd, 0x53,
        0x20, 1, 0xfd, 0x63, 0x6a,
        0x20, 1, 0xfd, 0x1b, 0, 0x6a,
        0x41, 16, 0x20, 1, 0xfd, 0x5a, 2, 0, 0,
        0x41, 16, 0x28, 2, 0, 0x6a, 0xad, 0x0b,
    ])
    vi_code = bytearray([3])
    for b in (vi_b0, vi_b1, vi_b2):
        vi_code += leb_u32(len(b)) + b
    (tmp / "vec_inbounds.wasm").write_bytes(
        b"\0asm\x01\0\0\0"
        + sec(1, bytes([1, 0x60, 1, 0x7e, 1, 0x7e]))
        + sec(3, bytes([3, 0, 0, 0]))
        + sec(5, bytes([1, 0x01, 1, 2]))
        + sec(7, bytes(vi_ex))
        + sec(10, bytes(vi_code))
    )

    guard_driver_c = tmp / "guard_driver.c"
    guard_driver_c.write_text(r"""#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef void *(*NewFn)(void *, void *, uint64_t, uint8_t *);
typedef void (*DropFn)(void *);
typedef void (*MemFn)(void *, uint8_t **, size_t *);
typedef int32_t (*BindRoFn)(void *, uint32_t, const uint8_t *, size_t);
typedef int32_t (*UnbindRoFn)(void *, uint32_t);
typedef int32_t (*CallFn)(void *, const uint8_t *, size_t, uint64_t, uint64_t *, uint8_t *);

static NewFn g_new;
static DropFn g_drop;
static CallFn g_call;

static int call(void *h, const char *name, uint64_t arg, uint64_t *res, uint8_t *trap) {
    *res = 0; *trap = 0;
    return g_call(h, (const uint8_t *)name, strlen(name), arg, res, trap);
}

static void *thread_worker(void *arg) {
    uint32_t tid = (uint32_t)(uintptr_t)arg;
    uint8_t trap = 0;
    void *h = g_new(NULL, NULL, 0, &trap);
    if (!h) return (void *)1;
    uint64_t res = 0;
    for (uint32_t i = 0; i < 200; i++) {
        uint32_t addr = (tid * 16u) + ((i & 7u) * 4u);
        if (call(h, "store32_at", addr, &res, &trap) != 0 || res != 1) { g_drop(h); return (void *)2; }
        if (call(h, "load32", addr, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) { g_drop(h); return (void *)3; }
        if (call(h, "load32", 65536u + i * 4u, &res, &trap) != 1 || trap != 2) { g_drop(h); return (void *)4; }
    }
    g_drop(h);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc < 4) return 2;
    void *dl1 = dlopen(argv[1], RTLD_NOW);
    if (!dl1) { fprintf(stderr, "dlopen1: %s\n", dlerror()); return 3; }
    g_new = (NewFn)dlsym(dl1, "wtime_aot_new");
    g_drop = (DropFn)dlsym(dl1, "wtime_aot_drop");
    g_call = (CallFn)dlsym(dl1, "wtime_aot_call_export");
    uint8_t trap = 0;
    uint64_t res = 0;
    void *h = g_new(NULL, NULL, 0, &trap);
    if (!h) return 4;

    if (call(h, "store32_at", 65532, &res, &trap) != 0 || res != 1) return 10;
    if (call(h, "load32", 65532, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 11;
    if (call(h, "load32", 65534, &res, &trap) != 1 || trap != 2) return 12;
    if (call(h, "load32", 0x10000000u, &res, &trap) != 1 || trap != 2) return 13;
    if (call(h, "store32_at", 65536, &res, &trap) != 1 || trap != 2) return 14;
    if (call(h, "dead_load", 65536, &res, &trap) != 1 || trap != 2) return 15;
    if (call(h, "dead_load", 0, &res, &trap) != 0 || res != 77) return 16;
    if (call(h, "load_then_store", 65536, &res, &trap) != 1 || trap != 2) return 17;
    if (call(h, "load32", 0, &res, &trap) != 0 || res != 0) return 18;
    if (call(h, "grow", 1, &res, &trap) != 0 || res != 1) return 19;
    if (call(h, "store32_at", 65536, &res, &trap) != 0 || res != 1) return 20;
    if (call(h, "load32", 65536, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 21;
    if (call(h, "load32", 131072, &res, &trap) != 1 || trap != 2) return 22;
    g_drop(h);

    pthread_t th[4];
    for (uintptr_t i = 0; i < 4; i++) {
        if (pthread_create(&th[i], NULL, thread_worker, (void *)i) != 0) return 30;
    }
    for (int i = 0; i < 4; i++) {
        void *ret = NULL;
        pthread_join(th[i], &ret);
        if (ret != NULL) return 31 + (int)(uintptr_t)ret;
    }

    void *dl0 = dlopen(argv[2], RTLD_NOW);
    if (!dl0) { fprintf(stderr, "dlopen0: %s\n", dlerror()); return 40; }
    NewFn new0 = (NewFn)dlsym(dl0, "wtime_aot_new");
    DropFn drop0 = (DropFn)dlsym(dl0, "wtime_aot_drop");
    CallFn call0 = (CallFn)dlsym(dl0, "wtime_aot_call_export");
    void *h0 = new0(NULL, NULL, 0, &trap);
    if (!h0) return 41;
    if (call0(h0, (const uint8_t *)"load32", 6, 0, &res, &trap) != 1 || trap != 2) return 42;
    if (call0(h0, (const uint8_t *)"grow", 4, 1, &res, &trap) != 0 || res != 0) return 43;
    if (call0(h0, (const uint8_t *)"store32_at", 10, 0, &res, &trap) != 0 || res != 1) return 44;
    if (call0(h0, (const uint8_t *)"load32", 6, 0, &res, &trap) != 0 || (uint32_t)res != 0x12345678u) return 45;
    drop0(h0);
    dlclose(dl0);
    dlclose(dl1);

    void *dlhr = dlopen(argv[3], RTLD_NOW);
    if (!dlhr) { fprintf(stderr, "dlopen hr: %s\n", dlerror()); return 50; }
    NewFn hr_new = (NewFn)dlsym(dlhr, "wtime_aot_new");
    DropFn hr_drop = (DropFn)dlsym(dlhr, "wtime_aot_drop");
    MemFn hr_mem = (MemFn)dlsym(dlhr, "wtime_aot_mem_data");
    BindRoFn hr_bind = (BindRoFn)dlsym(dlhr, "wtime_aot_bind_ro_memory");
    UnbindRoFn hr_unbind = (UnbindRoFn)dlsym(dlhr, "wtime_aot_unbind_ro_memory");
    CallFn hr_call = (CallFn)dlsym(dlhr, "wtime_aot_call_export");
    void *hh = hr_new(NULL, NULL, 0, &trap);
    if (!hh) return 51;
    uint8_t *mb = NULL; size_t ml = 0;
    hr_mem(hh, &mb, &ml);
    if (hr_bind(hh, 1, mb + ml + 4096, 64) == 0) return 52;
    uint8_t buf[64];
    memset(buf, 'x', sizeof(buf));
    uint64_t v1 = 10, v2 = 20, v3 = 30;
    memcpy(buf + 0, "ab;", 3); memcpy(buf + 3, &v1, 8);
    memcpy(buf + 11, "cde;", 4); memcpy(buf + 15, &v2, 8);
    memcpy(buf + 23, "f;", 2); memcpy(buf + 25, &v3, 8);
    if (hr_bind(hh, 1, buf, sizeof(buf)) != 0) return 53;
    if (hr_call(hh, (const uint8_t *)"scan", 4, 23, &res, &trap) != 0 || res != 60) return 54;
    if (hr_unbind(hh, 1) != 0) return 55;
    if (hr_bind(hh, 1, buf, 10) != 0) return 56;
    if (hr_call(hh, (const uint8_t *)"scan", 4, 23, &res, &trap) != 1 || trap != 2) return 57;
    hr_unbind(hh, 1);
    hr_drop(hh);
    dlclose(dlhr);

    for (int k = 4; k < argc; k++) {
        void *dlv = dlopen(argv[k], RTLD_NOW);
        if (!dlv) { fprintf(stderr, "dlopen vi: %s\n", dlerror()); return 60; }
        NewFn vnew = (NewFn)dlsym(dlv, "wtime_aot_new");
        DropFn vdrop = (DropFn)dlsym(dlv, "wtime_aot_drop");
        CallFn vcall = (CallFn)dlsym(dlv, "wtime_aot_call_export");
        void *hv = vnew(NULL, NULL, 0, &trap);
        if (!hv) return 61;
        for (uint64_t i = 0; i < 64; i++) {
            uint64_t val = (i * 0x0101010101010101ULL) ^ 0xdeadbeefULL;
            if (vcall(hv, (const uint8_t *)"inbounds", 8, val, &res, &trap) != 0 || res != val) return 62;
        }
        if (vcall(hv, (const uint8_t *)"oob", 3, 0, &res, &trap) != 1 || trap != 2) return 63;
        if (vcall(hv, (const uint8_t *)"simd_ops", 8, 0x12345678ULL, &res, &trap) != 0 || res != 0x04080c11ULL) return 64;
        if (vcall(hv, (const uint8_t *)"simd_ops", 8, 0ULL, &res, &trap) != 0 || res != 0ULL) return 65;
        vdrop(hv);
        dlclose(dlv);
    }
    return 0;
}
""")
    subprocess.run(["cc", "-O1", "-o", tmp / "guard_driver", guard_driver_c, "-ldl", "-pthread"],
                   check=True, timeout=60)


def artifact(path):
    side = Path(str(path) + ".sha256")
    data = path.read_bytes()
    if stat.S_IMODE(path.stat().st_mode) != (0o444 if path.suffix == ".o" else 0o555):
        raise AssertionError(f"unexpected mode for {path}")
    if stat.S_IMODE(side.stat().st_mode) != 0o444:
        raise AssertionError(f"writable digest {side}")
    if len(data) <= 262144:
        if side.read_text().strip() != hashlib.sha256(data).hexdigest():
            raise AssertionError(f"wrong digest for {path}")
    elif not side.read_text().startswith("merkle256k:"):
        raise AssertionError(f"missing Merkle digest for {path}")
    return data


def check(compiler, tmp, goose):
    project = tmp / "generated"
    cache = tmp / "cache with spaces"
    common = ["--backend", "c", "--cdylib"]
    build = [compiler, "build", tmp / "semantics.wasm", *common, "--jobs", "2", "--cache", cache]
    subprocess.run([compiler, tmp / "semantics.wasm", *common, "-o", project], check=True, timeout=60)
    if not (project / "f10_st.h").is_file():
        raise AssertionError("missing outlined function state")
    library = Path(subprocess.check_output(build, text=True, timeout=120).strip())
    image = artifact(library)
    subprocess.run([tmp / "driver", library], check=True, timeout=60)
    objects = list((cache / "c-obj").glob("*.o"))
    if not objects:
        raise AssertionError("missing immutable object cache")
    for obj in objects:
        artifact(obj)
    mapped = tmp / "mapped.so"
    subprocess.run(["cc", "-O2", "-shared", "-fPIC", "-ffp-contract=off", "-DWT_LINEAR_MEMORY_NO_THP",
                    "-o", mapped, *sorted(project.glob("*.c")), "-lm", "-pthread"], check=True, timeout=120)
    subprocess.run([tmp / "driver", mapped, "check-mapping"], check=True, timeout=60)

    probe = subprocess.run(["cc", "-fcf-protection=return", "-Werror", "-x", "c", "-c",
                            "/dev/null", "-o", "/dev/null"], capture_output=True)
    if os.uname().machine == "x86_64" and probe.returncode == 0:
        notes = subprocess.check_output(["readelf", "-n", library], text=True, env=dict(os.environ, LC_ALL="C"))
        if "SHSTK" not in notes:
            raise AssertionError("missing SHSTK property")

    if goose:
        # Force an object cache lookup after invalidating the final artifact.
        old = artifact(objects[0])
        for damaged in (objects[0], library):
            damaged.unlink()
            damaged.write_bytes(b"corrupt")
        rebuilt = Path(subprocess.check_output(build, text=True, timeout=120).strip())
        if rebuilt != library or artifact(rebuilt) != image or artifact(objects[0]) != old:
            raise AssertionError("failed to restore a damaged object or library")

    for enabled in (False, True):
        flags = ["--spectre-mitigations"] if enabled else []
        out = tmp / f"barriers-{enabled}"
        subprocess.run([compiler, tmp / "barriers.wasm", *common, *flags, "-o", out], check=True, timeout=60)
        header = (out / "wtime_aot_rt.h").read_text()
        if header.startswith("#define WT_SPECTRE_MITIGATIONS 1\n") != enabled:
            raise AssertionError("wrong mitigation selection")
        if '#error "WT_SPECTRE_MITIGATIONS requires x86-64 or AArch64 hardware speculation barriers"' not in header:
            raise AssertionError("missing unsupported architecture diagnostic")
        if '#define WT_SPEC_BARRIER() __asm__ __volatile__("" ::: "memory")' in header:
            raise AssertionError("empty mitigation barrier")
        if enabled:
            hardened = subprocess.check_output([compiler, "build", tmp / "barriers.wasm", *common,
                                                *flags, "--cache", cache], text=True, timeout=120)
            artifact(Path(hardened.strip()))

    names = tmp / "names"
    subprocess.run([compiler, tmp / "names.wasm", *common, "-o", names], check=True, timeout=60)
    text = (names / "rt_exports.c").read_text()
    for escaped in [r'"\001a"', r'"\0017"', r'"a\?\?=b"', r'"\303\251f"']:
        if escaped not in text:
            raise AssertionError(f"missing C escape {escaped}")

    # Verify WT_MEM0_MIN_BYTES, --guard-pages, cache key isolation, and variable-step host_range.
    gp_off = tmp / "guard1-off"
    gp_on = tmp / "guard1-on"
    subprocess.run([compiler, tmp / "guard1.wasm", *common, "-o", gp_off], check=True, timeout=60)
    subprocess.run([compiler, tmp / "guard1.wasm", *common, "--guard-pages", "-o", gp_on], check=True, timeout=60)
    h_off = (gp_off / "wtime_aot_rt.h").read_text()
    h_on = (gp_on / "wtime_aot_rt.h").read_text()
    if "#define WT_MEM0_MIN_BYTES 65536ULL\n" not in h_off or "#define WT_GUARD_PAGES 1\n" in h_off:
        raise AssertionError("unexpected default guard header")
    if "#define WT_MEM0_MIN_BYTES 65536ULL\n" not in h_on or "#define WT_GUARD_PAGES 1\n" not in h_on:
        raise AssertionError("missing WT_GUARD_PAGES / WT_MEM0_MIN_BYTES in guard header")

    hr_src_dir = tmp / "hr-src"
    subprocess.run([compiler, tmp / "host_range_var.wasm", *common, "--guard-pages", "-o", hr_src_dir], check=True, timeout=60)
    hr_c = "".join(p.read_text() for p in sorted(hr_src_dir.glob("*.c")))
    if "+24ULL<=n1" not in hr_c and "+ 24ULL <= wt_ro_len_1" not in hr_c:
        raise AssertionError("missing direct-limit +24 host_ro range guard in generated C")

    g1_def = Path(subprocess.check_output([compiler, "build", tmp / "guard1.wasm", *common, "--cache", cache], text=True, timeout=120).strip())
    g1_gp = Path(subprocess.check_output([compiler, "build", tmp / "guard1.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    if g1_def == g1_gp or artifact(g1_def) == artifact(g1_gp):
        raise AssertionError("C --guard-pages must produce a distinct cached artifact")
    g0_gp = Path(subprocess.check_output([compiler, "build", tmp / "guard0.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    hr_gp = Path(subprocess.check_output([compiler, "build", tmp / "host_range_var.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    artifact(g0_gp)
    artifact(hr_gp)

    vi_src_dir = tmp / "vi-src"
    subprocess.run([compiler, tmp / "vec_inbounds.wasm", *common, "--guard-pages", "-o", vi_src_dir], check=True, timeout=60)
    vi_c = "".join(p.read_text() for p in sorted(vi_src_dir.glob("*.c")))
    has_l = "WT_L_INBOUNDS(" in vi_c or "WT_M0_L_INBOUNDS(" in vi_c
    has_s = "WT_S_INBOUNDS(" in vi_c or "WT_M0_S_INBOUNDS(" in vi_c
    if not (has_l and has_s):
        raise AssertionError("missing static mem0 INBOUNDS macros in generated C")
    vi_h = (vi_src_dir / "wtime_aot_rt.h").read_text()
    if "vector_size(16)" not in vi_h:
        raise AssertionError("missing vector wt_v128 typedef in wtime_aot_rt.h")
    vi_def = Path(subprocess.check_output([compiler, "build", tmp / "vec_inbounds.wasm", *common, "--cache", cache], text=True, timeout=120).strip())
    vi_gp = Path(subprocess.check_output([compiler, "build", tmp / "vec_inbounds.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    artifact(vi_def)
    artifact(vi_gp)
    subprocess.run([tmp / "guard_driver", g1_gp, g0_gp, hr_gp, vi_def, vi_gp], check=True, timeout=60)
    print(f"{compiler} passed the original C caller twice, outlining, names, cache, guard-pages, host_range, static-inbounds, vector-v128 and header checks", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    for compiler in (args.oracle, args.aot):
        with tempfile.TemporaryDirectory() as work:
            tmp = Path(work)
            fixtures(args.reference, tmp)
            check(compiler.resolve(), tmp, compiler == args.aot)


if __name__ == "__main__":
    main()

"""Compare x64 target selection, generated instructions and guest entry against the previous compiler."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

ALIASES = {
    2: "generic x86-64-v2",
    3: "x86-64-v3 haswell broadwell skylake alderlake raptorlake znver1 znver3 znver4294967296",
    4: ("x86-64-v4 skylake-avx512 cascadelake cooperlake cannonlake icelake-client icelake-server "
        "tigerlake rocketlake sapphirerapids emeraldrapids graniterapids znver4 znver5"),
}
MODELS = (("Conroe", 1), ("Nehalem", 2), ("Haswell-v4", 3))
WAT = """(module
  (func (export "leading") (param i64) (result i64) local.get 0 i64.clz)
  (func (export "trailing") (param i32) (result i32) local.get 0 i32.ctz)
  (func (export "left") (param i64 i64) (result i64) local.get 0 local.get 1 i64.shl)
  (func (export "signed") (param i32 i32) (result i32) local.get 0 local.get 1 i32.shr_s)
  (func (export "right") (param i32 i32) (result i32) local.get 0 local.get 1 i32.shr_u)
  (func (export "rotate") (param i64) (result i64) local.get 0 i64.const 3 i64.rotr)
  (func (export "choose") (param v128 v128 v128) (result v128)
    local.get 0 local.get 1 local.get 2 v128.bitselect)
  (func (export "_start")
    (if (i64.ne (call 0 (i64.const 0)) (i64.const 64)) (then unreachable))
    (if (i32.ne (call 1 (i32.const 0)) (i32.const 32)) (then unreachable))
    (if (i64.ne (call 2 (i64.const 5) (i64.const 65)) (i64.const 10)) (then unreachable))
    (if (i32.ne (call 3 (i32.const -6) (i32.const 33)) (i32.const -3)) (then unreachable))
    (if (i32.ne (call 4 (i32.const -1) (i32.const 31)) (i32.const 1)) (then unreachable))
    (if (i64.ne (call 5 (i64.const 8)) (i64.const 1)) (then unreachable))
    (if (i32.ne (i32x4.extract_lane 2 (call 6 (v128.const i32x4 0 0 170 0)
          (v128.const i32x4 0 0 85 0) (v128.const i32x4 0 0 15 0)))
          (i32.const 90)) (then unreachable))))"""
DRIVER = r"""
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
int main(int argc, char **argv) {
    void *lib = dlopen(argv[1], RTLD_NOW);
    if (!lib) { fprintf(stderr, "%s\n", dlerror()); return 2; }
    void *(*create)(void *, void *, uint64_t, uint8_t *) = dlsym(lib, "wtime_aot_new");
    int (*call)(void *, const char *, size_t, uint64_t, uint64_t *, uint8_t *) =
        dlsym(lib, "wtime_aot_call_export");
    void (*drop)(void *) = dlsym(lib, "wtime_aot_drop");
    if (!create || !call || !drop) return 3;
    uint8_t trap = 0;
    void *ctx = create(NULL, NULL, 0, &trap);
    if (!ctx) { printf("trap %u\n", trap); return 0; }
    uint64_t value = 0;
    if (call(ctx, "leading", 7, 1, &value, &trap) || value != 63) return 4;
    if (call(ctx, "_start", 6, 0, &value, &trap)) return 5;
    drop(ctx);
    puts("ok");
    return 0;
}
"""


def run(*cmd):
    return subprocess.run(cmd, check=True, capture_output=True, timeout=60, text=True).stdout


def execute(prefix, program, library, driver, supported):
    result = subprocess.run([*prefix, program], capture_output=True, timeout=15, text=True)
    err = "".join(line for line in result.stderr.splitlines(True) if not line.startswith("qemu-x86_64: warning:"))
    expected = (0, "") if supported else (1, "Unsupported CPU ISA\n")
    assert (result.returncode, err) == expected and not result.stdout, (prefix, program, result)
    actual = run(*prefix, driver, library)
    assert actual == ("ok\n" if supported else "trap 22\n"), (prefix, library, actual)


def check(tmp, compiler, wasm, large, driver, qemu):
    cache = tmp / "cache"

    def cached(cpu):
        return Path(run(compiler, "build", wasm, "--backend", "x64", "--cache", cache,
                        "--target-cpu", cpu).strip())

    keys = {}
    for level, aliases in ALIASES.items():
        paths = {cached(cpu) for cpu in aliases.split()}
        assert len(paths) == 1, (compiler, level, paths)
        keys[level] = paths.pop()
    assert len(set(keys.values())) == 3, keys
    native = cached("native")
    host = next(level for level, key in keys.items() if key == native)
    for level, cpu in [(2, "generic"), (3, "x86-64-v3"), (4, "x86-64-v4"), (host, "native")]:
        library = tmp / f"{cpu}.so"
        flags = ["--backend", "x64", "--target-cpu", cpu]
        run(compiler, wasm, *flags, "--cdylib", "-o", library)
        asm = run("objdump", "-d", library)
        for opcode in ("lzcnt", "tzcnt", "shlx", "sarx", "shrx", "vpternlogd"):
            present = re.search(rf"\b{opcode}\b", asm) is not None
            assert present == (level >= (4 if opcode == "vpternlogd" else 3)), (compiler, cpu, opcode)
        # Force the Goose worker path, then check the merged executable independently of the cache.
        program = tmp / f"{cpu}.elf"
        run(compiler, large, *flags, "--jobs", "2", "-o", program)
        program.chmod(0o755)
        execute([], program, library, driver, host >= level)
        execute([], keys[level], library, driver, host >= level)
        if qemu:
            for model, available in MODELS:
                execute([qemu, "-cpu", model], program, library, driver, available >= level)
    print(f"{compiler} selected x64-v{host} for native and matched three ISA profiles")
    return host


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", required=True, type=Path)
    parser.add_argument("--aot", default=Path("build/wtime-aot"), type=Path)
    parser.add_argument("--cc", default="cc", help="C compiler targeting the oldest CPU tested")
    parser.add_argument("--qemu", help="qemu-x86_64 for additional CPU compatibility checks")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        driver = tmp / "driver"
        source = tmp / "driver.c"
        source.write_text(DRIVER)
        run(args.cc, "-o", driver, source, "-ldl")
        wasm, large = tmp / "bits.wasm", tmp / "parallel.wasm"
        for path, text in [(wasm, WAT), (large, WAT[:-1] + "(func)" * 16 + ")")]:
            wat = path.with_suffix(".wat")
            wat.write_text(text)
            run("wat2wasm", wat, "-o", path)
        # Custom section of length 131072, including its empty name.
        with large.open("ab") as out:
            out.write(b"\x00\x80\x80\x08" + bytes(131072))
        results = []
        for i, compiler in enumerate((args.bootstrap, args.aot)):
            folder = tmp / str(i)
            folder.mkdir()
            results.append(check(folder, compiler, wasm, large, driver, args.qemu))
        assert results[0] == results[1], results
        if not args.qemu:
            print("Emulated CPU checks omitted. Supply --qemu qemu-x86_64 to run them.")


if __name__ == "__main__":
    main()

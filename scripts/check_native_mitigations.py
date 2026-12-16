"""Replay main's native mitigation fixtures, cache behavior and ABI transcripts."""
import argparse
from pathlib import Path
import shlex
import struct
import subprocess
import tempfile


def text_segment(image):
    phoff, = struct.unpack_from("<Q", image, 32)
    stride, count = struct.unpack_from("<HH", image, 54)
    for i in range(count):
        kind, flags, offset, _, _, size = struct.unpack_from("<IIQQQQ", image, phoff + i * stride)
        if kind == 1 and flags & 1:
            return image[offset:offset + size]
    raise AssertionError("missing executable PT_LOAD")


def check_code(image, backend, enabled, case):
    code = text_segment(image.read_bytes())
    if backend == "aarch64":
        words = [word for word, in struct.iter_unpack("<I", code)]
        pairs = list(zip(words, words[1:]))
        checks = {"DSB NSH + ISB": (0xd503379f, 0xd5033fdf) in pairs}
        if case == "access":
            checks["CSEL + CSDB"] = any(a & 0xffe00c00 == 0x9a800000 and b == 0xd503229f
                                        for a, b in pairs)
    else:
        checks = {"LFENCE": b"\x0f\xae\xe8" in code}
    for name, present in checks.items():
        if enabled != present:
            raise AssertionError(f"{case} {image} expected {name} enabled={enabled}")


def fixtures(reference, tmp):
    unit = reference / "tools/wtime-aot/src/x64/tests_unit"
    helpers = (unit / "helpers.rs").read_text()
    # Reuse the original byte builders including the register-pressure
    # select test. Stop at the producer-specific compiler calls.
    x64 = (unit / "spectre.rs").read_text()
    arm = (unit.parents[1] / "aarch64/tests_aarch64/hardening.rs").read_text()
    snippets = [
        (x64, "let mem_wasm = wasm_module", "let validated =", "mem_wasm", "fixed-x64"),
        (x64, "let mut f_oob =", "let so_spectre =", "wasm", "select"),
        (arm, "let wasm = crate::x64::tests_unit::wasm_module", "let img =", "wasm", "fixed-aarch64"),
        (arm, "let mut f_oob =", "let img =", "wasm", "dropped"),
    ]
    builders = helpers[:helpers.index("pub(crate) fn build_relaxed_simd_test_wasm")] + """
fn main() {
    std::fs::write("access.wasm", spectre_mitigations_wasm()).unwrap();
    std::fs::write("bulk.wasm", spectre_bulk_and_scrub_wasm()).unwrap();
"""
    for text, begin, end, var, name in snippets:
        start = text.index(begin)
        body = text[start:text.index(end, start)].replace("crate::x64::tests_unit::", "")
        builders += "{\n" + body + f'std::fs::write("{name}.wasm", {var}).unwrap();\n}}\n'
    source = tmp / "builders.rs"
    source.write_text(builders + "}\n")
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "builders"], check=True)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True)


def check_boundaries(args, tmp, compiler):
    # i32.const 123 and 77 are one-byte signed LEBs in the original modules.
    value = {"x64": 0xfffffffb, "aarch64": 0xffffffcd}[args.backend]
    fixed = f"fixed-{args.backend}"
    cases = {fixed: [("run", ptr, value if ptr <= 65532 else -2)
                     for ptr in (0, 65532, 65533, 65536)]}
    if args.backend == "x64":
        calls = []
        for base, fallback in ((10, 999), (200, 998)):
            first = base + 16 if base < 100 else fallback
            second = base + 32 if fallback & 1 else fallback
            total = first + second + sum(fallback * (2*k + 3) for k in range(12))
            calls.append(("sel", fallback << 16 | base, total))
        cases["select"] = calls + [("oob", 0, -2)]
    else:
        cases["dropped"] = [("oob", 0, -2)]
    for name, calls in cases.items():
        script = "".join(f"call {op} {arg:x}\n" for op, arg, _ in calls)
        expected = "NEW_OK\n" + "".join(
            f"CALL 0 {out:016x} 0 0\n" if out >= 0 else f"CALL 1 deadbeefcafebabe {-out} 0\n"
            for _, _, out in calls)
        for enabled in (False, True):
            image = tmp / f"{name}-{int(enabled)}.so"
            flags = ["--spectre-mitigations"] if enabled else []
            subprocess.run([compiler, tmp / f"{name}.wasm", "--backend", args.backend,
                            "--cdylib", "-o", image, *flags], check=True, timeout=90)
            runner = [args.qemu] if args.qemu else []
            actual = subprocess.check_output([*runner, tmp / "driver", image], input=script, text=True, timeout=30)
            if actual != expected:
                raise AssertionError((name, enabled, expected, actual))
            if name == fixed:
                code = text_segment(image.read_bytes())
                mask = b"\x4d\x19\xdb" if args.backend == "x64" else struct.pack("<I", 0xd503229f)
                if (mask in code) != enabled:
                    raise AssertionError(f"{compiler} {name} expected clamping={enabled}")
    print(f"{compiler} {args.backend} matched {2*sum(map(len, cases.values()))} additional boundary calls")


def check(args, tmp, compiler, cache):
    # Input and expected output in x64/tests_unit/spectre.rs. Successful
    # returns are followed by traps on the same live library instance.
    for case, inputs, outputs in (
        ("access", [0, 1, 5, 6, 10000], [0, 8, -4, -3, -2]),
        ("bulk", range(7), [337, 99, -2, -2, -3, -2, -3]),
    ):
        script = "".join(f"call run {value}\n" for value in inputs)
        expected = "NEW_OK\n" + "".join(
            f"CALL 0 {value:016x} 0 0\n" if value >= 0 else f"CALL 1 deadbeefcafebabe {-value} 0\n"
            for value in outputs)
        paths = {}
        for enabled in (False, True, False, True):
            flags = ["--spectre-mitigations"] if enabled else []
            command = [compiler, "build", tmp / f"{case}.wasm", "--backend", args.backend,
                       "--cdylib", "--cache", cache, *flags]
            image = Path(subprocess.check_output(command, text=True, timeout=90).strip())
            if enabled in paths:
                if paths[enabled] != (image, image.stat().st_mtime_ns):
                    raise AssertionError(f"cache entry was rebuilt for {command}")
                continue
            paths[enabled] = image, image.stat().st_mtime_ns
            check_code(image, args.backend, enabled, case)
            runner = [args.qemu] if args.qemu else []
            actual = subprocess.check_output([*runner, tmp / "driver", image], input=script, text=True, timeout=30)
            if actual != expected:
                raise AssertionError(f"{command} expected {expected!r}, got {actual!r}")
        if paths[True][0] == paths[False][0]:
            raise AssertionError(f"cache alias for {compiler} {case}")
    print(f"{compiler} {args.backend} matched 24 calls with mitigations off/on and reused 4 separate artifacts")


def check_standalone(args, tmp):
    # Use a dynamic address so both compilers retain the checked access.
    for wide in (False, True):
        for addr in (65532, 65533):
            ty = "i64" if wide else "i32"
            src = tmp / f"standalone-{ty}-{addr}.wat"
            wasm = src.with_suffix(".wasm")
            src.write_text(f"""(module
                (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
                (memory {"i64" if wide else ""} 1 1)
                (global $address (mut {ty}) ({ty}.const {addr}))
                (func (export "_start")
                    (i32.store (global.get $address) (i32.const 37))
                    (call $exit (i32.load (global.get $address)))))""")
            subprocess.run(["wat2wasm", "--enable-all", src, "-o", wasm], check=True)
            for enabled in (False, True):
                flags = ["--spectre-mitigations"] if enabled else []
                diagnostic = b"Trap: out of bounds\n"
                if args.backend == "aarch64" and not wide and not enabled:
                    diagnostic = b"out of bounds memory access\n"
                expected = (37, b"", b"") if addr == 65532 else (1, b"", diagnostic)
                for compiler in (args.oracle, args.aot):
                    image = src.with_suffix(".elf")
                    subprocess.run([compiler, wasm, "--backend", args.backend, *flags, "-o", image],
                                   check=True, timeout=90)
                    image.chmod(0o700)
                    runner = [args.qemu] if args.qemu else []
                    out = subprocess.run([*runner, image], capture_output=True, timeout=15)
                    observed = out.returncode, out.stdout, out.stderr
                    if expected != observed:
                        raise AssertionError((compiler, wasm, enabled, expected, observed))
    print(f"{args.backend} matched 8 standalone returns and diagnostics on both producers")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--trace", type=Path, required=True, help="check_aot_matrix.py --save directory")
    parser.add_argument("--backend", choices=["x64", "aarch64"], required=True)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--cc", default="cc")
    parser.add_argument("--qemu")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        fixtures(args.reference, tmp)
        check_standalone(args, tmp)
        subprocess.run([*shlex.split(args.cc), "-O1", "-o", tmp / "driver",
                        args.trace / "driver.c", "-ldl", "-lm"], check=True)
        for label, compiler in (("rust", args.oracle), ("goose", args.aot)):
            check(args, tmp, compiler, tmp / label)
            check_boundaries(args, tmp, compiler)


if __name__ == "__main__":
    main()

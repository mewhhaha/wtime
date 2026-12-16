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
    source = tmp / "builders.rs"
    source.write_text(helpers[:helpers.index("pub(crate) fn build_relaxed_simd_test_wasm")] + """
fn main() {
    std::fs::write("access.wasm", spectre_mitigations_wasm()).unwrap();
    std::fs::write("bulk.wasm", spectre_bulk_and_scrub_wasm()).unwrap();
}
""")
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "builders"], check=True)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True)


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
        subprocess.run([*shlex.split(args.cc), "-O1", "-o", tmp / "driver",
                        args.trace / "driver.c", "-ldl", "-lm"], check=True)
        for label, compiler in (("rust", args.oracle), ("goose", args.aot)):
            check(args, tmp, compiler, tmp / label)


if __name__ == "__main__":
    main()

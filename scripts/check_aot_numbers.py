#!/usr/bin/env python3
"""Compare self-contained bootstrap and Goose AOT executables on identical numeric input."""

import argparse
from pathlib import Path
import random
import shutil
import struct
import subprocess
import tempfile


def patterns(width: int, rng: random.Random) -> list[int]:
    # Both sides of the subnormal boundary, exact powers of two, infinities,
    # NaNs and adjacent values. Pass signed decimal integers as raw bits.
    fraction = 52 if width == 64 else 23
    sign = 1 << (width - 1)
    maximum = (1 << (width - fraction - 1)) - 1
    cases = []
    for exp in [0, 1, 2, maximum // 2, maximum - 1, maximum]:
        for offset in [-1, 0, 1]:
            bits = ((exp << fraction) + offset) % sign
            cases.extend([bits, bits - sign])
    cases.extend(rng.randrange(-sign, sign) for _ in range(4096))
    return cases


def compare(tmp: Path, build: Path, bootstrap: Path, width: int, cases: list[int]) -> None:
    wat = tmp / f"numbers{width}.wat"
    wasm = wat.with_suffix(".wasm")
    unpack = "i32.wrap_i64 f32.reinterpret_i32" if width == 32 else "f64.reinterpret_i64"
    wat.write_text(f"""(module
      (import "env" "bench_input" (func $read (result i64)))
      (import "env" "bench_input_f64" (func $decimal (result f64)))
      (import "goose" "print_f{width}" (func $print (param f{width})))
      (import "goose" "print_i64" (func $bits (param i64)))
      (import "goose" "newline" (func $nl))
      (func (export "_start") (local $i i32)
        (loop $next
          call $read {unpack} call $print call $nl
          local.get $i i32.const 1 i32.add local.tee $i
          i32.const {len(cases)} i32.lt_u br_if $next)
        call $decimal i64.reinterpret_f64 call $bits call $nl))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    executables = []
    for name, compiler in [("bootstrap", bootstrap), ("goose", build / "wtime-aot")]:
        exe = tmp / name
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
        executables.append(exe)
    integers = "\n".join(map(str, cases)).encode()
    for data in [b"", b"bad", integers + b"\t -3.25e2\n"]:
        ref, actual = [subprocess.run([exe], input=data, capture_output=True, timeout=30)
                       for exe in executables]
        assert (ref.returncode, ref.stderr) == (actual.returncode, actual.stderr), (ref, actual)
        if data.startswith(integers):
            assert ref.returncode == 0 and len(ref.stdout.splitlines()) == len(cases) + 1
        else:
            assert ref.returncode == 1
        if actual.stdout != ref.stdout:
            pairs = zip(ref.stdout.splitlines(), actual.stdout.splitlines())
            for i, (expected, observed) in enumerate(pairs):
                if observed != expected:
                    case = cases[i] if i < len(cases) else "decimal input"
                    raise AssertionError((width, case, expected, observed))
            raise AssertionError("different output lengths")
    print(f"Matched {len(cases)} f{width} bit patterns, decimal input, EOF and invalid input")


def special_inputs(tmp: Path, build: Path) -> None:
    """Read NaN and infinity by name. Both native backends share the parser."""
    wat = tmp / "special.wat"
    wasm = wat.with_suffix(".wasm")
    wat.write_text("""(module
      (import "env" "bench_input_f64" (func $decimal (result f64)))
      (import "goose" "print_i64" (func $bits (param i64)))
      (import "goose" "newline" (func $nl))
      (func (export "_start")
        call $decimal i64.reinterpret_f64 call $bits call $nl
        call $decimal i64.reinterpret_f64 call $bits call $nl))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    runners = {"x64": []}
    if qemu := shutil.which("qemu-aarch64"):
        runners["aarch64"] = [qemu]
    accepted = ["nan", "NaN", "+nan", "-nan", "inf", "INF", "+inf", "-inf", "infinity", "-Infinity"]
    rejected = ["n", "na", "nanx", "nan1", "i", "in", "infi", "infinit", "infinityx", "-", "+x"]
    for backend, runner in runners.items():
        exe = tmp / f"special-{backend}"
        subprocess.run([build / "wtime-aot", wasm, "--backend", backend, "-o", exe], check=True)

        def run(text: str) -> subprocess.CompletedProcess:
            return subprocess.run([*runner, exe], input=text, capture_output=True, text=True, timeout=30)

        for word in accepted:
            # The number after the word shows that it consumed only its own token.
            # The word also ends the input, with no separator after it.
            for text, values in [(f" {word}\n1.5", [float(word), 1.5]), (f"1.5\t{word}", [1.5, float(word)])]:
                result = run(text)
                bits = [str(struct.unpack("<q", struct.pack("<d", value))[0]) for value in values]
                assert (result.returncode, result.stdout.split()) == (0, bits), (backend, text, result)
        for word in rejected:
            result = run(f"{word} 1.5")
            # ARM64 programs report a failed host call through their exit status only.
            failure = (1, "", "Host: host failure\n") if backend == "x64" else (3, "", "")
            assert (result.returncode, result.stdout, result.stderr) == failure, (backend, word, result)
        print(f"Read {len(accepted)} spellings of NaN and infinity and rejected {len(rejected)} others on {backend}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True, help="bootstrap wtime-aot binary")
    parser.add_argument("--build", type=Path, default=Path("build"))
    args = parser.parse_args()
    rng = random.Random(0x5754494D45)
    with tempfile.TemporaryDirectory() as tmp:
        for width in (32, 64):
            compare(Path(tmp), args.build, args.bootstrap, width, patterns(width, rng))
        special_inputs(Path(tmp), args.build)


if __name__ == "__main__":
    main()

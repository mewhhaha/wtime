"""Run original x64 Library Protocol C drivers against both native producers.

Extract the original Wasm builders into a standalone test-only Rust program.
The C drivers run verbatim, including their C and Rust backend comparisons.
Those two auxiliary libraries are always built by the reference compiler.
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_aarch64 import library_probe


def between(text, first, last):
    start = text.index(first)
    return text[start:text.index(last, start)]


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
        extra = []
        if case in ("abi18", "parity", "stack", "mem64"):
            extra.append(auxiliary(reference, oracle, tmp, files[0], "c"))
        if case == "abi18":
            extra.append(auxiliary(reference, oracle, tmp, files[2], "c"))
        if case in ("parity", "stack"):
            extra.append(auxiliary(reference, oracle, tmp, files[0], "rust"))
        for compiler in (oracle, aot):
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        for compiler in (args.oracle, args.aot):
            library_probe(tmp, None, compiler.resolve(), None, "x64")
        check(args.reference.resolve(), args.oracle.resolve(), args.aot.resolve(), tmp)


if __name__ == "__main__":
    main()

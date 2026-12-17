"""Compile Scriptw JavaScript to WASI, then run Linux x64 executables and Store images."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


def command(argv, data=b"", timeout=120):
    result = subprocess.run(argv, input=data, capture_output=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"{argv} exited {result.returncode}: {result.stderr[:1000]!r}")
    return result


def check_elf(path, kind):
    with path.open("rb") as file:
        header = file.read(20)
        file.seek(-8, os.SEEK_END)
        footer = file.read()
    if (header[:6] != b"\x7fELF\x02\x01" or int.from_bytes(header[16:18], "little") != kind
            or int.from_bytes(header[18:20], "little") != 62):
        raise ValueError(f"{path} is not the expected x64 ELF type {kind}")
    if kind == 3 and footer != b"WTMS0003":
        raise ValueError(f"{path} is missing the Store image trailer")


def execute(argv, vectors):
    for data, expected in vectors:
        result = command(argv, data, timeout=30)
        if result.stderr or result.stdout not in expected:
            raise AssertionError(f"{argv}: stdout={result.stdout[:200]!r}, stderr={result.stderr[:200]!r}")


def cases(tmp, corpus):
    source = tmp / "array.js"
    source.write_text("const a = [1,2,3,4,5].map(x => x*x); print(a.reduce((a,b) => a+b, 0));\n")
    yield source, [(b"", [b"55\n"])]
    source = tmp / "input.mjs"
    source.write_text('import {readByte} from "stdin"; print(readByte() * 2 + 3);\n')
    yield source, [(b"a", [b"197\n"]), (b"3", [b"105\n"])]
    if corpus:
        for panel, count in (("porffor", 41), ("batch", 17)):
            files = sorted((corpus / panel / "scriptw").glob("*/input.js"))
            if len(files) != count:
                raise ValueError(f"Expected {count} {panel} inputs, got {len(files)}")
            for source in files:
                # The live cases print the selected seed and its result together.
                expected = source.with_name("expected.stdout").read_bytes().split(b"\0")
                yield source, [(b"", expected)]


def native_compilers(tmp, wasm, compilers):
    print("Scriptw compiler Wasm SHA-256", hashlib.sha256(wasm.read_bytes()).hexdigest())
    tools = []
    for name, compiler in compilers.items():
        exe = tmp / f"scriptw-{name}"
        command([compiler, wasm, "--backend", "x64", "-o", exe])
        exe.chmod(0o700)
        check_elf(exe, 2)
        tools.append(exe)
    for mode in ("version", "--help"):
        outputs = [command([exe, mode]) for exe in tools]
        if not outputs[0].stdout or outputs[0].stdout != outputs[1].stdout or any(p.stderr for p in outputs):
            raise AssertionError((mode, outputs))
    return tools


def compile_javascript(tools, source, wasm):
    flags = ["--module"] if source.suffix == ".mjs" else []
    runs = [subprocess.run([exe, "--allow-files", source.resolve().parent, "--", "build", "wasi",
                            *flags, source.resolve()], capture_output=True, timeout=120) for exe in tools]
    first, second = runs
    if (first.returncode, first.stdout, first.stderr) != (second.returncode, second.stdout, second.stderr):
        raise AssertionError(f"Native Scriptw compilers disagree on {source}")
    # Goose Scriptw preview 2 lacks the previous compiler CLI's built-in stdin module.
    if (source.name == "input.mjs" and first.returncode == 3 and not first.stdout and
            first.stderr == b"SyntaxError (1:1): cannot resolve module or exported binding\n"):
        print("Matched Scriptw stdin import rejection on both builds. No guest executed.")
        return False
    if first.returncode or first.stderr or not first.stdout.startswith(b"\0asm"):
        raise AssertionError((source, first.returncode, first.stderr[:300]))
    wasm.write_bytes(first.stdout)
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--scriptw", default="scriptw", help="Original Scriptw CLI with compiler-identity")
    mode.add_argument("--compiler-wasm", type=Path, help="Build and compare native Goose Scriptw compilers")
    parser.add_argument("--build", type=Path, default=Path(__file__).resolve().parents[1] / "build")
    parser.add_argument("--bootstrap", type=Path, help="Also compile the same Wasm with the previous compiler wtime-aot")
    parser.add_argument("--corpus", type=Path, help="Scriptw target/peers/fast directory")
    args = parser.parse_args()
    if args.compiler_wasm:
        if not args.bootstrap:
            parser.error("--compiler-wasm requires --bootstrap")
    else:
        identity = json.loads(command([args.scriptw, "compiler-identity"]).stdout)
        print("Scriptw", identity["source_revision"], identity["executable_sha256"])
    compilers = {"goose": args.build / "wtime-aot"}
    if args.bootstrap:
        compilers["previous"] = args.bootstrap
    runner = args.build / "wtime-run"
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        tools = native_compilers(tmp, args.compiler_wasm, compilers) if args.compiler_wasm else None
        executed = 0
        for index, (source, vectors) in enumerate(cases(tmp, args.corpus), 1):
            wasm = tmp / f"{index}.wasm"
            if tools:
                if not compile_javascript(tools, source, wasm):
                    continue
            else:
                command([args.scriptw, "--jobs", "1", "build", "wasi", "--pruning", "static", source, "-o", wasm])
            for hardened in (False, True):
                for name, compiler in compilers.items():
                    build = [compiler, "build", wasm, "--backend", "x64", "--jobs", "1", "--cache", tmp / name]
                    if hardened:
                        build.append("--spectre-mitigations")
                    exe = Path(os.fsdecode(command(build).stdout.strip()))
                    check_elf(exe, 2)
                    execute([exe], vectors)
                    if Path(os.fsdecode(command(build).stdout.strip())) != exe:
                        raise AssertionError(f"Cache path changed for {source}")
                    execute([exe], vectors)
                flags = ["--spectre"] if hardened else []
                image = tmp / f"{index}-{hardened}.cwasm"
                command([runner, "compile", *flags, wasm, "-o", image])
                check_elf(image, 3)
                execute([runner, "--allow-precompiled", *flags, image], vectors)
            executed += 1
            print("PASS", source)
        print(f"{executed} of {index} Scriptw programs passed default and Spectre builds, cache replays and Store execution")


if __name__ == "__main__":
    main()

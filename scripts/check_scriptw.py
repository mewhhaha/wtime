"""Compile Scriptw JavaScript to WASI, then run Linux x64 executables and Store images."""
import argparse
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scriptw", default="scriptw")
    parser.add_argument("--build", type=Path, default=Path(__file__).resolve().parents[1] / "build")
    parser.add_argument("--oracle", type=Path, help="Also compile the same Wasm with Rust wtime-aot")
    parser.add_argument("--corpus", type=Path, help="Scriptw target/peers/fast directory")
    args = parser.parse_args()
    identity = json.loads(command([args.scriptw, "compiler-identity"]).stdout)
    print("Scriptw", identity["source_revision"], identity["executable_sha256"])
    compilers = {"goose": args.build / "wtime-aot"}
    if args.oracle:
        compilers["rust"] = args.oracle
    runner = args.build / "wtime-run"
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        for index, (source, vectors) in enumerate(cases(tmp, args.corpus), 1):
            wasm = tmp / f"{index}.wasm"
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
            print("PASS", source)
        print(f"{index} Scriptw programs passed default and Spectre builds, cache replays and Store execution")


if __name__ == "__main__":
    main()

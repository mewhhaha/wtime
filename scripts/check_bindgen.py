#!/usr/bin/env python3
"""Compare bindgen command results and complete generated Rust source with v0.15.0."""
import argparse
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--bindgen", type=Path, default=Path("build/wtime-bindgen"))
    parser.add_argument("--component-host", type=Path, help="Rust wtime_component_host rlib for compile checks")
    args = parser.parse_args()
    programs = {
        "demo": """package demo:cli@0.1.0;
            world cli-world { export greet: func(name: string) -> string; }""",
        "scalar": """package demo:math;
            world simple { export no-op: func(); export add: func(a: u32, b: s32) -> s32; }""",
        "multi": """world alpha {
                export ratio: func(v: f32, type: f64, store: bool) -> f64;
                export first: func(x: string) -> char;
            }
            world beta {}""",
        "async": "world sample { export start: async func(input: u8); }",
        "imports": """world demo {
            import sum: func(a: u32, b: s32) -> s32;
            import log: func(msg: string);
        }""",
        "async-in": "world demo { import get: async func() -> string; }",
        "interface": """package test:demo@0.1.0;
            interface math { square: func(n: s64) -> s64; }
            world calc { export math; }""",
        "async-interface": """package demo:async@0.1.0;
            interface net { get: async func(path: string) -> string; }
            world app { import net; }""",
        "async-export": """package demo:async@0.1.0;
            interface svc { serve: async func(x: u32) -> u32; }
            world app { export svc; }""",
        "collisions": """world demo {
            export instance: func();
            export request: async func(input: u8);
            export request-async: func(a: u8);
        }""",
        "keywords": """world self {
            export type: func(match: string, gen: bool, self: s64) -> u64;
            export update: func(crate: u8, super: s8, async: u16) -> s16;
        }""",
    }
    options = ["demo.wit", "--world", "cli-world", "--async-exports"]
    cases = [[], ["--help"], ["--version"], ["-V"], ["-h"], ["--bogus"],
             ["--world"], ["--module-prefix"], ["-o"], ["--output"],
             ["demo.wit", "extra.wit"], ["missing.wit"], ["demo.wit", "--world", "missing"],
             ["multi.wit", "--world", "missing"], options, [*options, "-o", "out.rs"],
             ["demo.wit", "--output", "out.rs"], ["demo.wit", "-o", "missing/out.rs"],
             ["demo.wit", "--module-prefix", "demo::api"], ["scalar.wit", "--async-exports"],
             ["multi.wit", "--world", "beta"], ["async.wit", "--guest"],
             ["async-in.wit", "--guest"], ["imports.wit", "--async-imports"],
             ["interface.wit", "--async-exports", "--async-imports"],
             ["async-interface.wit", "--guest"], ["async-export.wit", "--guest"],
             ["scalar.wit", "--module-prefix", "  "],
             *[[name + ".wit"] for name in programs]]
    passed = 0
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for name, source in programs.items():
            (tmp / (name + ".wit")).write_text(source)

        def run(exe, argv):
            output = tmp / "out.rs"
            output.unlink(missing_ok=True)
            result = subprocess.run([exe.resolve(), *argv], cwd=tmp, capture_output=True, timeout=10)
            return result.returncode, result.stdout, result.stderr, output.read_bytes() if output.exists() else b""

        for argv in cases:
            rust, goose = (run(exe, argv) for exe in (args.oracle, args.bindgen))
            if rust == goose and rust[0] in (0, 1, 2):
                if args.component_host and goose[0] == 0 and argv[0].endswith(".wit"):
                    library = args.component_host.resolve(strict=True)
                    source = tmp / "bindings.rs"
                    code = goose[3] or goose[1]
                    if "--module-prefix" in argv:
                        code = b"mod demo { pub use wtime_component_host as api; }\n" + code
                    source.write_bytes(code)
                    subprocess.run(["rustc", "--edition=2024", "-Dwarnings", "--crate-type=lib",
                                    "--emit=metadata", "--extern", f"wtime_component_host={library}",
                                    "-L", f"dependency={library.parent}", "-L", f"dependency={library.parent / 'deps'}", source], cwd=tmp, check=True)
                passed += 1
                continue
            print(argv, "exit", rust[0], goose[0])
            for label, left, right in zip(("stdout", "stderr", "file"), rust[1:], goose[1:]):
                if left != right:
                    offset = next((i for i, (x, y) in enumerate(zip(left, right)) if x != y), min(len(left), len(right)))
                    print(label, offset, left[offset:offset+80], right[offset:offset+80])
    print(f"Matched {passed}/{len(cases)} bindgen comparisons")
    if passed != len(cases):
        raise SystemExit(1)


if __name__ == "__main__":
    main()

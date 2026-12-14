#!/usr/bin/env python3
"""Compare check diagnostics on binary assertions from the pinned Rust conformance parser."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]

# Extract only the inputs. All validation happens via the public CLI of each
# implementation, including its feature selection and diagnostic formatter.
EXTRACT = r"""
fn visit(file: usize, legacy: bool, commands: &mut [D<'_>]) {
    for command in commands {
        if legacy { normalize_legacy(command); }
        let offset = command.span().offset();
        let (kind, module) = match command {
            D::AssertInvalid { module, .. } => ("invalid", module),
            D::AssertMalformed { module, .. } => ("malformed", module),
            D::Thread(thread) => {
                visit(file, legacy, &mut thread.directives);
                continue;
            }
            _ => continue,
        };
        let encoded = match module.encode() {
            Ok(raw) => {
                std::fs::write(format!("{file}-{offset}.wasm"), raw).unwrap();
                "binary"
            }
            Err(_) if kind == "malformed" => "text",
            Err(e) => panic!("file {file} offset {offset}: {e}"),
        };
        println!("{file} {offset} {kind} {encoded}");
    }
}

fn main() {
    for (file, path) in std::env::args().skip(1).enumerate() {
        let source = std::fs::read_to_string(&path).unwrap();
        let mut lexer = wast::lexer::Lexer::new(&source);
        lexer.allow_confusing_unicode(true);
        let buffer = ParseBuffer::new_with_lexer(lexer).unwrap();
        let mut cmds = if source.contains("assert_return_canonical_nan")
            || source.contains("assert_return_arithmetic_nan")
        {
            parser::parse::<LegacyScript<'_>>(&buffer).unwrap().directives
        } else {
            parser::parse::<Wast<'_>>(&buffer).unwrap().directives
        };
        visit(file, path.contains("/mvp/"), &mut cmds);
    }
}
"""


def extractor(reference, tmp):
    result = subprocess.run(["cargo", "build", "--locked", "-p", "wtime-conformance", "-p", "wtime-cli",
                             "--message-format=json"], cwd=reference, stdout=subprocess.PIPE,
                            text=True, check=True)
    records = [json.loads(line) for line in result.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in records if a["reason"] == "compiler-artifact"}
    lib = next(Path(p) for p in targets["wast"]["filenames"] if p.endswith(".rlib"))
    # Reuse the original MVP syntax and normalization, including historical data and elem indices.
    script = (reference / "tools/wtime-conformance/src/script.rs").read_text()
    imports = script[script.index("use wast::{"):script.index("use wtime_runtime::")]
    legacy = script[script.index("mod legacy {"):script.index("type Result<T>")]
    normalize = script[script.index("fn normalize_legacy_wat"):script.index("fn merge(")]
    (tmp / "extract.rs").write_text(imports + legacy + normalize + EXTRACT)
    subprocess.run(["rustc", "--edition=2024", "-Aunused-imports", "extract.rs", "--extern",
                    f"wast={lib}", "-L", f"dependency={lib.parent}"], cwd=tmp, check=True)
    return Path(targets["wtime-cli"]["executable"])


def observe(cli, flags):
    proc = subprocess.run([cli, *flags], capture_output=True, timeout=30)
    return proc.returncode, proc.stdout, proc.stderr


def compare(reference, cli, cache, tmp, native):
    oracle = extractor(reference, tmp)
    files = []
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    for item in lock["files"]:
        if item["path"].endswith(".wast"):
            path = cache / item["path"]
            if hashlib.sha256(path.read_bytes()).hexdigest() != item["sha256"]:
                raise ValueError(f"unlocked spec file {path}")
            files.append(path)
    cases = subprocess.run([tmp / "extract", *files], cwd=tmp, stdout=subprocess.PIPE, text=True, check=True)
    counts = Counter()
    rejections = Counter()
    failures = 0
    native_failures = 0
    for row in cases.stdout.splitlines():
        file, offset, kind, encoding = row.split()
        path = files[int(file)].relative_to(cache)
        if encoding == "text":
            counts["text"] += 1
            continue
        wasm = tmp / f"{file}-{offset}.wasm"
        flags = ["check", wasm]
        if path.parts[0] == "mvp":
            flags = ["--profile", "mvp", *flags]
        expected = observe(oracle, flags)
        actual = observe(cli, flags)
        counts[kind, expected[0]] += 1
        if actual != expected:
            print(f"{path}@{offset}", kind, expected, actual)
            failures += 1
        # The public AOT compiler always uses the current feature profile.
        # A library needs no _start and can therefore test admission directly.
        if native and path.parts[0] != "mvp":
            results = []
            dest = tmp / "invalid.so"
            for compiler in native:
                dest.unlink(missing_ok=True)
                result = observe(compiler, [wasm, "--backend", "x64", "--cdylib", "-o", dest])
                results.append((*result, dest.exists()))
            rejections[results[0][0]] += 1
            if results[0] != results[1] or results[0][-1] or not results[0][2]:
                print(f"{path}@{offset}", "x64", *results)
                native_failures += 1
    # Historical MVP syntax and two stack-switching cases are accepted by
    # current engines. Compare these responses too, including stdout.
    expected_counts = Counter({("invalid", 2): 4055, ("invalid", 0): 3,
                               ("malformed", 2): 1381, ("malformed", 0): 8, "text": 1678})
    if len(files) != 370 or counts != expected_counts:
        raise AssertionError((len(files), counts))
    binaries = counts.total() - counts["text"]
    print(f"Matched {binaries - failures}/{binaries} binary check results across {len(files)} locked scripts")
    print(f"Rust accepted 11 of these binaries. The parser rejected {counts['text']} malformed text cases before encoding.")
    if native:
        if rejections != Counter({1: 3793, 4: 3}):
            raise AssertionError(rejections)
        total = rejections.total()
        print(f"Matched {total - native_failures}/{total} x64 library rejections, excluding the MVP profile")
    if failures or native_failures:
        raise AssertionError(f"{failures} different CLI and {native_failures} different x64 results")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--cli", type=Path, default=ROOT / "build/wtime-cli")
    parser.add_argument("--aot", type=Path, default=ROOT / "build/wtime-aot")
    parser.add_argument("--oracle-aot", type=Path, help="Also compare x64 library diagnostics with this Rust compiler")
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        native = (args.oracle_aot, args.aot) if args.oracle_aot else None
        compare(args.reference, args.cli, args.cache.absolute(), Path(work), native)


if __name__ == "__main__":
    main()

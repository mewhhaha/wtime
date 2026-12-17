#!/usr/bin/env python3
"""Compare Rust p066 workload results, fuel boundaries and full memory images."""
import argparse
import io
from pathlib import Path
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


# Append to the original test module to use its CASES, engine, invocation
# and partial_prepare helpers. Only the default Rust policy is the oracle.
PROBE = r"""
fn report(result: std::result::Result<RunOutcome, (ErrorKind, String)>, image: &[u8]) {
    use std::io::Write;
    match result {
        Err((kind, message)) => println!("ErrorKind.{kind:?} {message}"),
        Ok(RunOutcome::Returned(values)) => match &values[..] {
            [] => println!("ok"),
            [Value::I32(n)] => println!("i32 {n}"),
            _ => panic!(),
        },
        _ => panic!(),
    }
    assert_eq!(image.len(),65536);
    std::io::stdout().write_all(image).unwrap();
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let (bytes, sizes) = CASES[args[1].parse::<usize>().unwrap()];
    assert_eq!(std::fs::read(&args[2]).unwrap(), bytes);
    assert_eq!(args[3..].iter().map(|n| n.parse::<i32>().unwrap()).collect::<Vec<_>>(), sizes);
    let e = engine(0,None);
    let m = e.compile(bytes).unwrap();
    for &size in sizes {
        for _ in 0..5 {
            let mut s = Store::new(&e);
            let i = Linker::new(&e).instantiate(&mut s,&m).unwrap();
            let prepare = function(&s,i,"prepare");
            let run = function(&s,i,"run");
            let input = [Value::I32(size)];
            invoke(&mut s,prepare,&input).unwrap();
            let result = invoke(&mut s,run,&input);
            report(result,&s.read_memory(memory(&s,i),0,65536).unwrap());
        }
    }
    let mut s = Store::new(&e);
    let i = Linker::new(&e).instantiate(&mut s,&m).unwrap();
    let prepare = function(&s,i,"prepare");
    let run = function(&s,i,"run");
    let input = [Value::I32(sizes[0])];
    report(invoke(&mut s,prepare,&input),&s.read_memory(memory(&s,i),0,65536).unwrap());
    report(invoke(&mut s,run,&[]),&s.read_memory(memory(&s,i),0,65536).unwrap());
    s.cancellation_token().cancel();
    report(invoke(&mut s,run,&input),&s.read_memory(memory(&s,i),0,65536).unwrap());
    for fuel in 0..=128 {
        let (result,image) = partial_prepare(bytes,sizes[0],0,fuel);
        report(result,&image);
    }
}
"""


def reference(root, tmp):
    output = subprocess.check_output(
        ["cargo", "test", "--locked", "--test", "performance", "--all-features", "--", "p066::"],
        cwd=root, text=True)
    print(output, end="")
    if "3 passed; 0 failed; 0 ignored;" not in output:
        raise AssertionError("unexpected number of Rust workload tests")
    original = (root / "tests/performance/p066.rs").read_text()
    return compile_probe(root, tmp, original[original.index("use wtime_runtime"):] + PROBE)


def compare(name, sizes, expected, actual):
    labels = [f"size {n}, store {i}" for n in sizes for i in range(5)]
    labels.extend(["prepared", "invalid arguments", "cancelled"])
    labels.extend(f"fuel {n}" for n in range(129))
    changed = 0
    for label in labels:
        a, b = expected.readline(), actual.readline()
        if not a or a != b:
            raise AssertionError(f"{name} {label} Rust {a[:150]!r} Goose {b[:150]!r}")
        left, right = expected.read(65536), actual.read(65536)
        if len(left) != 65536 or len(right) != 65536:
            raise AssertionError(f"{name} {label} incomplete memory image")
        if left != right:
            j = next(i for i in range(65536) if left[i] != right[i])
            raise AssertionError(f"{name} {label} byte {j} Rust {left[j]} Goose {right[j]}")
        if label.startswith("fuel ") and left != bytes([0x5a])*65536:
            changed += 1
    if expected.read() or actual.read():
        raise AssertionError(f"{name} trailing records")
    print(f"{name} matched {len(labels)} results and memory images, {changed} prefixes wrote memory")
    return changed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    fixtures = root / "tests/fixtures/performance/bench_wasm/representative"
    cases = [("parser_hash", [16, 1024, 257]), ("image_filter", [16, 256, 73]), ("graph_bfs", [12, 64, 23])]
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        rust = reference(root, tmp)
        goose = build_test(tmp, "workloads", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        changed = 0
        for index, (name, sizes) in enumerate(cases):
            argv = [fixtures / f"{name}.wasm", *map(str, sizes)]
            expected = subprocess.check_output([rust, str(index), *argv], timeout=60)
            actual = subprocess.check_output([goose, "--allow-files", fixtures, "--", *argv], timeout=60)
            changed += compare(name, sizes, io.BytesIO(expected), io.BytesIO(actual))
        if not changed:
            raise AssertionError("none of the fuel prefixes reached a write")


if __name__ == "__main__":
    main()

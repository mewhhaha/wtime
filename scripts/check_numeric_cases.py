#!/usr/bin/env python3
"""Replay the Rust p061 and p062 integer and float generators on Goose."""
import argparse
from collections import Counter
from pathlib import Path
import struct
import subprocess
import tempfile

import build
from runtime_probe import compile_probe
from test import build_test


# Tap the original invocation before its test helper discards the trap code.
# Record each input and expected output as bits, preserving NaN payloads.
PROBE = r"""
use wtime_runtime::*;
fn bits(v: &Value) -> String {
    match v {
        Value::I32(n) => format!("I32 {}",*n as u32),
        Value::I64(n) => format!("I64 {}",*n as u64),
        Value::F32(n) => format!("F32 {n}"),
        Value::F64(n) => format!("F64 {n}"),
        _ => panic!(),
    }
}
fn record(module: &str, name: &str, args: &[Value], result: Result<RunOutcome>) -> Result<RunOutcome> {
    let line = match &result {
        Ok(RunOutcome::Returned(values)) if values.len()==1 => format!("ValKind.{}",bits(&values[0])),
        Err(e) => format!("ErrorKind.{:?} TrapCode.{:?} {}",e.kind,e.trap_code.unwrap(),e.message),
        _ => panic!(),
    };
    println!("\nCASE {module} {name} {}\t{line}",args.iter().map(bits).collect::<Vec<_>>().join(" "));
    result
}
"""


def capture(root, tmp):
    filters = ["p061_integer_boundaries", "p062_opcode_boundaries", "p062_raw_bits", "p062_trapping"]
    tests = subprocess.check_output(
        ["cargo", "test", "--locked", "--test", "performance", "--all-features", "--", *filters],
        cwd=root, text=True)
    print(tests, end="")
    if "4 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError("unexpected number of numeric controls")
    source = PROBE
    for group, module, function in (("p061", "integer_ops", "normal"), ("p062", "float_ops", "first")):
        original = (root / f"tests/performance/{group}.rs").read_text()
        body = original[original.index("use wtime_runtime"):]
        call = f"decoded.invoke({function}, &args)"
        if body.count(call) != 1:
            raise AssertionError(f"missing numeric generator in {group}")
        body = body.replace(call, f'crate::record("{module}",&name,&args,{call})')
        if group == "p062":
            call = "store.invoke(function, &[input])"
            if body.count(call) != 1:
                raise AssertionError("missing conversion controls")
            body = body.replace(call, f'crate::record("{module}",name,&[input],{call})')
        source += f"mod {group} {{\n{body}\n}}\n"
    exe = compile_probe(root, tmp, source, tests=True)
    output = subprocess.check_output([exe, "--test-threads=1", "--nocapture", *filters],
                                     text=True, timeout=60)
    if "4 passed; 0 failed; 0 ignored;" not in output:
        raise AssertionError("incomplete numeric capture")
    for line in output.splitlines():
        if line.startswith("CASE "):
            inputs, result = line.split("\t")
            _, module, name, *args = inputs.split()
            yield module, name, args, result


def compare(tmp, goose, wasm, records, exports):
    data = bytearray()
    for name, args, _ in records:
        data.extend((len(name), len(args)//2))
        data.extend(name.encode("ascii"))
        for kind, bits in zip(args[::2], args[1::2], strict=True):
            tag = ("I32", "I64", "F32", "F64").index(kind)
            data.extend(struct.pack("<BQ", tag, int(bits)))
    batch = tmp / "inputs.bin"
    batch.write_bytes(data)
    actual = subprocess.check_output([goose, "--allow-files", "/", "--", wasm, batch],
                                     text=True, timeout=60).splitlines()
    if len(set(name for name, _, _ in records)) != exports or len(records) != len(actual):
        raise AssertionError(f"{wasm.stem} incomplete capture or replay, {len(records)} vs {len(actual)}")
    errors = Counter()
    for (name, args, expected), observed in zip(records, actual, strict=True):
        if observed != expected:
            if name not in errors:
                print(f"{name} {args} Rust {expected}, Goose {observed}")
            errors[name] += 1
    print(f"{wasm.stem} {len(actual)} cases across {exports} exports, {sum(errors.values())} differences")
    return sum(errors.values())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    fixtures = root / "tests/fixtures/performance"
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        cases = list(capture(root, tmp))
        goose = build_test(tmp, "numeric_cases", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        errors = 0
        for group, module, count, total in (("p061", "integer_ops", 66, 8448),
                                            ("p062", "float_ops", 70, 15973)):
            records = [(name, inputs, out) for label, name, inputs, out in cases if label == module]
            if len(records) != total:
                raise AssertionError(f"{module} captured {len(records)} of {total} cases")
            errors += compare(tmp, goose, fixtures / group / f"{module}.wasm", records, count)
        if errors:
            raise AssertionError(f"{errors} numeric differences")


if __name__ == "__main__":
    main()

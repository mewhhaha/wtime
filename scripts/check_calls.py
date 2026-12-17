#!/usr/bin/env python3
"""Replay the Rust public call, frame and GC controls on the Goose Store."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_test


# In addition to p029-p034, check the exact ownership and diagnostic contract
# against an unmodified default library. Each Store has a host at slot zero.
LINKS = """
use wtime_runtime::*;
fn main() {
    let e = Engine::new(Config::default()).unwrap();
    let mut a = Store::new(&e);
    let mut b = Store::new(&e);
    let ty = FuncType::new(vec![ValType::I32], vec![ValType::I32]);
    let first = a.create_host_func(ty.clone(), |args| Ok(args.to_vec())).unwrap();
    let second = b.create_host_func(ty, |args| Ok(args.to_vec())).unwrap();
    let wrong = a.invoke(first, &[Value::I64(5)]).unwrap_err();
    assert_eq!((wrong.kind, wrong.message.as_str()), (ErrorKind::Host, "function value type mismatch"));
    let bytes = std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap();
    let module = e.compile(&bytes).unwrap();
    let mut l = Linker::new(&e);
    let missing = l.instantiate(&mut b, &module).unwrap_err();
    assert_eq!((missing.kind, missing.message.as_str()), (ErrorKind::Link, "missing import env.bump"));
    l.define("env", "bump", External::Func(first)).unwrap();
    let duplicate = l.define("env", "bump", External::Func(second)).unwrap_err();
    assert_eq!((duplicate.kind, duplicate.message.as_str()), (ErrorKind::Link, "duplicate definition"));
    let foreign = l.instantiate(&mut b, &module).unwrap_err();
    assert_eq!((foreign.kind, foreign.message.as_str()), (ErrorKind::Host, "foreign or stale handle"));
    let i = l.instantiate(&mut a, &module).unwrap();
    assert_eq!(i.function(&a, 0).unwrap(), first);
    assert_eq!(i.export(&b, "run").unwrap_err().kind, ErrorKind::Host);
    let other = Engine::new(Config::default()).unwrap();
    let mismatch = Linker::new(&other).instantiate(&mut a, &module).unwrap_err();
    assert_eq!((mismatch.kind, mismatch.message.as_str()), (ErrorKind::Link, "engine mismatch"));
    let mut own = Linker::new(&e);
    own.define("unused", "f", External::Func(first)).unwrap();
    own.define("env", "bump", External::Func(second)).unwrap();
    for _ in 0..2 {
        let j = own.instantiate(&mut b, &module).unwrap();
        assert_eq!(j.function(&b, 0).unwrap(), second);
        assert_eq!(i.function(&b, 0).unwrap_err().kind, ErrorKind::Host);
    }
}
"""


def check_links(root, tmp, fixtures):
    result = subprocess.run(["cargo", "build", "--locked", "--lib", "--message-format=json"],
                            cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    artifacts = (json.loads(line) for line in result.stdout.splitlines())
    lib = next(Path(file) for a in artifacts if a["reason"] == "compiler-artifact"
               and a["target"]["name"] == "wtime_runtime" for file in a["filenames"] if file.endswith(".rlib"))
    source = tmp / "links.rs"
    source.write_text(LINKS)
    exe = tmp / "links"
    subprocess.run(["rustc", "--edition=2024", "-o", exe, source, "-L", f"dependency={lib.parent}/deps",
                    "--extern", f"wtime_runtime={lib}"], cwd=root, check=True)
    subprocess.run([exe, fixtures / "performance/frames/import_control.wasm"], check=True, timeout=30)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    tests = subprocess.run(
        ["cargo", "test", "--locked", "--test", "performance", "--all-features", "--",
         "p029::", "p030::", "p031::", "p032::", "p033::", "p034::"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    print(tests.stdout, end="")
    if "30 passed; 0 failed; 0 ignored;" not in tests.stdout:
        raise AssertionError("unexpected number of Rust call tests")
    policies = subprocess.check_output(
        ["cargo", "test", "--locked", "--test", "performance", "--",
         "p057::", "p058::", "p130::", "p131::", "p132::"], cwd=root, text=True,
    )
    print(policies, end="")
    if "5 passed; 0 failed; 0 ignored;" not in policies:
        raise AssertionError("unexpected number of default policy tests")
    controls = subprocess.run(
        ["cargo", "test", "--locked", "--lib", "--", "t007_", "t040_", "t113_", "t109_host_null"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    print(controls.stdout, end="")
    if "14 passed; 0 failed; 0 ignored;" not in controls.stdout:
        raise AssertionError("unexpected number of Rust handle and publication tests")
    fixtures = root / "tests/fixtures"
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        check_links(root, tmp, fixtures)
        exe = build_test(tmp, "calls", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        subprocess.run([exe, "--allow-files", fixtures, "--", fixtures], timeout=90, check=True)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Replay Rust proposal and cross-tier regression cases on the Goose runtime."""
import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from runtime_fixture import capture_test
from test import build_test


def record(name, variable):
    return f'''
    std::fs::write(std::path::PathBuf::from(std::env::var_os("WTIME_MODULES").unwrap())
        .join("{name}.wasm"), &{variable}).unwrap();
'''


def before(source, marker, snippet):
    if source.count(marker) != 1:
        raise AssertionError(f"Rust fixture marker changed: {marker}")
    return source.replace(marker, snippet + marker)


def proposals(source):
    source = before(source, "let one_array_upper =", record("arrays", "wasm") + '''
    std::fs::write(std::path::PathBuf::from(std::env::var_os("WTIME_MODULES").unwrap())
        .join("budget"), (64 * std::mem::size_of::<Value>() + 256).to_string()).unwrap();
''')
    source = before(source, "cfg.limits.fuel = Some(50_000);", record("large", "wasm"))
    return before(source, "cfg.limits.fuel = Some(1_000);", record("spin", "loop_wasm"))


def regressions(source):
    parts = source.split("#[test]")
    if len(parts) != 5:
        raise AssertionError("Rust regression inventory changed")
    for j, (function, snippet) in enumerate((
        ("nested_try_table", record("labels", "wasm")),
        ("caught_host_exception", record("cancel", "wasm")),
        ("imported_tag_typed_null", record("provider", "mod_a") + record("consumer", "mod_b")),
        ("host_tail_call", record("tail", "wasm")),
    ), start=1):
        if not parts[j].lstrip().startswith("fn " + function):
            raise AssertionError(f"expected test {function}")
        parts[j] = before(parts[j], "for policy in active_policies()", snippet)
    return "#[test]".join(parts)


# Reuse the binary generators in three Rust unit tests. Run each complete
# unit test separately since the assertions also inspect private fields.
UNITS = (
    "active_label_budget_and_try_table_catch_sharing",
    "active_local_slot_budget_bounds_recursive_frames_and_allows_tail_calls",
    "branch_handler_releases_local_slots_and_labels",
)


def nested_modules(root):
    lib = (root / "src/lib.rs").read_text()
    functions = []
    for unit, names in zip(UNITS, (
            (("blocks", "block_wasm"), ("catches", "try_wasm")),
            (("rec", "rec_wasm"), ("countdown", "tail_wasm")),
            (("branch", "wasm"),)), strict=True):
        start = lib.index(f"fn {unit}()")
        body = lib[start:lib.index("\n    }", start)]
        chunks = [f"\n#[test] fn capture_{unit}() {{\n"]
        for j, (name, var) in enumerate(names):
            begin = body.index("fn leb(" if j == 0 else f"let mut {var} =")
            end = body.index(";", body.index(f"sec(&mut {var}, 10,", begin)) + 1
            chunks.extend([body[begin:end], record(name, var)])
        functions.append("".join(chunks) + "\n}\n")
    return "".join(functions)


# A block surrounding a loop needs two live labels. Check the byte boundary
# as well as the local-count limit exercised in the upstream regression.
BYTE_LIMIT = r"""
#[test]
fn label_byte_limit() {
    check_boundary("boundary", &body(&[], &[0x02, 0x40, 0x03, 0x40, 0x41, 0, 0x0d, 0, 0x0b, 0x0b]),
                   128, "active control labels limit");
    check_boundary("slots", &body(&[(2, &[0x7f])], &[]), 64, "active local slots limit");
}
fn check_boundary(name: &str, function: &[u8], limit: u64, message: &str) {
    let mut code = vec![1];
    code.extend_from_slice(function);
    let wasm = wasm_mod(&[sec(1, &[1,0x60,0,0]), sec(3, &[1,0]),
        sec(7, &[1,3,b'r',b'u',b'n',0,0]), sec(10, &code)]);
    std::fs::write(std::path::PathBuf::from(std::env::var_os("WTIME_MODULES").unwrap())
        .join(format!("{name}.wasm")), &wasm).unwrap();
    for cap in [limit - 1, limit] {
        let mut cfg = Config::default();
        cfg.limits.max_store_memory_bytes = cap;
        let engine = Engine::new(cfg).unwrap();
        let m = engine.compile(&wasm).unwrap();
        let mut s = Store::new(&engine);
        let inst = Linker::new(&engine).instantiate(&mut s, &m).unwrap();
        let External::Func(f) = inst.export(&s, "run").unwrap() else { panic!() };
        if cap < limit {
            assert_eq!(s.invoke(f,&[]).unwrap_err().message, message);
        } else {
            assert_eq!(s.invoke(f,&[]).unwrap(), RunOutcome::Returned(vec![]));
        }
    }
}
"""


def capture(root, tmp):
    unit = subprocess.run(["cargo", "test", "--locked", "--all-features", "--lib", "--",
                           *UNITS],
                          cwd=root, stdout=subprocess.PIPE, text=True, check=True)
    print(unit.stdout, end="")
    if "3 passed; 0 failed; 0 ignored;" not in unit.stdout:
        raise AssertionError("missing Rust runtime budget tests")
    for name in ("memory-proposals.wasm", "wide.wasm", "feature_profiles/threads.wasm"):
        dest = tmp / "fixtures" / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(root / "tests/fixtures" / name, dest)
    capture_test(root, tmp, "proposals", proposals)
    capture_test(root, tmp, "register_parity_regressions",
                 lambda src: regressions(src) + nested_modules(root) + BYTE_LIMIT)


def replay(tmp, goosew, bootstrap):
    exe = build_test(tmp, "runtime_limits", goosew, bootstrap)
    for case in ("pages", "memory64", "copy", "wide", "arrays", "large", "worker",
                 "labels", "cancel", "typed-null", "tail", "blocks", "catches", "boundary",
                 "rec", "countdown", "branch", "slots"):
        subprocess.run([exe, "--allow-files", "/", "--", tmp, case], timeout=30, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        capture(root, tmp)
        replay(tmp, build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))


if __name__ == "__main__":
    main()

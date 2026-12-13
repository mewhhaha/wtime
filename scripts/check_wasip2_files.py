#!/usr/bin/env python3
"""Compare Preview 2 filesystem re-exports with the Rust v0.15.0 component host."""

import argparse
import difflib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

import build
from test import ROOT, test_preview2_files


# Extend the upstream filesystem test in a disposable copy. Reuse its
# component builder, linker, temporary mount, Store and preopen handle.
PROBE = r"""
    use ComponentVal as V;
    fs::write(std::env::var("FIXTURE").unwrap(), build_wasi_p2_reexport_component()).unwrap();
    let pre = V::Own(preopen_h);
    let flag = V::flags_u32;
    let text = |s: &str| V::String(s.into());
    let call = |store: &mut Store<WasiHostCtx>, op: &str, args: &[V]| {
        let name = format!("[method]descriptor.{op}");
        let v = inst.call_interface(store, WASI_FILESYSTEM_TYPES, &name, args).unwrap().unwrap();
        match &v {
            V::Result(Err(Some(err))) => {
                let V::Enum { discriminant, .. } = **err else { panic!() };
                println!("trace {name} code {discriminant}");
            }
            V::Result(Ok(Some(x))) => match &**x {
                V::Tuple(pair) => {
                    let bytes = pair[0].as_bytes().unwrap();
                    let V::Bool(eof) = pair[1] else { panic!() };
                    println!("trace {name} {} {}", u8::from(eof), std::str::from_utf8(&bytes).unwrap());
                }
                V::U64(n) => println!("trace {name} {n}"),
                V::Own(_) => (),
                _ => panic!("{name} unexpected result {x:?}"),
            },
            V::Bool(same) => println!("trace {name} {}", u8::from(*same)),
            V::Result(Ok(None)) => (),
            _ => panic!("{name} unexpected result {v:?}"),
        }
        v
    };
    let own = |v| {
        let V::Result(Ok(Some(x))) = v else { panic!() };
        *x
    };
    let stream_error = |store: &mut Store<WasiHostCtx>, name: &str, args: &[V]| {
        let v = inst.call_interface(&mut *store, WASI_IO_STREAMS, name, args).unwrap().unwrap();
        let V::Result(Err(Some(f))) = v else { panic!() };
        let V::Variant { discriminant: 0, payload: Some(err), .. } = *f else { panic!() };
        let code = inst.call_interface(store, WASI_FILESYSTEM_TYPES, "filesystem-error-code", &[*err]).unwrap();
        let Some(V::Option(Some(x))) = code else { panic!() };
        let V::Enum { discriminant, .. } = *x else { panic!() };
        println!("trace filesystem-error-code code {discriminant}");
    };
    let orig = text("orig.txt");
    let sym = text("sym");
    call(&mut store, "link-at", &[pre.clone(), flag(0), orig.clone(), pre.clone(), text("linked.txt")]);
    call(&mut store, "link-at", &[pre.clone(), flag(0), orig.clone(), pre.clone(), text("../escape_link.txt")]);
    let file = own(call(&mut store, "open-at", &[pre.clone(), flag(0), orig.clone(), flag(0), flag(19)]));
    call(&mut store, "write", &[file.clone(), V::bytes(b"XYZ"), V::U64(3)]);
    for (n,off) in [(7,1), (30,10), (0,13), (10,13), (1,u64::MAX)] {
        call(&mut store, "read", &[file.clone(), V::U64(n), V::U64(off)]);
    }
    call(&mut store, "read", &[pre.clone(), V::U64(1), V::U64(0)]);
    call(&mut store, "symlink-at", &[pre.clone(), orig.clone(), sym.clone()]);
    let ts = V::variant(2, "timestamp", Some(V::Record(vec![
        ("seconds".into(), V::U64(1700000123)), ("nanoseconds".into(), V::U32(0)),
    ])));
    let before = fs::metadata(dir.join("orig.txt")).unwrap().modified().unwrap();
    call(&mut store, "set-times-at", &[pre.clone(), flag(0), sym.clone(), ts.clone(), ts]);
    let after = fs::symlink_metadata(dir.join("sym")).unwrap().modified().unwrap();
    assert_eq!(before, fs::metadata(dir.join("orig.txt")).unwrap().modified().unwrap());
    println!("trace symlink-mtime {}", after.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
    call(&mut store, "link-at", &[pre.clone(), flag(1), sym, pre.clone(), text("via")]);
    let alias = own(call(&mut store, "open-at", &[pre.clone(), flag(0), text("via"), flag(0), flag(1)]));
    call(&mut store, "is-same-object", &[file.clone(), alias.clone()]);
    call(&mut store, "is-same-object", &[file.clone(), pre.clone()]);
    call(&mut store, "write", &[alias.clone(), V::bytes(b"x"), V::U64(0)]);
    for op in ["sync","sync-data"] { call(&mut store, op, &[alias.clone()]); }
    call(&mut store, "set-size", &[alias.clone(), V::U64(0)]);
    call(&mut store, "read-directory", &[file.clone()]);
    call(&mut store, "advise", &[pre.clone(), V::U64(0), V::U64(0), V::enum_val(1,"sequential")]);
    call(&mut store, "open-at", &[pre.clone(), flag(0), text("dir"), flag(3), flag(1)]);
    call(&mut store, "open-at", &[pre.clone(), flag(0), orig, flag(2), flag(1)]);
    let ws = own(call(&mut store, "write-via-stream", &[alias.clone(), V::U64(0)]));
    let V::Own(handle) = alias else { panic!() };
    inst.drop_resource(&mut store, handle).unwrap();
    stream_error(&mut store, "[method]output-stream.blocking-write-and-flush", &[ws, V::bytes(b"x")]);
    std::os::unix::fs::symlink(dir.join("orig.txt"), dir.join("absolute")).unwrap();
    call(&mut store, "readlink-at", &[pre.clone(), text("absolute")]);
    let rs = own(call(&mut store, "read-via-stream", &[file, V::U64(u64::MAX)]));
    stream_error(&mut store, "[method]input-stream.blocking-read", &[rs, V::U64(1)]);
    fs::remove_dir_all(&dir).unwrap();
}
"""


def reference_trace(root, tmp):
    result = subprocess.run(
        ["cargo", "test", "--locked", "--test", "native_component", "--no-run", "--message-format=json"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    artifacts = [json.loads(line) for line in result.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    names = ["wasi_p2_filesystem_link_at", "native_wasi_p2_env", "wasi_p2_owned_fd_guard",
             "wasi_p2_derived_streams", "wasi_p2_output_stream_enforces",
             "wasi_p2_open_at_succeeds_at_exact_handle_limit_and_does_not_leak_fd_on_retptr_trap"]
    tests = subprocess.check_output([targets["native_component"]["executable"], *names], cwd=root, text=True)
    if f"{len(names)} passed; 0 failed; 0 ignored" not in tests:
        raise AssertionError(tests)

    src = (root / "tests/native_component.rs").read_text()
    start = src.index("fn wasi_p2_filesystem_link_at_set_times_at_advise_and_requested_write_sync()")
    setup = src[start:src.index("// 1. `link-at`", start)]
    source = tmp / "files.rs"
    source.write_text(src + "\n#[test]\n" + setup.replace("fn wasi_p2_filesystem_link_at_set_times_at_advise_and_requested_write_sync()", "fn compare_files()") + PROBE)
    fixture = tmp / "filesystem.wasm"
    env = {**os.environ, "CARGO_BIN_EXE_wtime-run": targets["wtime-run"]["executable"],
           "CARGO_PKG_VERSION": "0.15.0", "FIXTURE": str(fixture)}
    exe = tmp / "reference"
    command = ["rustc", "--edition=2024", "--test", source, "-o", exe]
    for name in ("wtime_aot_host", "wtime_component_host"):
        lib = next(Path(p) for p in targets[name]["filenames"] if p.endswith(".rlib"))
        command.extend(["-L", f"dependency={lib.parent}", "--extern", f"{name}={lib}"])
    subprocess.run(command, cwd=root, env=env, check=True)
    output = subprocess.check_output([exe, "--exact", "compare_files", "--nocapture"], cwd=root, env=env, text=True)
    if fixture.read_bytes() != (ROOT / "tests/fixtures/wasi/filesystem.wasm").read_bytes():
        raise AssertionError("Rust re-export fixture changed")
    return [line for line in output.splitlines() if line.startswith("trace ")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "tools/wtime-component-host"
    src = (root / "src/wasi_p2.rs").read_text()
    exports = set(re.findall(r'"(\[method\](?:descriptor|directory-entry-stream)\.[^"]+|filesystem-error-code|get-directories)"', src))
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        expected = reference_trace(root, tmp)
        lines = test_preview2_files(tmp, build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        covered = {line.removeprefix("called ") for line in lines if line.startswith("called ")}
        if exports != covered:
            raise AssertionError(f"unmatched methods {exports ^ covered}")
        actual = [line for line in lines if line.startswith("trace ")]
        if len(expected) != 22 or actual != expected:
            raise AssertionError("\n".join(difflib.unified_diff(expected, actual, "Rust", "Goose")) or f"{len(expected)} observations")
        print(f"Matched {len(expected)} filesystem results and exercised all {len(exports)} filesystem functions")


if __name__ == "__main__":
    main()

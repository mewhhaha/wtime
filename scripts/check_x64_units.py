"""Replay original x64 unit test driver calls against Goose ABI 8 libraries.

Instrument a temporary Rust checkout. Preserve the Rust tests and assertions.
Compare the same native driver transcripts including effects on host callbacks.
This does not compare the internal Rust optimization and register allocator IR.
"""
import argparse
from collections import Counter, defaultdict
import ctypes
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests/fixtures/aot"


def capture(source, work, trace):
    scratch = work / "reference"
    scratch.mkdir(exist_ok=True)
    trace.mkdir(exist_ok=True)
    for file in ("Cargo.toml", "Cargo.lock"):
        shutil.copyfile(source / file, scratch / file)
    ignore = shutil.ignore_patterns("target", ".git")
    shutil.copytree(source / "crates", scratch / "crates", ignore=ignore)
    crate = scratch / "tools/wtime-aot"
    shutil.copytree(source / "tools/wtime-aot", crate, ignore=ignore)

    # Redirect the upstream developer's local fixture path in the temporary copy.
    probe = crate / "src/x64/tests_unit/gc_store.rs"
    source_text = probe.read_text()
    start = source_text.index("    let dir = std::path::Path::new(", source_text.index("fn x64_store_probe_scriptw_real_r_and_p()"))
    end = source_text.index("    let (_, isa)", start)
    probe.write_text(source_text[:start] +
                     '    let dir = std::path::PathBuf::from(std::env::var_os("WTIME_SCRIPTW").unwrap());\n' +
                     source_text[end:])

    def hook(path, old, new):
        code = path.read_text()
        if code.count(old) != 1:
            raise RuntimeError(f"Rust AOT entry changed in {path}")
        path.write_text(code.replace(old, new))
    hook(crate/"src/x64/compile/mod.rs", "        Ok(res) => res,", (FIXTURES / "capture_units.rs.in").read_text())
    hook(crate/"src/x64/tests_oracle/helpers.rs", "    ORACLE_DRIVER\n        .get_or_init", '''
    // The test runner is serialized, so identify the driver invocation
    // even if two tests generated identical libraries.
    let trace = std::path::PathBuf::from(std::env::var_os("WTIME_TRACE_DIR").unwrap());
    fs::write(trace.join("active"), std::thread::current().name().unwrap()).unwrap();
    ORACLE_DRIVER
        .get_or_init''')
    hook(crate/"src/x64/tests_oracle/helpers.rs","            Some(OracleDriver { _dir: root, bin })",'''
            let base = std::path::PathBuf::from(std::env::var_os("WTIME_TRACE_DIR").unwrap());
            fs::copy(&bin,base.join("driver")).unwrap();
            let bin = base.join("record");
            Some(OracleDriver { _dir: root, bin })''')
    shutil.copyfile(FIXTURES / "record_unit.py", trace / "record")
    (trace/"record").chmod(0o700)
    env = dict(os.environ, WTIME_TRACE_DIR=str(trace), WTIME_AOT_REQUIRE_NATIVE_TESTS="1",
               CARGO_TARGET_DIR=str(work / "target"))
    subprocess.run(["cargo", "test", "--locked", "--lib", "x64::tests_unit::",
                    "--", "--test-threads=1"], cwd=crate, env=env, check=True, timeout=1800)


def fixture(work, fault):
    src = ROOT / "src"
    if fault:
        # Match the cfg(test) GuestStack fault in the Rust code generator.
        # Keep the error path, mapping, cleanup and driver unmodified.
        src = work / "fault-src"
        shutil.copytree(ROOT / "src", src)
        library = src / "aot/x64_library.goose"
        code = library.read_text()
        site = "x64_mprotect_rw(a,uncommitted); // guest stack"
        if code.count(site) != 1:
            raise RuntimeError("guest stack commitment site changed")
        library.write_text(code.replace(site, "x64_jmp(a,uncommitted);"))
    elf = work / ("fault" if fault else "inline")
    return build_helper(src / "test_inline_library.goose", elf, "262144")


def build_helper(source, elf, pages):
    wasm = elf.with_suffix(".wasm")
    subprocess.run([build.find_goosew(None), source, "--target", "wasm-direct",
                    "--wasm-memory64", "--wasm-max-pages", pages, "-O2", "-o", wasm], check=True)
    subprocess.run([build.find_prev_wtime_aot(None), wasm, "--backend", "x64", "-o", elf], check=True)
    elf.chmod(0o700)
    return elf


def replay(trace, compiler, work):
    # Multiple cold and warm compiles may produce the same image. Never
    # guess the module or its options from a filename or compilation order.
    images = defaultdict(set)
    for image in sorted(trace.glob("image-*")):
        key = (image / "test").read_text(), (image / "library.so").read_bytes()
        images[key].add(((image / "guest.wasm").read_bytes(), (image / "flags").read_text(),
                         (image / "bindings").read_bytes(), (image / "fault").read_text()))
    hits = Counter()
    helpers = {}
    total = 0
    for case in sorted(trace.glob("call-*")):
        test = (case / "test").read_text()
        matches = images[test, (case / "library.so").read_bytes()]
        if len(matches) != 1:
            raise RuntimeError(f"{test} has {len(matches)} matching compiler inputs")
        (raw, flags, bindings, fault), = matches
        module = work / "unit.wasm"
        module.write_bytes(raw)
        library = work / "out.so"
        library.unlink(missing_ok=True)
        if bindings or fault != "None":
            fail_stack = fault == "FailMprotectAt(GuestStack)"
            if fail_stack:
                assert not bindings and flags == "--target-cpu x86-64-v2 --spectre-mitigations"
            else:
                assert bindings and fault == "None" and flags == "--target-cpu x86-64-v2"
            if fail_stack not in helpers:
                helpers[fail_stack] = fixture(work, fail_stack)
            specs = work / "bindings"
            specs.write_bytes(bindings)
            cmd = [helpers[fail_stack], "--allow-files", "/", "--", module, specs, library]
        else:
            cmd = [compiler, module, "--backend", "x64", "--cdylib", *flags.split(), "-o", library]
        subprocess.run(cmd, check=True, timeout=60)
        data = (case / "input").read_bytes()
        try:
            result = subprocess.run([trace / "driver", library], input=data, capture_output=True, timeout=30)
        except subprocess.TimeoutExpired as exc:
            raise RuntimeError(f"{test} {flags} timed out") from exc
        expected = (case / "expected").read_bytes()
        if result.returncode or result.stdout != expected:
            raise AssertionError((test, flags, result.returncode, result.stderr[:240],
                                  result.stdout[:240], expected[:240]))
        hits[test] += data.count(b"call ")
        total += 1
    if len(hits) < 25 or helpers.keys() != {True, False}:
        raise RuntimeError(f"Incomplete x64 unit replay, got {len(hits)} tests and {list(helpers)} fixtures")
    print(f"{len(hits)} x64 unit tests, {total} native sequences and {sum(hits.values())} calls matched")
    return hits


GAME = "x64::tests_unit::admission::verify_ir_and_alloc_pass_on_unopt_and_opt_for_gdev_if_present"
SCRIPTW = "x64::tests_unit::gc_store::x64_store_probe_scriptw_real_r_and_p"
INPUTS = ("tiny.wasm", "smoke.wasm", "smoke.wasm.runtime.wasm")


def inspect_store(image, reader):
    lib = ctypes.CDLL(str(image))
    desc = (ctypes.c_uint64 * 12)()
    lib.wt_store_get_desc.restype = None
    lib.wt_store_get_desc(desc)
    assert desc[0] & 0xffffffff == 5 and desc[6] and desc[7]
    metadata = image.with_suffix(".meta")
    metadata.write_bytes(ctypes.string_at(desc[6], desc[7]))
    return subprocess.check_output([reader, metadata], text=True).strip()


def external(work, compiler, scriptw, game):
    """Run opt-in tests with real inputs and compare their public outputs."""
    crate = work / "reference/tools/wtime-aot"
    target = work / "target"
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    paired = {}

    def ignored(test, trace):
        trace.mkdir()
        result = subprocess.run(["cargo", "test", "--locked", "--lib", test, "--",
                                 "--exact", "--ignored", "--nocapture"], cwd=crate,
                                check=True, timeout=1800, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True,
                                env=dict(env, WTIME_TRACE_DIR=str(trace)))
        if "1 passed;" not in result.stdout:
            raise RuntimeError(f"No ignored Rust test ran for {test}")
        return result.stdout.splitlines()

    if game:
        guest = work / "gdev/.pen/runtime/game.wasm"
        guest.parent.mkdir(parents=True)
        shutil.copyfile(game, guest)
        trace = work / "game"
        ignored(GAME, trace)
        # Without the external file the Rust test quietly returns success.
        images = list(trace.glob("image-*"))
        if len(images) != 2 or any((i / "guest.wasm").read_bytes() != guest.read_bytes()
                                   or (i / "test").read_text() != GAME for i in images):
            raise RuntimeError("gdev test did not compile the supplied input twice")
        outputs = []
        for jobs in ("1", "8"):
            out = work / f"game-{jobs}.so"
            subprocess.run([compiler, guest, "--backend", "x64", "--cdylib", "--target-cpu",
                            "x86-64-v3", "--jobs", jobs, "-o", out], check=True, timeout=1800)
            outputs.append(out.read_bytes())
        if not outputs[0] or outputs[0] != outputs[1]:
            raise AssertionError("gdev output differs by compiler thread count")
        print(f"gdev deterministic with one and eight workers ({len(outputs[0])} bytes)")
        paired[GAME] = "gdev-determinism"
    else:
        print("Skipped gdev opt-in test (supply --game)")

    if scriptw and all((scriptw / name).is_file() for name in INPUTS):
        env["WTIME_SCRIPTW"] = str(scriptw)
        lines = ignored(SCRIPTW, work / "scriptw")
        subprocess.run(["cargo", "build", "--locked", "--lib"], env=env, cwd=crate, check=True)
        reader = work / "read-meta"
        subprocess.run(["rustc", "--edition", "2024", FIXTURES / "store_counts.rs", "--extern",
                        f"wtime_aot={target}/debug/libwtime_aot.rlib", "-L",
                        f"dependency={target}/debug/deps", "-o", reader], check=True)
        producer = build_helper(ROOT / "src/test_store_compile.goose", work / "store", "1048576")
        for name in INPUTS:
            image = work / f"{name}.so"
            subprocess.run([producer, "--allow-files", "/", "--", scriptw / name, image],
                           check=True, timeout=1800)
            counts = inspect_store(image, reader)
            if not any(line.startswith(f"[{name}] ") and line.endswith(" | " + counts) for line in lines):
                raise AssertionError((name, counts, lines[-12:]))
            print(f"Matched {name} via Rust Store metadata decoder, {counts}")
        paired[SCRIPTW] = "scriptw-store-metadata"
    else:
        print("Skipped Scriptw metadata test (requires all three files including tiny.wasm)")
    return paired


def compare(reference, compiler, scriptw=None, game=None):
    with tempfile.TemporaryDirectory() as td:
        work = Path(td)
        trace = work / "traces"
        capture(reference, work, trace)
        return replay(trace, compiler, work), external(work, compiler, scriptw, game)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--aot", type=Path, default=ROOT / "build/wtime-aot")
    parser.add_argument("--scriptw-dir", type=Path)
    parser.add_argument("--game", type=Path, help="gdev game.wasm")
    args = parser.parse_args()
    compare(args.reference.resolve(), args.aot.resolve(),
            args.scriptw_dir.resolve() if args.scriptw_dir else None, args.game)

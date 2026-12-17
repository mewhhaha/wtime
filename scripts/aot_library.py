"""Shared Library Protocol fixtures for the native AOT test adapters."""
import ctypes
from pathlib import Path
import subprocess


def compile_numeric(compiler, tmp, stem, source, backend="c"):
    src = tmp / (stem + ".wat")
    wasm = tmp / (stem + ".wasm")
    src.write_text(source)
    subprocess.run(["wat2wasm", "--enable-all", src, "-o", wasm], check=True)
    lib = subprocess.check_output([compiler, "build", wasm, "--backend", backend, "--cdylib",
                                   "--cache", tmp / "numeric-cache"], text=True, timeout=120).strip()
    api = ctypes.CDLL(lib)
    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    api.wtime_aot_new.argtypes = [ptr, ptr, word, ctypes.POINTER(byte)]
    api.wtime_aot_new.restype = ptr
    api.wtime_aot_call_export.argtypes = [ptr, ctypes.c_char_p, ctypes.c_size_t, word,
                                          ctypes.POINTER(word), ctypes.POINTER(byte)]
    api.wtime_aot_drop.argtypes = [ptr]
    api.wtime_aot_drop.restype = None
    return api


def call_export(api, ctx, name, value):
    answer, trap = ctypes.c_uint64(), ctypes.c_uint8()
    status = api.wtime_aot_call_export(ctx, name, len(name), value,
                                       ctypes.byref(answer), ctypes.byref(trap))
    return status, trap.value if status else answer.value


def check_protocol(library):
    """Compare the full defined dynamic symbol table, even when cross-compiling."""
    expected = {"wtime_aot_" + name for name in (
        "abi_version", "active_allocate", "active_get_global", "active_mem_data", "active_reset",
        "bind_ro_memory", "bind_rw_memory", "call_allocate", "call_export", "call_finish_invocation",
        "call_pure_worker", "call_reset", "drop", "get_global", "import_count", "import_name",
        "mem_data", "mem_grow", "new", "set_global", "trap_message", "unbind_ro_memory", "unbind_rw_memory",
    )}
    table = subprocess.check_output(["readelf", "--dyn-syms", "--wide", library], text=True)
    names = set()
    for line in table.splitlines():
        fields = line.split()
        if len(fields) >= 8 and fields[4] in ("GLOBAL", "WEAK") and fields[6] != "UND":
            names.add(fields[7])
    if names != expected:
        raise RuntimeError(f"{library} missing {sorted(expected - names)}, unexpected {sorted(names - expected)}")


def between(text, first, last):
    start = text.index(first)
    return text[start:text.index(last, start)]


def host_ro_inputs(reference, tmp, env=None):
    """Reuse main's two Wasm builders, reference scans and Library Protocol transcripts."""
    src = reference / "tools/wtime-aot/src/x64"
    helpers = (src / "tests_unit/helpers.rs").read_text()
    tests = (src / "tests_unit/optimization.rs").read_text()
    layout = (src / "layout.rs").read_text()
    oracle = (src / "tests_oracle/helpers.rs").read_text()
    driver = tmp / "scan_driver.c"
    driver.write_text(between(oracle, 'const ORACLE_DRIVER_C: &str = r#"', '"#;').split('r#"', 1)[1])
    subprocess.run(["cc", "-O1", "-o", tmp / "scan_driver", driver, "-ldl", "-lm"], env=env, check=True, timeout=60)

    pieces = [helpers[:helpers.index("pub(crate)")], "mod x64 {"]
    for name in ("TRAP_OOB", "TRAP_UNREACHABLE"):
        pieces.append(between(layout, "pub const " + name + ":", ";") + ";")
    pieces += ["}", "fn main() {"]
    for name, prefix in (("scan", "host_ro_variable_step"), ("scan_join", "host_ro_multi_exit")):
        test = tests[tests.index("fn " + prefix):].split("\n#[test]", 1)[0]
        # Replace the private compiler calls with files for the two public
        # CLIs. Keep the arguments, reference arithmetic and full stdout,
        # including the sentinel in the result slot of a trapping call.
        expected = between(test, "String::from_utf8_lossy(&out.stdout),", "\n        );").split("\n", 1)[1]
        pieces += ["{", between(test, "let body:", "let val ="),
                   f'std::fs::write("{name}.wasm", wasm).unwrap();',
                   between(test, "let mut ro =", "#[cfg("),
                   between(test, "let pack =", "let root ="),
                   between(test, "let cmds =", "\n        child"),
                   f'std::fs::write("{name}.input", cmds).unwrap();',
                   f'std::fs::write("{name}.stdout", {expected}).unwrap();', "}"]
    pieces.append("}")
    source = tmp / "scans.rs"
    source.write_text("\n".join(pieces))
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "scans"], check=True, timeout=60)
    subprocess.run([tmp / "scans"], cwd=tmp, check=True, timeout=30)


def replay_host_ro(tmp, wasm, so, qemu=None):
    command = [tmp / "scan_driver", so]
    if qemu:
        command.insert(0, qemu)
    commands = wasm.with_suffix(".input").read_bytes()
    expected = wasm.with_suffix(".stdout").read_bytes()
    got = subprocess.check_output(command, input=commands, timeout=60)
    if got != expected:
        raise AssertionError(f"{wasm.name} {so}: expected {expected!r}, got {got!r}")


def library_probe(tmp, env, compiler, qemu, backend="aarch64"):
    """Link the same C client directly to each producer's shared object."""
    fixtures = Path(__file__).resolve().parents[1] / "tests/fixtures/aot"
    wasm = tmp / "library.wasm"
    subprocess.run(["wat2wasm", fixtures / "library.wat", "-o", wasm], env=env, check=True)
    subprocess.run([compiler, wasm, "--backend", backend, "--cdylib", "-o", tmp / "libcase.so"],
                   env=env, check=True, timeout=60)
    check_protocol(tmp / "libcase.so")
    driver = tmp / "client"
    subprocess.run(["cc", fixtures / "library.c", f"-L{tmp}", "-lcase", f"-Wl,-rpath,{tmp}", "-o", driver],
                   env=env, check=True, timeout=120)
    command = [qemu, driver] if qemu else [driver]
    subprocess.run(command, env=env, check=True, timeout=60)
    print("All 18 core Library Protocol functions passed the linked C probe", flush=True)


def source_library_probe(tmp, compiler, backend, reference, goose):
    """Run the same C client on source backends, retaining both main regressions."""
    fixtures = Path(__file__).resolve().parents[1] / "tests/fixtures/aot"
    original = (fixtures / "library.wat").read_text()
    # Main's source backends reject passive segments. Preserve the client
    # contract (first read returns A, second traps) using a per-handle cursor.
    passive = between(original, '  (data $d', '  (func (export "load')
    active = """  (data (i32.const 0) "A")
  (global $cursor (mut i32) (i32.const 0))
  (func (export "init") (result i32)
    global.get $cursor i32.load8_u
    i32.const 65536 global.set $cursor)
"""
    for kind, text in (("passive", original), ("active", original.replace(passive, active))):
        work = tmp / f"protocol-{kind}"
        work.mkdir()
        wat, wasm = work / "library.wat", work / "library.wasm"
        wat.write_text(text)
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        cmd = [compiler, "build", wasm, "--backend", backend, "--cdylib", "--jobs", "2",
               "--cache", work / "cache", "--rt", reference / "tools/wtime-aot/rt"]
        build = subprocess.run(cmd, text=True, capture_output=True, timeout=180)
        if build.returncode:
            if not goose and kind == "passive" and "unsupported instruction 0xfc08" in build.stderr:
                print(f"XFAIL main {backend} rejects memory.init", flush=True)
                continue
            raise RuntimeError(f"{cmd} failed with {build.returncode}: {build.stderr}")
        library = Path(build.stdout.strip()).resolve(strict=True)
        check_protocol(library)
        client = work / "client"
        subprocess.run(["cc", fixtures / "library.c", library, f"-Wl,-rpath,{library.parent}",
                        "-o", client], check=True, timeout=120)
        result = subprocess.run([client], capture_output=True, text=True, timeout=60)
        if (not goose and kind == "active" and result.returncode == 1
                and result.stderr.startswith("callback observed 100, expected 101\n")
                and 'failed !wtime_aot_call_export(h, "call_cb"' in result.stderr):
            print(f"XFAIL main {backend} callback observed 100 instead of 101", flush=True)
            continue
        if result.returncode or result.stderr:
            raise RuntimeError(f"{client} failed with {result.returncode}: {result.stderr}")
        print(f"{compiler} {backend} {kind} passed the linked C probe", flush=True)


def view_cases(reference, tmp, *, arm=False, env=None):
    directory = reference / "tools/wtime-aot/src/x64"
    src = (directory / "tests_abi_faults.rs").read_text()
    helpers = (directory / "tests_unit/helpers.rs").read_text()
    rw = (directory / "tests_abi_faults/host_rw.rs").read_text()
    codegen = (directory.parent / "codegen/tests.rs").read_text()
    fixture = between(codegen, "fn host_views_fixture()", "#[cfg")
    pieces = [helpers[:helpers.index("pub(crate)")],
              between(rw, "const COPY_DIRS:", "#[test]"),
              between(rw, "fn admission_module(", "#[test]"),
              fixture.replace("use crate::x64::tests_unit::{", "use crate::{"),
              "fn main() {", 'std::fs::write("extended.wasm",host_views_fixture()).unwrap();']
    for case, function, start, end in [
        ("ro", "cdylib_host_ro_", "let push_sec =", "let err_x64 ="),
        ("worker", "cdylib_call_pure_worker_", "let mut imp_p =", "let x64_bytes ="),
    ]:
        test = src[src.index("fn " + function):]
        chunk = between(test, start, end)
        pieces += ["{", chunk, f'std::fs::write("{case}.wasm", wasm).unwrap();']
        if case == "ro":
            pieces.append('std::fs::write("bad-store.wasm",bad_store_wasm).unwrap();')
        pieces.append("}")
        driver = between(test, 'const DRIVER_C: &str = r#"', '"#;').split('r#"', 1)[1]
        if arm:
            # The original mains launch all x64 and C variants. Keep the
            # entire run_one body and invoke it once per ARM64 artifact.
            code, marker, _ = driver.partition("int main(")
            if not marker or "static int run_one(" not in code:
                raise RuntimeError(f"Unexpected {case} driver")
            driver = code + 'int main(int argc, char **argv) { return run_one(argv[1], "ARM64"); }\n'
        (tmp / f"{case}.c").write_text(driver)
    pieces += ['std::fs::write("rw.wasm",bindings_module()).unwrap();',
               between(rw, "let roles =", "let cold ="),
               between(rw, "let passive:", "    compile_wasm_to_x64_so(&ok"),
               'std::fs::write("ok.wasm",ok).unwrap();',
               '''let mut index = 0;
               let mut reject = |bad: Vec<u8>, reason: &str| {
                   index += 1;
                   std::fs::write(format!("bad-{index}.wasm"),bad).unwrap();
                   println!("{} {}", index, reason);
               };''',
               between(rw, "for mem in [1, 2]", "let store = X64CompileOptions"), "}"]
    source = tmp / "views.rs"
    source.write_text("\n".join(pieces).replace("super::tests_unit::", ""))
    subprocess.run(["rustc", "--edition=2024", source, "-o", tmp / "views"], check=True, timeout=60)
    rejected = subprocess.check_output([tmp / "views"], cwd=tmp, text=True, timeout=30)
    for case in ("ro", "worker", "rw"):
        driver = directory / "tests_abi_faults/host_rw_driver.c" if case == "rw" else tmp / (case + ".c")
        subprocess.run(["cc", "-O1", "-o", tmp / case, driver, "-ldl", "-pthread"], env=env, check=True, timeout=90)
    return [("store", "cannot be mutated"), *(line.split(" ", 1) for line in rejected.splitlines())]


def compare_rejection(programs, args, reason, status):
    results = []
    for compiler in programs:
        result = subprocess.run([compiler, *args], capture_output=True, text=True, timeout=60)
        if result.returncode != status or reason not in result.stderr:
            raise RuntimeError(f"{compiler} {args} expected {status}/{reason!r}, got {result.returncode}/{result.stderr!r}")
        results.append((result.stdout, result.stderr))
    if results[0] != results[1]:
        raise RuntimeError(f"{args} outputs differ: {results}")


def extended_views(reference, tmp, compiler, backend, *, env=None, qemu=None):
    """Run the original extended-load and concurrent worker caller on another backend."""
    guest = tmp / "extended.wasm"
    flags = [guest, "--backend", backend, "--cdylib"]
    if backend in ("c", "rust"):
        path = subprocess.check_output([compiler, "build", *flags, "--cache", tmp / "cache",
                                        "--rt", reference / "tools/wtime-aot/rt"], text=True, timeout=300)
        library = Path(path.strip()).resolve(strict=True)
    else:
        library = tmp / "extended.so"
        subprocess.run([compiler, *flags, "-o", library], env=env, check=True, timeout=60)
    driver = reference / "tools/wtime-aot/src/codegen/host_views_driver.c"
    client = tmp / "extended-client"
    subprocess.run(["cc", driver, library, "-pthread", "-o", client], env=env, check=True, timeout=120)
    subprocess.run([qemu, client] if qemu else [client], env=env, check=True, timeout=60)
    print(f"{compiler} {backend} passed 12 extended SIMD loads and concurrent worker calls", flush=True)

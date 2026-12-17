"""Check Linux shared libraries against v0.15.0's unchanged C99 client and public header."""
import argparse
import ctypes as c
import gzip
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib

from release_versions import GOOSE_VERSION, RUST_VERSIONS, lifecycle_output

import build

from check_component_commands import FIXTURE, REVISION, frame_cases, variations
from check_native_scalars import Bytes, bindings, message
from check_run_original import dependencies

ROOT = Path(__file__).resolve().parents[1]
CASE = "c99_smoke_program_compiles_links_and_executes_core_wasip1_and_wasip2"
HTTP_CASE = "c_api_http_server_serves_live_requests_and_shuts_down_cleanly"
UNIT_CASES = (
    "defensive_null_and_invalid_input_checks",
    "rejects_impossible_c_lengths_without_ub_or_abort",
    "wasi_stdio_streams_and_fuel_configure_independently",
    "linker_error_pooling_and_http_null_and_error_guards",
)
LIBRARY = "libwtime_c_api.so"


def header_names(header):
    text = re.sub(r"/\*.*?\*/", "", header.read_text(), flags=re.S)
    return set(re.findall(r"\b(wtime_\w+)\s*\(", text))


def inventory(header, source):
    api = header_names(header)
    client = source.read_text().split('const C_SMOKE_PROGRAM: &str = r#"', 1)[1].split('"#;', 1)[0]
    used = set(re.findall(r"\b(wtime_\w+)\s*\(", client))
    if len(api) != 77 or len(used) != 71 or not used <= api:
        raise RuntimeError(f"Unexpected v0.15.0 inventory: {len(api)} declarations, {len(used)} calls")
    return api, used


def extern_bindings(tmp, implementation, names):
    # The live HTTP test directly imports functions from the Rust rlib.
    # Compile a declarations-only crate so the unchanged test resolves
    # every such call from the shared library under test instead.
    functions = []
    for name in sorted(names):
        signature = re.search(r'pub (?:unsafe )?extern "C" (fn ' + name + r'\([^{}]*?)\s*\{', implementation)
        if not signature:
            raise RuntimeError(f"No public C signature for {name}")
        functions.append("pub " + signature[1] + ";")
    declarations = "\n".join(functions)
    types = implementation[implementation.index("pub type wtime_host_callback_t"):
                           implementation.index("struct HostUserData")]
    types += implementation[implementation.index("pub const WTIME_I32"):
                            implementation.index("// ---", implementation.index("pub struct wtime_wasi_result_t"))]
    opaque = re.findall(r"pub struct (wtime_\w+_t) \{", implementation[:implementation.index("struct HostUserData")])
    bindings = tmp / "bindings.rs"
    bindings.write_text(
        "#![allow(non_camel_case_types)]\nuse std::ffi::{c_char, c_void};\n"
        + "".join(f"#[repr(C)] pub struct {name} {{ _private: [u8; 0] }}\n" for name in opaque)
        + types
        + '#[link(name="wtime_c_api")] unsafe extern "C" {\n' + declarations + "\n}\n"
    )
    output = tmp / "libbindings.rlib"
    subprocess.run(["rustc", "--edition", "2024", "--crate-name", "wtime_c_api", "--crate-type",
                    "rlib", bindings, "-o", output], check=True)
    return output


def build_config(dest, goosew, bootstrap, *, arm_store=False):
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as cache:
        build.build_c_library(build.find_goosew(goosew), build.find_prev_wtime_aot(bootstrap),
                              "-O2", Path(cache), dest / LIBRARY,
                              entrypoint=str(ROOT / "tests/fixtures/c-api/config.goose"), arm_store=arm_store)


def private_config(tmp, host, implementation, libs, goosew, bootstrap, config_library):
    # Reuse the pinned test's operations, expected values and enum types.
    # Only the read of a private Rust field needs an adapter.
    name = "wasi_stdio_streams_and_fuel_configure_independently"
    original = subprocess.run(["cargo", "test", "--locked", "--lib", name], cwd=host,
                              check=True, stdout=subprocess.PIPE, text=True, timeout=180)
    assert f"test tests::{name} ... ok" in original.stdout, original.stdout
    start = implementation.index("let cfg = wtime_wasi_config_new();", implementation.index(f"fn {name}("))
    end = implementation.index("wtime_wasi_config_delete(cfg);", start) + len("wtime_wasi_config_delete(cfg);")
    body = implementation[start:end]
    assert body.count("assert_eq!((*cfg).") == 25
    modes = implementation[implementation.rindex("#[derive", 0, implementation.index("enum StdinMode")):
                           implementation.index("/// Reusable WASI sandbox configuration")]
    fixture = ROOT / "tests/fixtures/c-api"
    adapter = (fixture / "config.rs.in").read_text()
    source = tmp / "config.rs"
    source.write_text(adapter + modes + "\nfn main() { unsafe {\n" +
                      body.replace("(*cfg).", "read_config(cfg).") + "\n} }\n")
    stage = tmp / "config"
    if config_library:
        stage.mkdir()
        (stage / LIBRARY).symlink_to(config_library.resolve(strict=True))
    else:
        build_config(stage, goosew, bootstrap)
    command = ["rustc", "--edition", "2024", source, "-o", stage / "client",
               "-L", f"dependency={libs['wtime_component_host'].parent}", "-L", f"native={stage}"]
    for lib in ("wtime_c_api", "wtime_component_host"):
        command.extend(["--extern", f"{lib}={libs[lib]}"])
    subprocess.run(command, cwd=host, check=True, timeout=180)
    subprocess.run([stage / "client"], env=dict(os.environ, LD_LIBRARY_PATH=str(stage)),
                   check=True, timeout=30)
    print("Goose passed 25/25 private WASI config assertions via test-only accessors")


def unit_client(tmp, implementation):
    # Private Rust struct fields have no ABI. Keep the public operations in
    # their original order. Test observable stream results in command.c.
    unit = implementation[implementation.index("mod tests {"):]
    unit, omitted = re.subn(r"^ +assert_eq!\(\(\*cfg\)\..*?;\n", "", unit, flags=re.M)
    if unit.count("#[test]") != len(UNIT_CASES) or omitted != 25:
        raise RuntimeError("Unexpected C library unit tests")
    print(f"Four unit tests adapted for the shared ABI, {omitted} private field assertions run separately")
    # Rust Vec storage cannot be handed to a foreign allocator. Obtain the
    # same five bytes from the library under test via its own WASI output.
    code = r"""
mod abi_tests {
    use wtime_c_api::*;
    use std::{ffi::{c_char, c_void, CStr, CString}, ptr, sync::atomic::Ordering};
    static EMPTY_CSTR: &[u8] = b"\0";
    unsafe fn vec_to_wtime_bytes(bytes: Vec<u8>) -> wtime_bytes_t {
        let wasm = super::build_wasi_p1_hello_wasm(std::str::from_utf8(&bytes).unwrap(), 0);
        let mut err = ptr::null_mut();
        unsafe {
            let engine = wtime_engine_new(ptr::null(), &mut err);
            assert!(err.is_null() && !engine.is_null());
            let module = wtime_module_new(engine, wasm.as_ptr(), wasm.len(), &mut err);
            assert!(err.is_null() && !module.is_null());
            let mut out: wtime_wasi_result_t = std::mem::zeroed();
            assert!(wtime_run_wasi_p1(engine, module, ptr::null(), &mut out).is_null());
            wtime_module_delete(module);
            wtime_engine_delete(engine);
            assert_eq!(out.stdout_bytes.len, bytes.len());
            assert_eq!(std::slice::from_raw_parts(out.stdout_bytes.data, bytes.len()), bytes);
            wtime_bytes_delete(&mut out.stderr_bytes);
            out.stdout_bytes
        }
    }
"""
    (tmp / "abi_tests.rs").write_text(code + unit + "\n}\n")


def check_scalar(library):
    clib = c.CDLL(str(library))
    clib.wtime_aot_abi_version.restype = c.c_uint32
    clib.wtime_abi_version.restype = c.c_int32
    assert clib.wtime_aot_abi_version() == 8
    assert clib.wtime_abi_version() == 1
    # Exercise the scalar embedding interface beyond the version symbols.
    add = bytes.fromhex("0061736d0100000001070160027f7f017f030201000707010361646400000a09010700200020016a0b")
    clib.wtime_module_compile.restype = c.c_int64
    clib.wtime_scalar_instance_new.argtypes = [c.c_int64]
    clib.wtime_scalar_instance_new.restype = c.c_int64
    clib.wtime_call_i32_2.argtypes = [c.c_int64, c.c_int32, c.c_int32]
    clib.wtime_buf_len.restype = c.c_int64
    clib.wtime_buf_clear()
    for b in add:
        clib.wtime_buf_push(b)
    assert clib.wtime_buf_len() == len(add)
    assert clib.wtime_module_validate() == 0
    module = clib.wtime_module_compile()
    assert module >= 0
    instance = clib.wtime_scalar_instance_new(module)
    assert instance >= 0
    clib.wtime_name_clear()
    for b in b"add":
        clib.wtime_name_push(b)
    assert clib.wtime_call_i32_2(instance, 21, 21) == 42
    assert clib.wtime_call_i32_2(instance, -2, 1) == -1


def check_exports(library, api):
    symbols = subprocess.check_output(["nm", "-D", "--defined-only", library], text=True)
    names = {line.split()[-1] for line in symbols.splitlines() if line.strip()}
    if names != api:
        raise RuntimeError(f"{library} missing {sorted(api - names)}, unexpected {sorted(names - api)}")


def check(tmp, executable, label, library, api, used):
    check_exports(library, api)
    print(f"{label} exports exactly {len(api)} header names including all {len(used)} client references",
          flush=True)

    # locate_or_build_cdylib looks beside current_exe first. The temporary
    # manifest directory has no src/lib.rs or Cargo.toml, so a stale library
    # cannot be silently replaced by a Rust build.
    deps = tmp / label / "deps"
    deps.mkdir(parents=True)
    (deps / LIBRARY).symlink_to(library)
    runner = deps / "client"
    runner.hardlink_to(executable)
    env = dict(os.environ, WTIME_REQUIRE_C_API_TESTS="1", LD_LIBRARY_PATH=str(deps))
    passed = True
    for case in (CASE, HTTP_CASE, *(f"abi_tests::tests::{name}" for name in UNIT_CASES)):
        result = subprocess.run([runner, "--exact", case], env=env, cwd=tmp,
                                capture_output=True, timeout=180, text=True)
        ok = result.returncode == 0 and "1 passed" in result.stdout
        print(f"{label} {case} {'passed' if ok else 'failed'}", flush=True)
        if not ok:
            passed = False
            print(result.stdout, result.stderr)
    return passed


def compare_core(tmp, source, libraries, build_client=None):
    # Reuse the original fixture builder, all assertions from sections
    # 0, 1 and 1c, and the same public header. Add file exchange points
    # and compare the precise balance in addition to the original check.
    src = source.read_text()
    fixture = tmp / "fixture.rs"
    fixture.write_text(
        'const CORE_WASM_HEADER: &[u8] = b"\\0asm\\x01\\0\\0\\0";\n'
        + src[src.index("fn push_u32"):src.index("/// Minimal WASI Preview 2", src.index("fn build_core_host_import_wasm"))]
        + 'fn main() { std::fs::write("math.wasm", build_core_math_wasm()).unwrap(); '
        + 'std::fs::write("host.wasm", build_core_host_import_wasm()).unwrap(); }\n'
    )
    subprocess.run(["rustc", "--edition", "2024", fixture], cwd=tmp, check=True)
    subprocess.run([tmp / ("fixture.exe" if os.name == "nt" else "fixture")], cwd=tmp, check=True)
    client = src.split('const C_SMOKE_PROGRAM: &str = r#"', 1)[1].split('"#;', 1)[0]
    client = (client[:client.index("    /* 2.")] +
              client[client.index("    /* 6."):client.index("    /* 7.")] +
              client[client.index("    wtime_engine_delete(pool_engine);"):])
    print("Selected C99 sections 0 through 1c and 6. Filtered WASI, components and HTTP.")
    snapshot = "    wtime_snapshot_delete(snap);"
    if client.count(snapshot) != 1:
        raise RuntimeError("Unexpected snapshot fixture format")
    client = client.replace(snapshot, snapshot + """
    FILE *snap_file = fopen(argv[3], "wb");
    assert(snap_file && fwrite(snap_bytes.data, 1, snap_bytes.len, snap_file) == snap_bytes.len);
    assert(!fclose(snap_file));
    if (strcmp(argv[4], "-") != 0) {
        size_t n = 0;
        uint8_t *foreign = read_file_all(argv[4], &n);
        assert(n == snap_bytes.len && !memcmp(foreign, snap_bytes.data, n));
        memcpy(snap_bytes.data, foreign, n);
        free(foreign);
    }
""")
    load = "wtime_module_new(engine, core_bytes, core_len, &err)"
    emit = "assert(err == NULL && mod_cwasm.data != NULL && mod_cwasm.len > 0);"
    balance = "assert(err == NULL && fuel_after < fuel_before);"
    for marker in (load, emit, balance):
        if client.count(marker) != 1:
            raise RuntimeError(f"Unexpected C99 test format at {marker}")
    client = client.replace(load, 'strstr(core_path, ".cwasm") ? '
                            'wtime_module_deserialize(engine, core_bytes, core_len, &err) : ' + load)
    client = client.replace(emit, emit + """
    FILE *file = fopen(argv[2], "wb");
    assert(file && fwrite(mod_cwasm.data, 1, mod_cwasm.len, file) == mod_cwasm.len);
    assert(!fclose(file));
""")
    client = client.replace(balance, balance + '\n    printf("fuel=%llu\\n", (unsigned long long)fuel_after);')
    client = client.replace("wtime_error_delete(err);",
                            'puts(wtime_error_message(err)); wtime_error_delete(err);')
    (tmp / "core.c").write_text(client)

    clients = {}

    def exercise(label, path, output, other="-"):
        # Only pass native images just produced in this temporary directory.
        result = subprocess.run([clients[label], path, output, label + ".snap", other, "host.wasm", "-"], cwd=tmp,
                                text=True, capture_output=True, timeout=30)
        if result.returncode:
            raise RuntimeError(f"{label} failed on {path} (status {result.returncode}): "
                               f"{result.stdout!r} {result.stderr!r}")
        # The reader reports its own library version for raw and exchanged modules.
        # Keep every preceding byte, including fuel and the trap diagnostics.
        body, marker, version = result.stdout.rpartition("C_API_SMOKE_OK:")
        versions = RUST_VERSIONS if label == "Rust" else (GOOSE_VERSION,)
        if not marker or version not in [v + "\n" for v in versions]:
            raise RuntimeError(f"{label} unexpected C client footer: {result.stdout!r}")
        return body, result.stderr

    reference = None
    for label, library in libraries.items():
        if build_client:
            clients[label] = build_client(tmp, label, tmp / "core.c", library)
        else:
            subprocess.run(["cc", "-std=c99", "-Iinclude", "core.c", library, "-lm", "-o", label],
                           cwd=tmp, check=True)
            clients[label] = tmp / label
        result = exercise(label, "math.wasm", label + ".cwasm")
        (tmp / (label + ".snap")).rename(tmp / (label + ".original"))
        print(f"{label} raw module passed, {result[0].splitlines()[0]}")
        if reference is None:
            reference = result
        elif reference != result:
            raise RuntimeError(f"{label} raw module differs from Rust: {result} vs {reference}")
    for producer in libraries:
        for reader in libraries:
            result = exercise(reader, producer + ".cwasm", "roundtrip.cwasm", producer + ".original")
            if result != reference:
                raise RuntimeError(f"{producer} to {reader} differs from Rust: {result} vs {reference}")
            print(f"{producer} to {reader} core module and identical snapshot passed, {result[0].splitlines()[0]}")


class WasiResult(c.Structure):
    _fields_ = [("exit_code", c.c_int32), ("stdout_bytes", Bytes), ("stderr_bytes", Bytes)]


def command_results(library, cases, *, pool_limit=0, live_memories=0):
    lib = bindings(library)
    ptr = c.c_void_p
    for name, result, *args in (
        ("config_new", ptr),
        ("config_pooling", None, ptr, c.c_bool, c.c_uint32),
        ("config_delete", None, ptr),
        ("component_new", ptr, ptr, c.c_char_p, c.c_size_t, c.POINTER(ptr)),
        ("component_delete", None, ptr),
        ("wasi_config_new", ptr),
        ("wasi_config_capture_stdout", None, ptr, c.c_bool),
        ("wasi_config_capture_stderr", None, ptr, c.c_bool),
        ("wasi_config_delete", None, ptr),
        ("run_wasi_p2_command", ptr, ptr, ptr, ptr, c.POINTER(WasiResult)),
        ("wasi_result_delete", None, c.POINTER(WasiResult)),
    ):
        fn = getattr(lib, "wtime_" + name)
        fn.argtypes = args
        fn.restype = result
    err = ptr()
    config = None
    if pool_limit:
        config = lib.wtime_config_new()
        lib.wtime_config_pooling(config, True, pool_limit)
    engine = lib.wtime_engine_new(config, c.byref(err))
    if config:
        lib.wtime_config_delete(config)
    if not engine or err:
        raise RuntimeError(f"{library} engine: {message(lib, err)}")
    cfg = lib.wtime_wasi_config_new()
    results = []
    store = None
    try:
        if live_memories:
            # Keep the Store alive after deleting the module and instance
            # handles. Each definition owns an independent one-page memory.
            raw = b"\0asm\1\0\0\0\5" + bytes([2*live_memories+1, live_memories]) + b"\0\1"*live_memories
            store = lib.wtime_store_new(engine, c.byref(err))
            if not store or err:
                raise RuntimeError(f"{library} Store: {message(lib, err)}")
            module = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
            if not module or err:
                raise RuntimeError(f"{library} module: {message(lib, err)}")
            instance = lib.wtime_instance_new(store, module, c.byref(err))
            lib.wtime_module_delete(module)
            if not instance or err:
                raise RuntimeError(f"{library} instance: {message(lib, err)}")
            lib.wtime_instance_delete(instance)
        lib.wtime_wasi_config_capture_stdout(cfg, True)
        lib.wtime_wasi_config_capture_stderr(cfg, True)
        for name, data in cases:
            component = lib.wtime_component_new(engine, data, len(data), c.byref(err))
            if not component or err:
                raise RuntimeError(f"{library} {name}: {message(lib, err)}")
            out = WasiResult()
            try:
                error = lib.wtime_run_wasi_p2_command(engine, component, cfg, c.byref(out))
                streams = tuple(c.string_at(b.data, b.len) if b.len else b""
                                for b in (out.stdout_bytes, out.stderr_bytes))
                results.append((message(lib, error), out.exit_code, *streams))
            finally:
                lib.wtime_wasi_result_delete(c.byref(out))
                lib.wtime_component_delete(component)
    finally:
        if store:
            lib.wtime_store_delete(store)
        lib.wtime_wasi_config_delete(cfg)
        lib.wtime_engine_delete(engine)
    return results


def compare_commands(rust, candidate):
    fixture = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    commands = fixture["commands"]
    cases = [(name, bytes.fromhex(raw)) for name, raw, _ in commands] + list(variations(commands))
    if fixture["revision"] != REVISION or len(cases) != 18 or len({data for _, data in cases}) != 18:
        raise RuntimeError("Unexpected Preview 2 command coverage")
    reference = command_results(rust, cases)
    actual = command_results(candidate, cases)
    for (name, _), expected, got in zip(cases, reference, actual, strict=True):
        if expected != got:
            raise RuntimeError(f"{name} C result differs from Rust: {got!r} vs {expected!r}")
    errors = sum(row[0] is not None for row in reference)
    print(f"Matched {len(cases)} Preview 2 C command results including {errors} errors")
    frames = list(frame_cases())
    for library in (rust, candidate):
        for (name, _), result in zip(frames, command_results(library, frames), strict=True):
            if result != (None, 0, b"hello-cwasm-p2\n", b""):
                raise RuntimeError(f"{name} C frame result from {library}: {result!r}")
    print("Matched four Preview 2 C commands with unequal instance sizes")


def compare_poll(tmp, checkout, rust, candidate):
    from check_wasip2 import POLL, compile_guest

    # Absolute subscriptions do not need a clock read. There is no stdio,
    # so the first operation that can need a bridge memory is the poll.
    declarations = POLL.split("fn main()")[0].replace("subscribe-duration", "subscribe-instant")
    declarations += r'''
#[link(wasm_import_module = "wasi:io/poll@0.2.0")]
unsafe extern "C" {
    #[link_name="[method]pollable.ready"]
    fn ready(p: u32) -> i32;
    #[link_name="[method]pollable.block"]
    fn block(p: u32);
}
'''
    cases = []
    for name, op in (
        ("drop", ""),
        ("ready", "assert_eq!(ready(p), 1);"),
        ("block", "block(p);"),
        ("poll", "wait([p].as_ptr(), 1, out.as_mut_ptr());"),
        ("empty", "wait([p].as_ptr(), 0, out.as_mut_ptr());"),
    ):
        source = ("#![allow(dead_code, unused_variables, unused_mut)]\n" + declarations +
                  "fn main() { unsafe { let p = subscribe(0); let mut out = [0u32; 2]; " +
                  op + " release(p); } }")
        guest = compile_guest(checkout, tmp, f"poll_{name}", source)
        cases.append((name, guest.read_bytes()))
    for used in (0, 4):
        expected = command_results(rust, cases, pool_limit=5, live_memories=used)
        actual = command_results(candidate, cases, pool_limit=5, live_memories=used)
        full = "maximum concurrent memories limit of 5 reached" if used else None
        errors = [None, full, full, full, "CanonicalAbi: poll list must not be empty"]
        for (name, _), error, ref, got in zip(cases, errors, expected, actual, strict=True):
            if ref != (error, 0, b"", b"") or got != ref:
                raise RuntimeError(f"{name} with {used} live memories: Rust {ref!r}, Goose {got!r}")
    print("Matched ten C polling cases, including memory limits and invalid list precedence")


def compare_layouts(tmp, libs):
    fields = {
        "wtime_val_union_t": ("i32", "i64", "f32", "f64"),
        "wtime_val_t": ("kind", "of"),
        "wtime_bytes_t": ("data", "len"),
        "wtime_wasi_result_t": ("exit_code", "stdout_bytes", "stderr_bytes"),
    }
    # Print the C compiler's and rustc's answers independently, including
    # tail padding and alignment. The runtime clients check actual writes.
    c_src = ['#include "wtime.h"', '#include <stdio.h>', 'int main(void) {']
    rs_src = ['use std::mem::{align_of, offset_of, size_of};', 'use wtime_c_api::*;', 'fn main() {']
    for name in ("WTIME_I32", "WTIME_I64", "WTIME_F32", "WTIME_F64"):
        c_src.append(f'printf("%d\\n", {name});')
        rs_src.append(f'println!("{{}}", {name});')
    for ty, members in fields.items():
        queries = [(f"sizeof({ty})", f"size_of::<{ty}>()"), (f"_Alignof({ty})", f"align_of::<{ty}>()")]
        queries.extend((f"offsetof({ty}, {m})", f"offset_of!({ty}, {m})") for m in members)
        for cc, rs in queries:
            c_src.append(f'printf("%zu\\n", {cc});')
            rs_src.append(f'println!("{{}}", {rs});')
    (tmp / "layout.c").write_text("\n".join([*c_src, "}"]))
    (tmp / "layout.rs").write_text("\n".join([*rs_src, "}"]))
    subprocess.run(["cc", "-std=c11", "-Iinclude", "layout.c", "-o", "c-layout"], cwd=tmp, check=True)
    subprocess.run(["rustc", "--edition=2024", "-L", f"dependency={libs['wtime_component_host'].parent}",
                    "--extern", f"wtime_c_api={libs['wtime_c_api']}", "layout.rs", "-o", "rs-layout"],
                   cwd=tmp, check=True)
    assert subprocess.check_output([tmp / "c-layout"]) == subprocess.check_output([tmp / "rs-layout"])
    print("C and Rust matched 4 value kinds, 4 sizes, 4 alignments and 11 field offsets", flush=True)


def compare_ownership(tmp, rust, candidate):
    fixture = ROOT / "tests/fixtures/c-api"
    for name, guest in (("lifecycle", None), ("callback", "callback"), ("generations", "core")):
        args = []
        if guest:
            wasm = tmp / f"ownership-{guest}.wasm"
            subprocess.run(["wat2wasm", fixture / f"{guest}.wat", "-o", wasm], check=True)
            args.append(wasm)
        outputs = []
        for label, library in (("rust", rust), ("goose", candidate)):
            exe = tmp / f"{label}-{name}"
            subprocess.run(["cc", "-std=c99", "-Wall", "-Wextra", "-Werror", f"-I{ROOT / 'include'}",
                            fixture / f"{name}.c", library, "-o", exe], check=True)
            result = subprocess.run([exe, *args], capture_output=True, timeout=60)
            if result.returncode:
                raise RuntimeError(f"{label} {name} failed: {result.stderr!r}")
            # Rust's panic hook also writes source locations to stderr.
            # Compare the exact errors returned to the C caller.
            outputs.append(result.stdout)
        if name == "lifecycle":
            outputs[0] = lifecycle_output(outputs[0])
        assert outputs[0] == outputs[1], (name, outputs)
        if name == "generations":
            assert outputs[0].count(b"Instance belongs to another Store") == 64
    print("Matched C lifetimes, two-Store callbacks and 64 generation errors across 8 policies", flush=True)


def compare(tmp, checkout, candidate, core, poll, goosew, bootstrap, config_library=None):
    host = checkout / "tools/wtime-c-api"
    header = ROOT / "include/wtime.h"
    source = host / "tests/c_smoke.rs"
    if header.read_bytes() != (host / "include/wtime.h").read_bytes():
        raise RuntimeError("Public header differs from the Rust checkout")
    api, used = inventory(header, source)
    (tmp / "include").symlink_to(header.parent)
    libs = dependencies(host)
    rust = libs["wtime_c_api"].with_name(LIBRARY).resolve(strict=True)
    if core:
        compare_core(tmp, source, {"Rust": rust, "Goose": candidate})
        return
    compare_layouts(tmp, libs)
    compare_ownership(tmp, rust, candidate)
    executable = tmp / "c_smoke"
    implementation = (host / "src/lib.rs").read_text()
    unit_client(tmp, implementation)
    combined = tmp / "combined.rs"
    combined.write_text(source.read_text() + '\ninclude!("abi_tests.rs");\n')
    command = ["rustc", "--edition", "2024", "--test", combined, "-o", executable,
               "-L", f"dependency={libs['wtime_component_host'].parent}"]
    libs["wtime_c_api"] = extern_bindings(tmp, implementation, api)
    command.extend(["-L", f"native={rust.parent}"])
    for lib in ("wtime_c_api", "wtime_component_host"):
        command.extend(["--extern", f"{lib}={libs[lib]}"])
    rust_version = tomllib.loads((host / "Cargo.toml").read_text())["package"]["version"]
    assert rust_version in RUST_VERSIONS
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(tmp), CARGO_PKG_VERSION=rust_version)
    subprocess.run(command, cwd=host, env=env, check=True, timeout=180)
    # Verify the test executable imports the server entrypoint dynamically.
    symbols = subprocess.check_output(["nm", "-D", "--undefined-only", executable], text=True)
    if " U wtime_http_server_start" not in symbols:
        raise RuntimeError("The live request test did not link the public ABI dynamically")
    if not check(tmp, executable, "Rust", rust, api, used):
        raise RuntimeError("Rust C99 reference failed")
    # The original smoke client embeds the expected version at compile time.
    # Build a separate client because the reference is still linked on disk.
    executable = tmp / "goose-smoke"
    command[command.index("-o") + 1] = executable
    env["CARGO_PKG_VERSION"] = GOOSE_VERSION
    subprocess.run(command, cwd=host, env=env, check=True, timeout=180)
    if not check(tmp, executable, "Goose", candidate, api, used):
        raise SystemExit(1)
    private_config(tmp, host, implementation, libs, goosew, bootstrap, config_library)
    if config_library:
        check_scalar(candidate.with_name("libwtime_scalar.so"))
        print("Scalar C ABI compiled, instantiated and called a module with signed arguments")
    client = tmp / "shared-pool"
    for library in (rust, candidate):
        subprocess.run(["cc", "-std=c99", "-Wall", "-Wextra", "-Werror", f"-I{header.parent}",
                        ROOT / "tests/fixtures/c-api/http.c", library, "-o", client], check=True)
        # Repeated starts exercise overlapping socketpair creation in
        # independent listener threads. Shutdown of the first listener must
        # complete while the other can still accept requests.
        for _ in range(16):
            subprocess.run([client, "shared", ROOT / "tests/fixtures/wasi/http-framing.wasm",
                            ROOT / "tests/fixtures/precompiled/p1.wasm", ROOT / "tests/fixtures/precompiled/p2.wasm"],
                           check=True, timeout=30)
    print("Matched 16 runs per host sharing an Engine pool across two HTTP listeners, a Store and WASI commands")
    compare_commands(rust, candidate)
    if poll:
        compare_poll(tmp, checkout, rust, candidate)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--library", type=Path, default=ROOT / "build" / LIBRARY)
    parser.add_argument("--core", action="store_true", help="Run the core module exchange subset only")
    parser.add_argument("--poll", action="store_true", help="Also build and compare wasm32-wasip2 poll guests")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    cross = parser.add_mutually_exclusive_group()
    cross.add_argument("--prepare-arm-config", type=Path, help="Cross-build the private config fixture on Linux x64")
    cross.add_argument("--config-library", type=Path, help="Use the cross-built fixture on the target machine")
    args = parser.parse_args()
    if args.prepare_arm_config:
        build_config(args.prepare_arm_config.resolve(), args.goosew, args.wtime_aot, arm_store=True)
        raise SystemExit(0)
    if args.core and args.poll:
        parser.error("--poll requires the full C API comparison")
    with tempfile.TemporaryDirectory() as td:
        compare(Path(td), args.rust_checkout.resolve(), args.library.resolve(strict=True), args.core, args.poll,
                args.goosew, args.wtime_aot, args.config_library)

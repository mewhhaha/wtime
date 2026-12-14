"""Check Linux shared libraries against v0.15.0's unchanged C99 client and public header."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_run_original import dependencies

ROOT = Path(__file__).resolve().parents[1]
CASE = "c99_smoke_program_compiles_links_and_executes_core_wasip1_and_wasip2"
LIBRARY = "libwtime_c_api.so"


def inventory(header, source):
    text = re.sub(r"/\*.*?\*/", "", header.read_text(), flags=re.S)
    api = set(re.findall(r"\b(wtime_\w+)\s*\(", text))
    client = source.read_text().split('const C_SMOKE_PROGRAM: &str = r#"', 1)[1].split('"#;', 1)[0]
    used = set(re.findall(r"\b(wtime_\w+)\s*\(", client))
    if len(api) != 77 or len(used) != 71 or not used <= api:
        raise RuntimeError(f"Unexpected v0.15.0 inventory: {len(api)} declarations, {len(used)} calls")
    return api, used


def check(tmp, executable, label, library, api, used):
    symbols = subprocess.check_output(["nm", "-D", "--defined-only", library], text=True)
    names = {line.split()[-1] for line in symbols.splitlines() if line.strip()}
    print(f"{label} exports {len(api & names)}/{len(api)} header names, "
          f"{len(used - names)}/{len(used)} client references missing", flush=True)

    # locate_or_build_cdylib looks beside current_exe first. The temporary
    # manifest directory has no src/lib.rs or Cargo.toml, so a stale library
    # cannot be silently replaced by a Rust build.
    deps = tmp / label / "deps"
    deps.mkdir(parents=True)
    (deps / LIBRARY).symlink_to(library)
    runner = deps / "client"
    runner.hardlink_to(executable)
    env = dict(os.environ, WTIME_REQUIRE_C_API_TESTS="1", LD_LIBRARY_PATH=str(deps))
    result = subprocess.run([runner, "--exact", CASE], env=env, cwd=tmp,
                            capture_output=True, timeout=180, text=True)
    passed = result.returncode == 0 and "1 passed" in result.stdout
    print(f"{label} C99 client {'passed' if passed else 'failed'}")
    if not passed:
        print(result.stdout, result.stderr)
    return passed and api <= names


def compare_core(tmp, source, libraries):
    # Reuse the original fixture builder, all assertions from sections
    # 0, 1 and 1c, and the same public header. Add file exchange points
    # and compare the precise balance in addition to the original check.
    src = source.read_text()
    fixture = tmp / "fixture.rs"
    fixture.write_text(
        'const CORE_WASM_HEADER: &[u8] = b"\\0asm\\x01\\0\\0\\0";\n'
        + src[src.index("fn push_u32"):src.index("/// Core Wasm module importing")]
        + 'fn main() { std::fs::write("math.wasm", build_core_math_wasm()).unwrap(); }\n'
    )
    subprocess.run(["rustc", "--edition", "2024", fixture], cwd=tmp, check=True)
    subprocess.run([tmp / "fixture"], cwd=tmp, check=True)
    client = src.split('const C_SMOKE_PROGRAM: &str = r#"', 1)[1].split('"#;', 1)[0]
    client = (client[:client.index("    /* 1b.")] +
              client[client.index("    /* 1c."):client.index("    /* 2.")] +
              "    return 0;\n}\n")
    print("Selected C99 sections 0, 1 and 1c. Filtered snapshots and sections 2 onward.")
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

    def exercise(label, path, output):
        # Only pass native images just produced in this temporary directory.
        result = subprocess.run([tmp / label, path, output, "-", "-", "-", "-"], cwd=tmp,
                                check=True, text=True, capture_output=True, timeout=30)
        return result.stdout, result.stderr

    reference = None
    for label, library in libraries.items():
        subprocess.run(["cc", "-std=c99", "-Iinclude", "core.c", library, "-lm", "-o", label],
                       cwd=tmp, check=True)
        result = exercise(label, "math.wasm", label + ".cwasm")
        print(f"{label} raw module passed, {result[0].splitlines()[0]}")
        if reference is None:
            reference = result
        elif reference != result:
            raise RuntimeError(f"{label} raw module differs from Rust: {result} vs {reference}")
    for producer in libraries:
        for reader in libraries:
            result = exercise(reader, producer + ".cwasm", "roundtrip.cwasm")
            if result != reference:
                raise RuntimeError(f"{producer} to {reader} differs from Rust: {result} vs {reference}")
            print(f"{producer} to {reader} core module passed, {result[0].splitlines()[0]}")


def compare(tmp, checkout, candidate, core):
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
    executable = tmp / "c_smoke"
    command = ["rustc", "--edition", "2024", "--test", source, "-o", executable,
               "-L", f"dependency={libs['wtime_component_host'].parent}"]
    for lib in ("wtime_c_api", "wtime_component_host"):
        command.extend(["--extern", f"{lib}={libs[lib]}"])
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(tmp), CARGO_PKG_VERSION="0.15.0")
    subprocess.run(command, cwd=host, env=env, check=True, timeout=180)
    # The other test in c_smoke.rs calls the Rust rlib directly, so it
    # cannot test a substitute shared object.
    print("Selected C99 client only. Filtered the Rust-only HTTP test.")
    if not check(tmp, executable, "Rust", rust, api, used):
        raise RuntimeError("Rust C99 reference failed")
    if not check(tmp, executable, "Goose", candidate, api, used):
        raise SystemExit(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--library", type=Path, default=ROOT / "build" / LIBRARY)
    parser.add_argument("--core", action="store_true", help="Run the core module exchange subset only")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        compare(Path(td), args.rust_checkout.resolve(), args.library.resolve(strict=True), args.core)

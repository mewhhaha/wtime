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


def compare(tmp, checkout, candidate):
    host = checkout / "tools/wtime-c-api"
    header = ROOT / "include/wtime.h"
    source = host / "tests/c_smoke.rs"
    if header.read_bytes() != (host / "include/wtime.h").read_bytes():
        raise RuntimeError("Public header differs from the Rust checkout")
    api, used = inventory(header, source)
    (tmp / "include").symlink_to(header.parent)
    libs = dependencies(host)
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
    rust = libs["wtime_c_api"].with_name(LIBRARY)
    if not check(tmp, executable, "Rust", rust.resolve(strict=True), api, used):
        raise RuntimeError("Rust C99 reference failed")
    if not check(tmp, executable, "Goose", candidate, api, used):
        raise SystemExit(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--library", type=Path, default=ROOT / "build" / LIBRARY)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        compare(Path(td), args.rust_checkout.resolve(), args.library.resolve(strict=True))

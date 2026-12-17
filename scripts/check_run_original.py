"""Run Rust v0.15.0's original subprocess tests against a wtime-run launcher."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from release_versions import GOOSE_VERSION

# Also inventory the original files below, so new tests and filtered tests are visible.
SUITES = {
    "native_component": [
        "wtime_run_cli_executes_both_core_wasi_p1_and_component_wasi_p2",
        "wasi_p2_nonblocking_stdin_read_returns_immediately_on_empty_pipe",
    ],
    "real_wasip2": [
        "real_wasip2_cli_via_wtime_run_binary",
        "wtime_run_serve_rejects_bad_tls_before_printing_serving_banner",
    ],
    "precompile_cwasm": [
        "cross_binary_wtime_run_compile_loads_in_separate_consumer_executable",
        "wtime_run_compile_accepts_raw_component_with_custom_section_mimicking_wtms0002",
    ],
    "v070_integration": ["wtime_run_compile_and_allow_precompiled_e2e_core_component_and_serve"],
    "v070_production_server": ["wtime_run_cli_auto_dispatch_p3_cli_wasi_threads_and_p3_serve_sigterm"],
    "component_composition": ["cli_wtime_run_plug_compose_and_compile_end_to_end"],
}


def inventory(host):
    found = {}
    for path in (host / "tests").glob("*.rs"):
        text = path.read_text()
        for match in re.finditer(r'env!\("CARGO_BIN_EXE_wtime-run"\)', text):
            name = re.findall(r"^fn (\w+)\(", text[:match.start()], re.M)[-1]
            found.setdefault(path.stem, []).append(name)
    if found != SUITES:
        raise RuntimeError(f"unexpected wtime-run test inventory in {host}: {found}")


def dependencies(host):
    # Cargo knows which rlibs match the selected toolchain and feature set,
    # even when this build directory contains several host builds.
    result = subprocess.run(["cargo", "build", "--locked", "--lib", "--message-format=json"],
                            cwd=host, check=True, stdout=subprocess.PIPE)
    libs = {}
    for line in result.stdout.splitlines():
        record = json.loads(line)
        if record.get("reason") == "compiler-artifact":
            for path in record["filenames"]:
                if path.endswith(".rlib"):
                    libs[record["target"]["name"]] = Path(path)
    return libs


def original_tests(host, runner, suites, tmp):
    inventory(host)
    libs = dependencies(host)
    env = dict(os.environ, CARGO_PKG_VERSION=GOOSE_VERSION, WTIME_REQUIRE_WASIP2_TESTS="1",
               **{"CARGO_BIN_EXE_wtime-run": str(runner.resolve(strict=True))})
    passed = attempted = 0
    for suite, cases in SUITES.items():
        if suite not in suites:
            print(f"Filtered {suite} ({len(cases)} tests)")
            continue
        src = host / "tests" / f"{suite}.rs"
        binary = tmp / suite
        deps = libs["wtime_aot_host"].parent
        cmd = ["rustc", "--edition", "2024", "--test", src, "-L", f"dependency={deps}"]
        for lib in sorted(set(re.findall(r"(wtime_\w+)::", src.read_text()))):
            cmd.extend(["--extern", f"{lib}={libs[lib]}"])
        subprocess.run([*cmd, "-o", binary], cwd=host, env=env, check=True, timeout=180)
        for name in cases:
            attempted += 1
            try:
                result = subprocess.run([binary, "--exact", name, "--nocapture"], cwd=host, env=env,
                                        capture_output=True, timeout=180)
            except subprocess.TimeoutExpired:
                print(f"TIMEOUT {name}")
                continue
            if result.returncode == 0 and b"1 passed" in result.stdout and b"skipping " not in result.stderr:
                print(f"PASS {name}")
                passed += 1
            else:
                print(f"FAIL {name}\n{result.stderr.decode(errors='replace')}")
        binary.unlink()
    print(f"{passed}/{attempted} selected original wtime-run tests passed, "
          f"{sum(map(len, SUITES.values())) - attempted} filtered")
    if passed != attempted:
        raise SystemExit(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--suite", action="append", choices=SUITES)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        original_tests(args.rust_checkout.resolve() / "tools/wtime-component-host", args.runner,
                       args.suite or SUITES, Path(td))

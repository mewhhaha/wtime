"""Record Rust test outcomes and the narrower set of observed Goose replays on Linux."""
import argparse
from collections import Counter
import csv
import gzip
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

import build
import check_component
import check_frontend
import check_h2_client
import check_run_original
import check_reactor
import check_reports
import check_x64_units
import inventory_reference as reference
from test import build_linux_test, build_test, decoder_keys, test_decoder

ROOT = Path(__file__).resolve().parents[1]
RUST_ENV = dict(WTIME_REQUIRE_C_API_TESTS="1", WTIME_AOT_REQUIRE_NATIVE_TESTS="1",
                WTIME_REQUIRE_WASIP2_TESTS="1", CARGO_BUILD_JOBS="4", RUST_TEST_THREADS="4")


def revision(root):
    if Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], cwd=root, text=True).strip()) != root:
        raise ValueError(f"{root} must be a Git checkout")
    subprocess.run(["git", "diff", "--quiet", "HEAD", "--", "."], cwd=root, check=True)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()


def rust_outcomes(path, log, harnesses):
    """Match Cargo's test binaries to source paths, including duplicate test names."""
    sources, results = {}, {}
    target = None
    for line in log.splitlines():
        if line.startswith('{"reason":'):
            item = json.loads(line)
            if item.get("executable"):
                sources[Path(item["executable"]).name] = str(Path(item["target"]["src_path"]).relative_to(path))
            continue
        match = re.match(r"^\s+Running (.*?) \((.*)\)$", line)
        if match:
            target = sources[Path(match[2]).name]
        elif line.startswith("   Doc-tests "):
            target = line.strip()
        # The host harness can run an exact test again in a child process.
        # Only accept a passing summary for an unfiltered parent harness.
        summary = re.match(r"test result: ok\. (\d+) passed; 0 failed; (\d+) ignored; 0 measured; 0 filtered out;", line)
        if target and summary:
            h = harnesses[target]
            if tuple(map(int, summary.groups())) == (len(h["enabled"]), len(h["ignored"])):
                for key in ("enabled", "ignored"):
                    for case in h[key]:
                        results[target, case] = "ok" if key == "enabled" else "ignored"
        case = re.match(r"^test (.+?) \.\.\. (ok|ignored|FAILED)\b", line)
        if target and case:
            name = case[1].removesuffix(" - compile").removesuffix(" - compile fail") + ": test"
            if name in harnesses[target]["enabled"] or name in harnesses[target]["ignored"]:
                results[target, name] = case[2]
    return results


def rust_runs(root, output, harnesses):
    rows = {}
    errors = []
    for path, config, options in reference.configurations(root):
        group = str(path.relative_to(root))
        selected = {h["target"]: h for h in harnesses if (h["workspace"], h["configuration"]) == (group, config)}
        base = output / ((group if group != "." else "core").replace("/", "-") + "-" + config)
        log = base.with_suffix(".log")
        args = ["cargo", "test", "--locked", "--workspace", "--no-fail-fast",
                "--message-format=json-render-diagnostics", "--color", "never", *options]
        with log.open("w") as stream:
            status = subprocess.run(args, cwd=path, env={**os.environ, **RUST_ENV}, stdout=stream,
                                    stderr=subprocess.STDOUT).returncode
        if status:
            errors.append(f"{group} {config} exited {status}")
        actual = rust_outcomes(path, log.read_text(), selected)
        for target, harness in selected.items():
            for kind in ("enabled", "ignored"):
                for case in harness[kind]:
                    result = actual.get((target, case), "unconfirmed")
                    if result != ("ok" if kind == "enabled" else "ignored"):
                        errors.append(f"{group} {config} {target} {case} {result}")
                    rows[group, config, target, case.removesuffix(": test")] = dict(
                        rust=result, ignored=kind == "ignored", goose="unmapped", issue=24)
        print(group, config, dict(Counter(actual.values())), flush=True)
    return rows, errors


def x64_unit_comparisons(rows, root, scriptw, game):
    hits, external = check_x64_units.compare(root, ROOT / "build/wtime-aot", scriptw, game)
    for name, calls in hits.items():
        row = rows["tools/wtime-aot", "all-features", "src/lib.rs", name]
        assert row["goose"] in ("driver-replay", "unmapped"), (name, row)
        row.update(goose="driver-replay", calls=calls)
        row.setdefault("comparisons", []).append("x64_units")
    for name, comparison in external.items():
        row = rows["tools/wtime-aot", "all-features", "src/lib.rs", name]
        assert row["rust"] == "ignored"
        row.update(goose="opt-in-pair", comparisons=[comparison])


def observations(rows, root, output, scriptw):
    """Report mixed Rust/Goose harnesses separately from direct API comparisons."""
    def run(adapter, *args, env=None, failures=()):
        log = output / f"{adapter}.log"
        cmd = [sys.executable, "-B", "-u", f"scripts/check_{adapter}.py", root, *args]
        with log.open("w") as stream:
            result = subprocess.run(cmd, cwd=ROOT, env=env, stdout=stream, stderr=subprocess.STDOUT)
        text = log.read_text()
        if result.returncode:
            # Only the two stock Rust readers are expected to reject the
            # foreign identity. Keep both failures in the per-case result.
            failed = re.findall(r"^FAIL (\S+)", text, re.M)
            if (not failures or result.returncode != 1 or set(failed) != set(failures)
                    or "7/9 selected original wtime-run tests passed, 0 filtered" not in text):
                raise RuntimeError(f"{adapter} failed, see {log}")
            for block in re.split(r"^(?:PASS|FAIL) ", text, flags=re.M):
                if block.split("\n")[0] in failures and "configuration fingerprint mismatch" not in block:
                    raise RuntimeError(f"Unexpected rejection in {log}")
        return text

    def record(tool, target, name, outcome, config="all-features", **details):
        row = rows["tools/wtime-" + tool, config, target, name]
        if row["goose"] != "unmapped" or row["ignored"]:
            raise ValueError(f"Duplicate or ignored observation: {target} {name}")
        row.update(goose=outcome, **details)

    def libtest(tool, target, marker, text, count, status):
        replay = text.split(marker + "\n", 1)[1]
        cases = re.findall(r"^test (\S+) \.\.\. ok$", replay, re.M)
        if len(cases) != count or f"{count} passed; 0 failed; 0 ignored" not in replay:
            raise RuntimeError(f"Unexpected result for {tool}/{target}")
        for name in cases:
            record(tool, target, name, status)

    tier = run("tier_library").split("Goose tier library\n", 1)[1]
    cases = re.findall(r"^test (\S+) \.\.\. ok$", tier, re.M)
    if len(cases) != 7:
        raise RuntimeError("Incomplete auto_tier replay")
    for case in cases:
        record("aot/host", "examples/auto_tier/main.rs", case, "goose-tier-library", "examples",
               fixture="tier_adapter")
    libtest("aot", "tests/x64_cli.rs", "Goose launcher", run("aot_cli"), 9, "goose-cli")
    libtest("bindgen-macro", "tests/macro_bindgen.rs", "Running original macro consumer with the Goose generator",
            run("bindgen_macro"), 6, "goose-generator-rust-macro")
    c_tests = re.findall(r"^Goose (\S+) passed$", run("c_api"), re.M)
    if len(c_tests) != 6:
        raise RuntimeError("Incomplete C client suite")
    for name in c_tests:
        unit = name.startswith("abi_tests::")
        record("c-api", "src/lib.rs" if unit else "tests/c_smoke.rs",
               name.removeprefix("abi_tests::"), "goose-c-library")

    suites = check_run_original.SUITES
    stock = run("run_original", failures=suites["precompile_cwasm"])
    upgraded = run("rust_receiver")
    if "Salted reader rejected the correct Goose pin" not in upgraded:
        raise RuntimeError("Missing build salt rejection")
    for suite, cases in suites.items():
        for name in cases:
            if f"PASS {name}" not in upgraded.splitlines():
                raise RuntimeError(f"Missing pinned replay of {name}")
            result, = re.findall(rf"^(PASS|FAIL) {re.escape(name)}$", stock, re.M)
            record("component-host", f"tests/{suite}.rs", name,
                   "goose-cli" if result == "PASS" else "stock-reader-rejection", "default",
                   pinned_reader="ok")

    calls = output / "calls.jsonl"
    calls.write_text("")
    extra = ["--scriptw-dir", scriptw] if scriptw else []
    run("store_original", *extra, env=dict(os.environ, WTIME_TEST_PRODUCERS=str(calls)))
    for line in calls.read_text().splitlines():
        case = json.loads(line)
        if (case["suite"], case["name"]) == ("wave2_runtime", "dwarf_readelf_and_incremental"):
            continue  # Additional adapter test, absent from the upstream inventory.
        target = f"tests/{case['suite']}.rs"
        name = case["name"]
        if case["calls"]:
            record("aot/host", target, name, "goose-compiler-rust-store", invocations=case["calls"])
        elif not rows["tools/wtime-aot/host", "all-features", target, name]["ignored"]:
            record("aot/host", target, name, "no-compiler-call")
    if scriptw:
        record("aot/host", "tests/store_suite.rs", "real_scriptw_r_and_p_load_into_shared_engine",
               "goose-compiler-rust-store", fixture="scriptw")
    else:
        record("aot/host", "tests/store_suite.rs", "real_scriptw_r_and_p_load_into_shared_engine",
               "skipped-scriptw")

    replay_calls(rows, root, output)
    runtime_comparisons(rows, root, output)
    additional_comparisons(rows, root, output)
    command_comparisons(rows, root, output)
    decoder_comparisons(rows, root, output)
    seed_comparisons(rows, root, output)
    compare_feature_pairs(rows, root, output)


def library_comparisons(rows, x64, c_backend):
    """Count only the tests whose original C client or command transcript was replayed."""
    def record(name, adapter):
        row = rows["tools/wtime-aot", "all-features", "src/lib.rs", name]
        if row["rust"] != "ok" or row["goose"] != "unmapped":
            raise RuntimeError(f"Unexpected library case {name}")
        row.update(goose="driver-replay", comparisons=[adapter])

    if "All six original x64 library drivers passed for both producers" not in x64:
        raise RuntimeError("Missing x64 library drivers")
    for mode in ("ro", "rw", "worker"):
        if x64.count(f"passed the original {mode} driver") != 2:
            raise RuntimeError(f"Missing {mode} library driver")
    for name in (
        "abi18_full_behavioral_parity_reentry_mxcsr_pthread_and_c_deviations",
        "stage2_host_callback_xmm8_13_clobber_preservation",
        "rust_c_x64_cdylib_abi_parity_and_safety",
        "rust_c_x64_small_stack_ctx_heap_and_long_export_parity",
        "x64_cdylib_guard_pages_oob_grow_start_reentry_dead_load_and_sigsegv_chaining",
        "cdylib_memory64_x64_and_c_parity",
        "cdylib_host_ro_memory_zero_copy_bounds_and_static_rejection",
        "cdylib_call_pure_worker_multithreaded_x64_and_c_parity",
        "host_rw::host_rw_native_binding_copy_and_dispatch",
    ):
        record("x64::tests_abi_faults::" + name, "x64_library")
    for fixture, name in (("scan", "host_ro_variable_step_loop_versioning_and_trap_parity"),
                          ("scan_join", "host_ro_multi_exit_join_and_slice_trap_hoisting_parity")):
        if f"Matched {fixture} transcript for both producers with x64, hardened x64 and C" not in x64:
            raise RuntimeError(f"Missing original {fixture} transcript")
        record("x64::tests_unit::optimization::" + name, "x64_library")

    if c_backend.count("passed four original C drivers") != 2:
        raise RuntimeError("Missing C backend drivers")
    for name in ("compiles_and_executes_semantics_outlining_and_traps",
                 "guard_pages_semantics_grow_dead_load_ordering_and_threads",
                 "host_range_direct_limit_bounded_ctz_and_scalar_load",
                 "vector_v128_and_static_mem0_inbounds"):
        record("cgen::tests::c_backend_" + name, "c_backend")


def seed_comparisons(rows, root, output):
    """Retain the distinction between the batch driver and the Rust comparator."""
    with (output / "native-seeds.log").open("w") as log:
        subprocess.run(["cargo", "build", "--locked", "-p", "wtime-runtime", "--example",
                        "tier_runner", "--features", "register-executor"], cwd=root,
                       stdout=log, stderr=log, check=True)
        runner = root / "target/debug/examples/tier_runner"
        subprocess.run([sys.executable, "-B", "scripts/check_native_seeds.py", root],
                       cwd=ROOT, env=dict(os.environ, WTIME_TIER_RUNNER=str(runner)),
                       stdout=log, stderr=log, check=True)
    target = ("tools/wtime-aot/host", "all-features", "tests/aot_diff_fuzz.rs")
    selected = [key for key in rows if key[:3] == target and key[3].startswith(
        ("aot_diff_fuzz_family", "aot_diff_fuzz_verifies_memory_"))]
    if len(selected) != 8:
        raise RuntimeError("Recheck generated AOT case selection")
    batch = (*target, "aot_diff_fuzz_batch_driver")
    for key in [*selected, batch]:
        row = rows[key]
        if row["rust"] != ("ignored" if key == batch else "ok") or row["goose"] != "unmapped":
            raise RuntimeError(f"Unexpected AOT seed result for {key}")
        row.update(goose="opt-in-pair" if key == batch else "paired-suite",
                   comparisons=["native_seeds"])


def decoder_comparisons(rows, root, output):
    """Drive the same opcode audit and external modules on both decoders."""
    cases = (
        "module::tests::t020_reserved_and_relaxed_opcodes",
        "module::tests::t021_padded_signed_constants",
        "module::tests::t113_memory_offset_width",
        "module::tests::t142_extension_immediates",
        "reader::tests::t015_invalid_reader_width",
        "reader::tests::t015_padded_and_overflow",
        "reader::tests::t016_child_bounds",
    )
    opt_in = ("instructions::ledger_tests::t008_actual_dispatch_coverage",
              "module::tests::t024_external_corpus")
    ledger = Path("docs/architecture/opcodes.json")
    if (ROOT / ledger).read_bytes() != (root / ledger).read_bytes():
        raise RuntimeError("Reference opcode ledger differs from Goose")
    assigned, reserved = decoder_keys()
    corpus = ROOT / "tests/fixtures/feature_profiles"
    modules = sorted(corpus.glob("*.wasm"))
    if not modules or not assigned or not reserved:
        raise RuntimeError("Missing decoder audit inputs")
    env = dict(os.environ, WTIME_ASSIGNED_OPCODES=",".join(assigned),
               WTIME_RESERVED_OPCODES=",".join(reserved), WTIME_DECODE_CORPUS=str(corpus))
    with (output / "decoder.log").open("w") as log, tempfile.TemporaryDirectory() as work:
        for config in ("default", "all-features"):
            flags = ["--all-features"] if config == "all-features" else []
            for names, selection in ((cases, []), (opt_in, ["--ignored"])):
                p = subprocess.run(["cargo", "test", "--locked", "-p", "wtime-decode", "--lib",
                                    *flags, "--", "--exact", *selection, *names], env=env, cwd=root,
                                   text=True, stdout=subprocess.PIPE, stderr=log, check=True)
                log.write(p.stdout)
                if sorted(re.findall(r"^test (\S+) \.\.\. ok$", p.stdout, re.M)) != sorted(names):
                    raise RuntimeError(f"Different decoder selection in {config}")
            test_decoder(ROOT / "build", Path(work), build.find_goosew(None),
                         build.find_prev_wtime_aot(None), modules=modules)
            for name in (*cases, *opt_in):
                row = rows[".", config, "crates/wtime-decode/src/lib.rs", name]
                expected = "ignored" if name in opt_in else "ok"
                if row["rust"] != expected or row["goose"] != "unmapped":
                    raise RuntimeError(f"Unexpected decoder result for {name}: {row}")
                row.update(goose="opt-in-pair" if name in opt_in else "paired-suite",
                           comparisons=["test_decoder"])


def arm_oracle_rows(rows, trace, log):
    if "ARM64 matched Rust on 44 sequences (407 calls)" not in log:
        raise RuntimeError("Incomplete ARM64 comparison")
    observed = Counter()
    for case in trace.glob("[0-9]*"):
        test = (case / "test").read_text()
        observed[test] += (case / "input").read_bytes().count(b"call ")
    if len(observed) != 23 or sum(observed.values()) != 407:
        raise RuntimeError("Unexpected ARM64 test selection")
    for test, calls in observed.items():
        row = rows["tools/wtime-aot", "all-features", "src/lib.rs", test]
        if row["goose"] != "unmapped" or row["rust"] != "ok" or not calls:
            raise RuntimeError(f"Unexpected ARM64 result for {test}: {row}")
        row.update(goose="call-replay", fixture="arm64-native", calls=calls)


def arm_oracle_comparisons(rows, root, output, args):
    with tempfile.TemporaryDirectory() as work:
        trace = Path(work) / "traces"
        path = output / "arm-matrix.log"
        with path.open("w") as log:
            subprocess.run([sys.executable, "-B", "scripts/check_aot_matrix.py", "--reference", root,
                            "--arm-tests", "--backend", "aarch64", "--cc", args.arm_cc,
                            "--qemu", args.arm_qemu, "--save", trace], check=True, cwd=ROOT,
                           stdout=log, stderr=subprocess.STDOUT)
        arm_oracle_rows(rows, trace, path.read_text())


def wasi_command_comparisons(rows, log):
    prefix = ("tools/wtime-wasi-host", "all-features")
    guests = re.findall(r"^Goose guest replay: (\w+)$", log, re.M)
    cli = re.findall(r"^Goose CLI replay: (\w+)$", log, re.M)
    if len(guests) != 10 or len(cli) != 1 or "exact comparisons" not in log:
        raise RuntimeError("Incomplete WASI command replay")
    for target, names in (("tests/wasi_host.rs", guests + cli),
                          ("src/main.rs", ["tests::parses_all_flags_and_guest_args",
                                           "tests::rejects_invalid_flags",
                                           "tests::parses_windows_drive_letter_mounts"])):
        if sorted(names) != sorted(k[3] for k in rows if k[:3] == (*prefix, target)):
            raise RuntimeError(f"Different WASI test selection for {target}")
        for name in names:
            row = rows[(*prefix, target, name)]
            if row["rust"] != "ok" or row["goose"] != "unmapped":
                raise RuntimeError(f"Unexpected WASI result for {name}: {row}")
            status = "goose-cli" if name in cli else "adapted-rust-client" if name in guests else "paired-suite"
            row.update(goose=status, comparisons=["wasi_run"])
    if "Both independent cursors matched Rust" not in log:
        raise RuntimeError("Missing WASI directory cursor comparisons")
    row = rows[(*prefix, "src/lib.rs", "os_fs::tests::incremental_dir_cursor_streams_bounded_batches")]
    if row["rust"] != "ok" or row["goose"] != "unmapped":
        raise RuntimeError(f"Unexpected cursor result: {row}")
    row.update(goose="paired-suite", comparisons=["wasi_run"])


def conformance_comparisons(rows, root, output):
    """Compare decoded runs with both Rust feature sets, including report counters."""
    import check_wat

    tool = root / "tools/wtime-conformance"
    unit = "tools/wtime-conformance/src/main.rs"
    annotations = "tools/wtime-conformance/tests/annotations.rs"
    originals = check_reports.original_scripts(root)
    with tempfile.TemporaryDirectory() as work, (output / "conformance.log").open("w") as log:
        tmp = Path(work)
        worker = build_test(tmp, "workers", build.find_goosew(None), build.find_prev_wtime_aot(None))
        subprocess.run([worker, "--allow-files", "/", "--"], check=True, timeout=30)
        for config in ("default", "all-features"):
            def record(name, adapter, status="paired-suite", target=unit):
                row = rows[".", config, target, name]
                if row["rust"] != "ok" or row["goose"] != "unmapped":
                    raise RuntimeError(f"Unexpected reference case {name}: {row}")
                row.update(goose=status, comparisons=[adapter])

            directory = tmp / config
            directory.mkdir()
            flags = ["--all-features"] if config == "all-features" else []
            compiler = ROOT / "build/wtime-conformance"
            if flags:
                subprocess.run([sys.executable, "-B", "scripts/build.py", "--target", "wtime-conformance",
                                "--out-dir", directory, "--performance-counters", "--opcode-coverage"],
                               cwd=ROOT, check=True, stdout=log)
                compiler = directory / "wtime-conformance"
            oracle = check_wat.annotations(tool, compiler, directory, flags)
            for i in range(1, 4):
                record(f"t159_case_0{i}", "annotations", "goose-cli", annotations)

            def invoke(binary, *args):
                run = subprocess.run([binary, *args], capture_output=True, timeout=45, cwd=ROOT)
                return run.returncode, run.stdout, run.stderr

            def encode(binary):
                wasm.unlink(missing_ok=True)
                result = invoke(binary, "encode", wat, "-o", wasm)
                return result, wasm.read_bytes() if wasm.exists() else None

            wat, wasm = directory / "input.wat", directory / "out.wasm"
            for text in check_wat.original_inputs(tool):
                wat.write_text(text)
                if encode(oracle) != encode(compiler):
                    raise AssertionError((config, text))
            record("cli::tests::t012_encode", "wat")
            for i in range(1, 4):
                record(f"cli::compact_text_tests::t089_case_0{i}", "wat", "fixture-replay")
            for args in (["--mode", "missing"], ["--register-entry-threshold", "3",
                                                "--register-entry-threshold", "4"],
                         *[["--register-entry-threshold", v] for v in ("", "0", "-1", "+3", "3.0",
                                                                      "18446744073709551616")]):
                expected = invoke(oracle, "run", *args)
                assert expected[0] == 1 and invoke(compiler, "run", *args) == expected, args
            record("cli::tests::unknown_mode_is_rejected", "reports")
            record("cli::p143_tests::p143_threshold_option_requires_one_positive_u64", "reports")

            def report(binary, *args):
                dest.unlink(missing_ok=True)
                result = invoke(binary, "run", "--profile", profile, "--suite", src, "--report", dest, *args)
                data = json.loads(dest.read_bytes())
                return result, {k: v for k, v in data.items() if k not in check_reports.IDENTITY}

            def compare(*args):
                expected = report(oracle, *args)
                actual = report(compiler, *args)
                if expected != actual:
                    raise AssertionError((config, src, args, expected, actual))
                print(config, src.name, expected[0][0], expected[1]["executed"], file=log, flush=True)
                return expected[1]

            dest = directory / "report.json"
            profile = "mvp"
            src = directory / "test.wast"
            assert compare()["failed"] == 1
            src.write_text("(module)")
            first = compare()["source_hash"]
            assert compare()["source_hash"] == first
            src.write_text("(module (func))")
            assert compare()["source_hash"] != first
            assert compare("--filter", "no-such-prefix")["failed"] == 1
            for case in ("t011_case_01", "t011_case_02", "t011_case_03", "t034_filtered_selection_fails"):
                record("corpus::tests::" + case, "reports")

            # Drive the value-matching unit tests through public WAST assertions.
            profile = "all-phase3-core"
            for value, pattern, failures in (
                    ("f32.const -nan:0x400042", "f32.const nan:arithmetic", 0),
                    ("f32.const inf", "f32.const nan:arithmetic", 1),
                    ("f32.const nan:0x42", "f32.const nan:arithmetic", 1),
                    ("f64.const -nan", "f64.const nan:canonical", 0),
                    ("i32.const 4", "either (i32.const 3) (i32.const 4)", 0),
                    ("i32.const 5", "either (i32.const 3) (i32.const 4)", 1),
                    ("v128.const i32x4 1 2 3 4", "v128.const i32x4 1 2 3 4", 0),
                    ("v128.const i32x4 1 2 3 4", "v128.const i32x4 1 2 3 5", 1)):
                kind = value.split(".")[0]
                src.write_text(f'(module (func (export "f") (result {kind}) {value})) '
                               f'(assert_return (invoke "f") ({pattern}))')
                data = compare()
                assert data["executed"] == 1 and data["failed"] == failures
            record("script::pattern_tests::t012_nan_and_allowed_sets", "reports")
            record("script::pattern_tests::t012_vector_lanes", "reports")
            src.write_text('(module (func (export "f") i32.const -2147483648 i32.const -1 i32.div_s drop)) '
                           '(assert_trap (invoke "f") "unreachable")')
            assert compare()["failed"] == 1
            record("script::legacy_tests::t012_wrong_trap_fails", "reports")
            record("script::thread_acceptance_tests::t135_case_02", "test_workers",
                   "shared-port" if flags else "paired-suite")

            for i, (name, profile, text) in enumerate(originals):
                src = directory / f"{name}-{i}.wast"
                src.write_text(text)
                compare()
            for name in {name for name, _, _ in originals}:
                key, = [k for k in rows if k[:3] == (".", config, unit)
                        and k[3].startswith("script::") and k[3].endswith("::" + name)]
                record(key[3], "reports-counted" if flags else "reports", "fixture-replay")


def command_comparisons(rows, root, output):
    """Run default and all-feature Rust clients with corresponding Goose ports."""
    cli = root / "crates/wtime-cli"
    host = root / "tools/wtime-goose"
    conf = root / "tools/wtime-conformance"
    exe = ROOT / "build/wtime-cli"
    with (output / "commands.log").open("w") as log, tempfile.TemporaryDirectory() as work:
        def run(*cmd, cwd=ROOT, env=None):
            p = subprocess.run(cmd, text=True, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=log)
            log.write(p.stdout)
            log.flush()
            p.check_returncode()
            return p.stdout

        def exact(directory, workspace, target, *selector):
            names = sorted(k[3] for k in rows if k[:3] == (workspace, config, target))
            text = run("cargo", "test", "--locked", *flags, *selector, "--", "--exact", *names, cwd=directory)
            if sorted(re.findall(r"^test (\S+) \.\.\. ok$", text, re.M)) != names:
                raise RuntimeError(f"Different tests selected for {directory} {target} {config}")
            return names

        def record(workspace, target, names, evidence, status="paired-suite"):
            for name in names:
                row = rows[workspace, config, target, name]
                if row["rust"] != "ok" or row["goose"] != "unmapped":
                    raise RuntimeError(f"Unexpected result for {name}: {row}")
                row.update(goose=status, comparisons=[evidence])

        tmp = Path(work)
        # Rebuild the original subprocess test with only Cargo's binary
        # path changed. Preserve its guest bytes and assertions verbatim.
        hint = "t158_hints_do_not_change_execution"
        run("rustc", "--edition=2024", "--test", cli / "tests/metadata.rs", "-o", tmp / "metadata",
            env=dict(os.environ, **{"CARGO_BIN_EXE_wtime-cli": str(exe)}))
        port = build_test(tmp, "goose_host", build.find_goosew(None), build.find_prev_wtime_aot(None))
        for config in ("default", "all-features"):
            flags = ["--all-features"] if config == "all-features" else []
            run("cargo", "build", "--locked", *flags, "-p", "wtime-cli", "-p", "wtime-conformance", cwd=root)
            run("cargo", "build", "--locked", *flags, cwd=host)
            names = exact(cli, ".", "crates/wtime-cli/src/main.rs", "--bin", "wtime-cli")
            result = run(sys.executable, "-B", "scripts/check_cli.py", root / "target/debug")
            if len(names) != 5 or "Linux file, bounded input and stdout checks" not in result:
                raise RuntimeError("Recheck CLI coverage")
            record(".", "crates/wtime-cli/src/main.rs", names, "cli")
            if exact(cli, ".", "crates/wtime-cli/tests/metadata.rs", "--test", "metadata") != [hint]:
                raise RuntimeError("Recheck CLI metadata test selection")
            if f"test {hint} ... ok" not in run(tmp / "metadata", "--exact", hint):
                raise RuntimeError("Missing CLI metadata test")
            record(".", "crates/wtime-cli/tests/metadata.rs", [hint], "metadata", "goose-cli")

            names = exact(host, "tools/wtime-goose", "src/main.rs", "--bin", "wtime-goose")
            if names != ["float::tests::f32_layouts", "float::tests::f64_layouts",
                         "float::tests::wide_division", "pytext::tests::floats",
                         "pytext::tests::integers", "pytext::tests::paths"]:
                raise RuntimeError("Recheck Goose host coverage")
            run(port, "--")
            run(sys.executable, "-B", "scripts/check_goose_imports.py", "--oracle", host / "target/debug/wtime-goose")
            for name in names:
                suite = "test_goose_host" if name.endswith(("::wide_division", "::paths")) else "goose_imports"
                record("tools/wtime-goose", "src/main.rs", [name], suite)

            target = "tools/wtime-conformance/tests/interactions.rs"
            names = exact(conf, ".", target, "--test", "interactions")
            result = run(sys.executable, "-B", "scripts/check_interactions.py", root,
                         *(["--all-features"] if flags else []))
            for name in names:
                prefix = name if name.startswith("t163") else name[:4]
                if not any(line.startswith(prefix + " ") for line in result.splitlines()):
                    raise RuntimeError(f"Missing interaction {name}")
            record(".", target, names, "interactions")


def exact_feature_tests(directory, target, names, config, log):
    selector = ["--lib"] if target == "src/lib.rs" else ["--test", Path(target).stem]
    if target == "src/main.rs":
        selector = ["--bin", "wtime-run"]
    flags = ["--all-features"] if config == "all-features" else []
    cmd = ["cargo", "test", "--locked", *selector, *flags, "--", "--exact", *sorted(names)]
    result = subprocess.run(cmd, cwd=directory, stdout=subprocess.PIPE, stderr=log, text=True,
                            env=dict(os.environ, RUST_TEST_THREADS="4"))
    log.write(result.stdout)
    log.flush()
    result.check_returncode()
    passed = re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M)
    if sorted(passed) != sorted(names):
        raise RuntimeError(f"Different tests selected for {directory.name} {target} {config}")

def compare_http_wire(rows, root, output):
    """Run the same seven HTTP/1 cases in both Rust configurations and the Goose host."""
    cases = [
        "rejects_crlf_injection_and_conflicting_framing_headers",
        "enforces_header_count_header_bytes_and_body_size_caps",
        "skips_1xx_informational_heads_and_rejects_101",
        "enforces_rfc9110_no_body_framing_and_host_header_rules",
        "http_method_matching_is_strictly_case_sensitive",
        "connect_2xx_has_no_body_and_is_never_marked_keep_alive",
        "http_1_0_response_never_emits_chunked_and_rejects_lone_1xx_status",
    ]
    names = ["wasi_http::tests::" + case for case in cases]
    workspace = "tools/wtime-component-host"
    with (output / "http-wire.log").open("w") as log, tempfile.TemporaryDirectory() as work:
        for config in ("default", "all-features"):
            exact_feature_tests(root / workspace, "src/lib.rs", names, config, log)
        exe = build_linux_test(Path(work), "preview2_http", build.find_goosew(None),
                               build.find_prev_wtime_aot(None))
        result = subprocess.check_output([exe, "--allow-files", "/", "--", "wire"], text=True)
        log.write(result)
        if "HTTP/1 wire cases passed" not in result:
            raise RuntimeError("Missing Goose wire assertions")
    for config in ("default", "all-features"):
        for name in names:
            row = rows[workspace, config, "src/lib.rs", name]
            if row["rust"] != "ok" or row["goose"] != "unmapped":
                raise RuntimeError(f"Unexpected HTTP wire comparison {config} {name}")
            row.update(goose="paired-suite" if config == "default" else "shared-port",
                       comparisons=["test_preview2_http:wire"])


def compare_host_units(rows, root, output, hpack, cli):
    """Match the named Rust unit tests to the default host and HTTP/2 ports."""
    if ("Matched 2048 HPACK blocks" not in hpack or
            not all(token in cli for token in ("36/36 including the usage text", "22 accepted argument lists",
                     "two missing serve preopens", "65 Unix path and argument cases", "atomic replacement"))):
        raise RuntimeError("Missing host CLI or HTTP/2 comparison")
    workspace = "tools/wtime-component-host"
    ports = {
        "src/lib.rs": ("hpack", [
            "http2::tests::h2_config_normalized_clamps_rfc_bounds",
            "http2::tests::hpack_int_overflow_and_overlong_encoding_rejected",
            "http2::tests::huffman_decoder_rejects_eos_overlong_padding_zero_padding_and_truncation",
            "http2::tests::huffman_table_satisfies_exact_kraft_equality_and_all_byte_round_trip",
            "http2::tests::preface_and_alpn_helpers_behave_as_documented",
            "http2::tests::raw_frame_header_masks_reserved_stream_id_bit",
        ]),
        "src/main.rs": ("run_args", [
            "tests::parses_all_flags_and_guest_args",
            "tests::parses_compile_allow_precompiled_and_no_http2_flags",
            "tests::parses_non_utf8_unix_paths_without_panicking",
            "tests::parses_serve_subcommand_flags",
            "tests::rejects_invalid_flags",
            "tests::serve_cli_rejects_nonexistent_dir_and_ro_dir_preopens_upfront",
            "tests::write_file_atomically_overwrites_cleanly_and_leaves_no_temp_files",
        ]),
    }
    with (output / "host-unit-tests.log").open("w") as log:
        for target, (adapter, cases) in ports.items():
            for config in ("default", "all-features"):
                # The TLS-enabled case also asserts PEM parsing. The default
                # host only exercises path validation before opening a listener.
                names = [name for name in cases if config == "default" or "serve_cli_rejects" not in name]
                exact_feature_tests(root / workspace, target, names, config, log)
                for name in names:
                    row = rows[workspace, config, target, name]
                    if row["rust"] != "ok" or row["goose"] != "unmapped":
                        raise RuntimeError(f"Unexpected host unit comparison {config} {name}")
                    row.update(goose="paired-suite" if config == "default" else "shared-port",
                               comparisons=[adapter])


def compare_feature_pairs(rows, root, output):
    """Run overlapping Rust cases in both configurations alongside a shared Goose port."""
    with (output / "feature-pairs.log").open("w") as log, tempfile.TemporaryDirectory() as work:
        goosew = build.find_goosew(None)
        bootstrap = build.find_prev_wtime_aot(None)
        cases = {k[3] for k in rows if k[:3] == (".", "default", "crates/wtime-types/src/lib.rs")}
        ordered = "parallel::tests::keeps_order_and_state_per_thread"
        if len(cases) != 15 or ordered not in cases:
            raise RuntimeError("Recheck the type and parallel ports against this revision")
        for config in ("default", "all-features"):
            exact_feature_tests(root / "crates/wtime-types", "src/lib.rs", cases, config, log)
            for name in ("types", "parallel"):
                if name == "parallel":
                    exe = build_linux_test(Path(work), name, goosew, bootstrap, parallel=True)
                else:
                    exe = build_test(Path(work), name, goosew, bootstrap)
                subprocess.run([exe, "--"], check=True, stdout=log, stderr=log, timeout=60)
            for name in cases:
                row = rows[".", config, "crates/wtime-types/src/lib.rs", name]
                if row["goose"] != "unmapped" or row["rust"] != "ok":
                    raise RuntimeError(f"Unexpected type comparison {name}")
                row.update(goose="paired-suite", comparisons=["test_parallel" if name == ordered else "test_types"])

        # A Rust feature flag can change assertions even when the test keeps
        # its name. Record both actual runs but only one Goose comparison.
        # Neither the report nor the per-test count treats this as a second
        # port or proof of a separate Goose execution mode.
        groups = {}
        for (workspace, config, target, name), row in rows.items():
            if row["goose"] != "paired-suite" or config not in ("default", "all-features"):
                continue
            if not (workspace == "." and target.startswith("crates/wtime-runtime/") or
                    workspace == "tools/wtime-component-host" and target == "tests/http2_protocol.rs"):
                continue
            other = "default" if config == "all-features" else "all-features"
            key = (workspace, other, target, name)
            if key in rows and rows[key]["rust"] == "ok" and rows[key]["goose"] == "unmapped":
                groups.setdefault((workspace, target), {})[name] = (key, row["comparisons"])
        for (workspace, target), selected in sorted(groups.items()):
            prefix = "crates/wtime-runtime/" if workspace == "." else ""
            for config in ("default", "all-features"):
                exact_feature_tests(root / workspace / prefix, target.removeprefix(prefix), selected, config, log)
            for key, comparisons in selected.values():
                rows[key].update(goose="shared-port", comparisons=comparisons)


def additional_comparisons(rows, root, output):
    """Distinguish original assertions, paired ports and just the embedded inputs."""
    def run(script, *args):
        path = output / f"{script}.log"
        with path.open("w") as log:
            subprocess.run([sys.executable, "-B", "-u", f"scripts/check_{script}.py", *args],
                           stdout=log, stderr=subprocess.STDOUT, cwd=ROOT, check=True)
        return path.read_text()

    def mark(key, status, adapter):
        row = rows[key]
        if row["goose"] != "unmapped" or row["ignored"] or row["rust"] != "ok":
            raise ValueError(f"Unexpected comparison {key}: {row}")
        row.update(goose=status, comparisons=[adapter])

    aot = root / "tools/wtime-aot"
    subprocess.run(["cargo", "build", "--locked", "--bin", "wtime-aot"], cwd=aot, check=True)
    producers = [root, "--oracle", aot / "target/debug/wtime-aot", "--aot", ROOT / "build/wtime-aot"]
    library_comparisons(rows, run("x64_library", *producers), run("c_backend", *producers))

    log = run("bindgen_original", root)
    replay = log.split("Running original bindgen consumer with the Goose generator\n", 1)[1]
    passed = set(re.findall(r"^test (\w+) \.\.\. ok$", replay, re.M))
    if len(passed) != 13 or "13 passed; 0 failed; 0 ignored" not in replay:
        raise RuntimeError("Incomplete Rust bindgen consumer comparison")
    for name in passed:
        mark(("tools/wtime-bindgen", "all-features", "tests/bindgen.rs", name),
             "goose-generator-rust-consumer", "bindgen_original")

    # The WIT helper enumerates every unit test and refuses an empty extraction.
    subprocess.run(["cargo", "build", "--locked"], cwd=root / "tools/wtime-bindgen", check=True)
    log = run("wit_fixtures", root)
    names = [key for key in rows if key[0] == "tools/wtime-component" and key[3].startswith("wit::tests::")]
    if len(names) != 10 or "Matched 27/27 inputs" not in log:
        raise RuntimeError("Incomplete WIT comparison")
    for key in names:
        mark(key, "fixture-replay", "wit_fixtures")

    # Keep path, identity, replay and diagnostic checks in addition to
    # comparing the original cases under both feature selections.
    subprocess.run(["cargo", "build", "--locked", "-p", "wtime-conformance"], cwd=root, check=True)
    run("reports", "--oracle", root / "target/debug/wtime-conformance")
    conformance_comparisons(rows, root, output)

    log = run("reactor", root)
    integrations = [k for k in rows if k[0] == "tools/wtime-wasi-host" and k[2] == "tests/reactor.rs"]
    if len(integrations) != 14 or "alongside 21 Rust tests" not in log:
        raise RuntimeError("Incomplete reactor comparison")
    for key in integrations:
        mark(key, "paired-suite", "reactor")
    for name in check_reactor.LINUX_CASES:
        mark(("tools/wtime-wasi-host", "all-features", "src/lib.rs", "os_reactor::tests::" + name),
             "paired-suite", "reactor")

    wasi_command_comparisons(rows, run("wasi_run", root))

    log = run("wasip1_files", root)
    results = Counter(re.findall(r"^test (\w+) \.\.\. ok$", log, re.M))
    if results.pop('links_poll_and_renumber') != 2 or len(results) != 7 or set(results.values()) != {2}:
        raise RuntimeError(f"Unexpected Preview 1 filesystem results {results}")
    for name in results:
        mark(("tools/wtime-wasi", "all-features", "tests/wasi_preview1.rs", name),
             "adapted-rust-client", "wasip1_files")

    host = root / "tools/wtime-component-host"
    subprocess.run(["cargo", "build", "--locked", "--lib", "--bin", "wtime-run"], cwd=host, check=True)
    log = run("wasi_threads_original", root, "--oracle", host / "target/debug/wtime-run")
    threads = [k for k in rows if k[:3] == ("tools/wtime-wasi-host", "all-features", "tests/wasi_threads.rs")]
    if (len(threads) != 13 or "15 guest cases from 12/13 Rust WASI thread tests passed" not in log or
            "Embedding ran 18 cases from 13/13 original tests" not in log):
        raise RuntimeError("Incomplete WASI thread comparison")
    for key in threads:
        mark(key, "paired-suite", "wasi_threads_original")

    # test_http2.goose ports these protocol cases. Its additional 2,048
    # dynamic-table vectors use the default Rust library built above.
    log = run("hpack", root)
    if "Matched 2048 HPACK blocks, decoded fields, wire bytes and dynamic table sizes" not in log:
        raise RuntimeError("Incomplete HPACK comparison")
    for name in (
        "rfc7541_appendix_c1_integer_examples",
        "rfc7541_appendix_c2_header_field_representations",
        "rfc7541_appendix_c3_and_c4_requests_raw_and_huffman",
        "rfc7541_appendix_c5_and_c6_responses_with_fifo_eviction",
        "hpack_dynamic_table_size_updates_and_limits_enforced",
        "huffman_round_trip_and_strict_invalid_rejection",
        "rfc9113_frame_validation_rules",
        "rfc9113_continuation_contiguity_and_splitting",
        "rfc9113_header_and_pseudo_header_validation",
        "dos_guard_rapid_reset_empty_data_and_control_flood",
    ):
        mark(("tools/wtime-component-host", "default", "tests/http2_protocol.rs", name),
             "paired-suite", "hpack")

    compare_http_wire(rows, root, output)
    compare_host_units(rows, root, output, log, run("run_args", root, "--strict-usage"))
    log = run("h2_client", root)
    for name in check_h2_client.CASES:
        if log.count(f"test {name} ... ok") < 2:
            raise RuntimeError(f"Incomplete HTTP/2 client comparison for {name}")
        mark(("tools/wtime-component-host", "default", "tests/http2_protocol.rs", name),
             "paired-suite", "h2_client")


# Record only named Rust tests selected by a successful comparison. The
# Goose part is a port or fixture replay at suite level, so retain the gap
# for each individual test rather than inferring assertion-level parity.
RUNTIME_ADAPTERS = (
    "calls", "typed", "core_api", "control_maps", "counters", "plans", "compact", "bindings",
    "compact_memory", "register", "runtime_limits", "backtraces", "memory", "shared_workers", "gc",
    "continuations", "registry", "rollback", "instructions", "lowered", "cursors", "tiers",
)

CARGO_TRACE = r'''#!/usr/bin/env -S python3 -B
import json
import os
from pathlib import Path
import re
import subprocess
import sys

args = sys.argv[1:]
cargo = os.environ["REAL_CARGO"]
if not args or args[0] != "test" or "--no-run" in args:
    os.execv(cargo, [cargo, *args])
result = subprocess.run([cargo, *args], stdout=subprocess.PIPE)
sys.stdout.buffer.write(result.stdout)
if result.returncode == 0:
    names = re.findall(r"^test (\S+) \.\.\. ok$", result.stdout.decode(), re.M)
    if names:
        with open(os.environ["CARGO_TEST_SELECTION"], "a") as out:
            out.write(json.dumps([str(Path.cwd()), args, names]) + "\n")
sys.exit(result.returncode)
'''


def runtime_comparisons(rows, root, output):
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        cargo = tmp / "cargo"
        cargo.write_text(CARGO_TRACE)
        cargo.chmod(0o700)
        selected = tmp / "selected"
        env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", REAL_CARGO=shutil.which("cargo"),
                   CARGO_TEST_SELECTION=str(selected))
        for adapter in RUNTIME_ADAPTERS:
            log = output / f"runtime-{adapter}.log"
            selected.write_text("")
            with log.open("w") as stream:
                cmd = [sys.executable, "-B", f"scripts/check_{adapter}.py", root]
                result = subprocess.run(cmd, env=env, cwd=ROOT, stdout=stream, stderr=subprocess.STDOUT)
                if result.returncode:
                    raise RuntimeError(f"{adapter} failed, see {log}")
                if adapter == "typed":
                    # The adapter compares captured fixtures. Execute them as well.
                    typed = build_test(tmp, "typed", build.find_goosew(None), build.find_prev_wtime_aot(None))
                    subprocess.run([typed, "--allow-files", "/", "--", ROOT / "tests/fixtures"], check=True,
                                   stdout=stream, stderr=subprocess.STDOUT)
            for line in selected.read_text().splitlines():
                cwd, args, names = json.loads(line)
                # The compact and register adapters instrument disposable
                # copies under the same crate path.
                if Path(cwd).parts[-2:] != ("crates", "wtime-runtime") and "wtime-runtime" not in args:
                    continue
                if "--lib" in args:
                    target = "src/lib.rs"
                elif "--test" in args:
                    target = "tests/" + args[args.index("--test") + 1] + ".rs"
                else:
                    continue
                config = "all-features" if "--all-features" in args else "default"
                for name in names:
                    key = (".", config, "crates/wtime-runtime/" + target, name)
                    if key not in rows and Path(cwd) != root / "crates/wtime-runtime":
                        print(f"{adapter} additional instrumentation test {name}", flush=True)
                        continue
                    row = rows[key]
                    if row["goose"] == "unmapped":
                        row["goose"] = "paired-suite"
                    row.setdefault("comparisons", []).append(adapter)
            print(f"Completed runtime comparison {adapter}", flush=True)
    # These three adapters launch whole Cargo test executables directly
    # after --no-run, then capture their inputs in an instrumented copy.
    for suite, adapter in (("proposals", "runtime_limits"), ("register_parity_regressions", "runtime_limits"),
                           ("multi_tier_fuzz", "tiers")):
        for key, row in rows.items():
            if key[:3] == (".", "all-features", f"crates/wtime-runtime/tests/{suite}.rs") and not row["ignored"]:
                row.update(goose="paired-suite", comparisons=[adapter])


def replay_host_calls(rows, root, output, tmp, harness):
    rev = revision(root)
    source = check_component.instrument(tmp, root, rev)
    for config in ("all-features", "default"):
        capture = tmp / config
        capture.mkdir()
        with (output / f"component-host-{config}.log").open("w") as log:
            records = check_component.capture(capture, host=True, source=source,
                                               all_features=config == "all-features", log=log)
        calls = check_component.pack(records)
        check_component.replay(capture, harness, calls, host=config == "all-features")
        # A thread name identifies a case only within its configuration.
        # Subprocesses and worker threads may lack a test name entirely.
        named = Counter(r[0] for r in calls["calls"])
        for name, count in sorted(named.items()):
            matches = [v for (workspace, mode, _, case), v in rows.items()
                       if workspace == "tools/wtime-component-host" and mode == config and case == name]
            if len(matches) != 1 or matches[0]["ignored"]:
                print(f"{config} component calls without a unique test: {name} ({count})", flush=True)
                continue
            row = matches[0]
            if row["goose"] == "unmapped":
                row.update(goose="call-replay", fixture="host-decoder-" + rev[:8])
            row["component_calls"] = count
        print(f"Completed component host comparison {config}", flush=True)


def replay_calls(rows, root, output):
    # The fixtures contain individual calls and expected diagnostics. Do not
    # infer that the surrounding Rust assertions also ran against Goose.
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        goosew, bootstrap = build.find_goosew(None), build.find_prev_wtime_aot(None)
        harness = build_test(tmp, "frontend", goosew, bootstrap)
        if check_frontend.replay(tmp, harness):
            raise RuntimeError("Frontend replay failed")
    frontend = json.loads(gzip.decompress(check_frontend.FIXTURE.read_bytes()))
    component = json.loads(gzip.decompress(check_component.FIXTURE.read_bytes()))
    check_component.check(component)
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        harness = build_test(tmp, "component", goosew, bootstrap)
        check_component.replay(tmp, harness, component)
        replay_host_calls(rows, root, output, tmp, harness)
    for name, count in Counter(call[0] for call in component["calls"]).items():
        row, = [v for (workspace, config, _, test), v in rows.items()
                if workspace == "tools/wtime-component" and config == "all-features" and test == name]
        row.update(goose="call-replay", calls=count, fixture=component["revision"])

    # Share a Goose replay across configurations only if the complete input
    # and result traces match, including feature masks, limits and diagnostics.
    rev = revision(root)
    for config in ("all-features", "default"):
        with tempfile.TemporaryDirectory() as work, (output / f"frontend-{config}.log").open("w") as log:
            fresh = check_frontend.capture(Path(work), reference=root, revision=rev,
                                           all_features=config == "all-features", log=log)
        if fresh != dict(frontend, revision=rev):
            raise RuntimeError(f"Recorded frontend calls changed for {config}")
        for name, count in Counter(call[1] for call in fresh["calls"]).items():
            row, = [v for (workspace, mode, _, test), v in rows.items()
                    if workspace == "." and config == mode and test == name]
            row.update(goose="call-replay", calls=count, fixture=rev)

    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        profiles = build_test(tmp, "profiles", goosew, bootstrap)
        subprocess.run([profiles, "--allow-files", "/", "--"], check=True, cwd=ROOT, timeout=60)
        cases = [v for k, v in rows.items()
                 if k[:3] == (".", "all-features", "crates/wtime-runtime/tests/feature_profiles.rs")]
        if len(cases) != 28:
            raise RuntimeError("Recheck the feature profile port against this revision")
        for row in cases:
            row.update(goose="paired-suite", comparisons=["test_profiles"])
        trace = tmp / "matrix"
        with (output / "matrix.log").open("w") as log:
            subprocess.run([sys.executable, "-B", "scripts/check_aot_matrix.py", "--reference", root,
                            "--save", trace], check=True, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
        for case in trace.glob("[0-9]*"):
            name = (case / "test").read_text()
            row = rows["tools/wtime-aot", "all-features", "src/lib.rs", name]
            row.update(goose="call-replay", fixture="x64-oracle")
            row["calls"] = row.get("calls", 0) + (case / "input").read_bytes().count(b"call ")


def save(rows, output, rust, errors):
    tested = {"goose-cli", "goose-c-library", "goose-tier-library"}
    selected = {key[:3] for key, row in rows.items() if row["goose"] != "unmapped"}
    for key, row in rows.items():
        if row["goose"] == "unmapped":
            if row["ignored"]:
                row["goose"] = "ignored"
            elif key[:3] in selected:
                row["goose"] = "not-selected"
        if row["goose"] in tested:
            row.pop("issue")
    counts = dict(Counter(r["goose"] for r in rows.values()))
    report = dict(rust_revision=rust,
                  goose_revision=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
                  platform=subprocess.check_output(["rustc", "-vV"], text=True).strip(),
                  counts=counts, errors=errors,
                  cases=[dict(workspace=group, configuration=config, target=target, name=case, **row)
                         for (group, config, target, case), row in sorted(rows.items())])
    (output / "coverage.json").write_text(json.dumps(report, indent=2) + "\n")
    with (output / "coverage.tsv").open("w", newline="") as stream:
        fields = ["workspace", "configuration", "target", "name", "rust", "goose", "evidence", "pinned_reader", "issue"]
        writer = csv.DictWriter(stream, fields, delimiter="\t", lineterminator="\n", restval="-", extrasaction="ignore")
        writer.writeheader()
        for case in report["cases"]:
            evidence = case.get("fixture", "-")
            if "comparisons" in case:
                evidence = ",".join(sorted(set(case["comparisons"])))
            if "invocations" in case:
                evidence = f"{case['invocations']} producer calls"
            writer.writerow(dict(case, evidence=evidence))
    print(f"{len(rows)} entries including repeated configurations", counts, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="clean Rust checkout with locked test sources")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--game", type=Path, help="gdev game.wasm for the opt-in AOT test")
    parser.add_argument("--scriptw-dir", type=Path, help="directory with smoke.wasm and smoke.wasm.runtime.wasm")
    parser.add_argument("--arm-qemu", type=Path, help="run the ARM64 oracle groups with this QEMU executable")
    parser.add_argument("--arm-cc", default="zig cc -target aarch64-linux-gnu")
    args = parser.parse_args()
    root = args.reference.resolve(strict=True)
    output = args.out_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    rust = revision(root)
    harnesses = list(reference.inventory(root))
    (output / "inventory.json").write_text(json.dumps(harnesses, indent=2) + "\n")
    rows, errors = rust_runs(root, output, harnesses)
    try:
        scriptw = args.scriptw_dir.resolve(strict=True) if args.scriptw_dir else None
        observations(rows, root, output, scriptw)
        x64_unit_comparisons(rows, root, scriptw, args.game)
        if args.arm_qemu:
            arm_oracle_comparisons(rows, root, output, args)
    except Exception as exc:
        errors.append(str(exc))
        raise
    finally:
        save(rows, output, rust, errors)
    if errors:
        raise SystemExit(f"Reference failures recorded in {output / 'coverage.json'}")


if __name__ == "__main__":
    main()

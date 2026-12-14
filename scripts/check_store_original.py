"""Run selected original Store integration tests with each compiler on the Rust Store."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
from test import build_test

# Change module construction alone. Leave the host's copying collector,
# RootScope and element-by-element reads, writes and checks intact.
ADAPTER = r"""
fn compile_image(engine: &Engine, wasm: impl AsRef<[u8]>) -> wtime_aot_host::Result<Module> {
    compile_profile(engine, wasm, false, false)
}

fn compile_profile(engine: &Engine, wasm: impl AsRef<[u8]>, fuel: bool, omit_version: bool)
    -> wtime_aot_host::Result<Module> {
    let bytes = compile_bytes(wasm, fuel, omit_version);
    // The test directory is private and the compiler is the local build.
    unsafe { Module::deserialize(engine, &bytes) }
}

fn compile_bytes(wasm: impl AsRef<[u8]>, fuel: bool, omit_version: bool) -> Vec<u8> {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    let src = dir.join("test.wasm");
    let dst = dir.join("test.cwasm");
    std::fs::write(&src, wasm).unwrap();
    if dst.exists() { std::fs::remove_file(&dst).unwrap(); }
    let status = if omit_version {
        std::process::Command::new(std::env::var_os("GOOSE_EMBED").unwrap())
            .arg("--allow-files").arg(&dir).arg("--").arg(&src).arg(&dst).status().unwrap()
    } else {
        let mut cmd = std::process::Command::new(std::env::var_os("GOOSE_RUN").unwrap());
        cmd.arg("compile");
        if fuel { cmd.arg("--fuel"); }
        cmd.arg(&src).arg("-o").arg(&dst).status().unwrap()
    };
    assert!(status.success());
    std::fs::read(dst).unwrap()
}
"""

LAYOUT_ADAPTER = r"""
fn configured_bytes(wasm: &[u8], order: &[u32], profile: &[u8], specs: &[CrossModuleInline])
    -> Result<Vec<u8>, String> {
    session_bytes(wasm, order, profile, specs, std::path::Path::new(""), StoreContextRestore::Inline, 0)
}

fn session_bytes(wasm: &[u8], order: &[u32], profile: &[u8], specs: &[CrossModuleInline],
                 cache: &std::path::Path, policy: StoreContextRestore, expected: usize)
    -> Result<Vec<u8>, String> {
    compile_generation(wasm, order, profile, specs, cache, policy, expected, None)
}

fn compile_generation(wasm: &[u8], order: &[u32], profile: &[u8], specs: &[CrossModuleInline],
                      cache: &std::path::Path, policy: StoreContextRestore, expected: usize,
                      previous: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    let src = dir.join("ordered.wasm");
    let dst = dir.join("ordered.cwasm");
    let layout = dir.join("order");
    let pgo = dir.join("profile");
    let inlines = dir.join("inlines");
    std::fs::write(&src, wasm).unwrap();
    std::fs::write(&layout, order.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    std::fs::write(&pgo, profile).unwrap();
    let mut blob = vec![];
    for leaf in specs {
        blob.extend_from_slice(&leaf.import_idx.to_le_bytes());
        blob.extend_from_slice(&leaf.export_func_idx.to_le_bytes());
        blob.extend_from_slice(&(leaf.wasm_body_module_bytes.len() as u32).to_le_bytes());
        blob.extend_from_slice(&leaf.wasm_body_module_bytes);
    }
    std::fs::write(&inlines, blob).unwrap();
    if dst.exists() { std::fs::remove_file(&dst).unwrap(); }
    let mut cmd = std::process::Command::new(std::env::var_os("GOOSE_EMBED").unwrap());
    cmd.arg("--allow-files").arg(&dir).arg("--").arg(src).arg(&dst).arg(layout)
        .arg(pgo).arg(inlines).arg(cache).arg(std::env::var_os("GOOSE_BUILD_ID").unwrap())
        .arg(if matches!(policy, StoreContextRestore::Shared) { "shared" } else { "inline" });
    if let Some(prior) = previous {
        let path = dir.join("previous.wasm");
        std::fs::write(&path, prior).unwrap();
        cmd.arg(path);
    }
    let out = cmd.output().unwrap();
    if !out.status.success() {
        assert_eq!(out.status.code(), Some(1));
        assert!(!dst.exists());
        return Err(String::from_utf8(out.stderr).unwrap());
    }
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected.to_string(), "reused bodies");
    Ok(std::fs::read(dst).unwrap())
}

fn cached_module(engine: &Engine, wasm: &[u8], cache: &std::path::Path, policy: StoreContextRestore,
                 expected: usize) -> Result<Module, String> {
    let bytes = session_bytes(wasm, &[], &[], &[], cache, policy, expected)?;
    Ok(unsafe { Module::deserialize(engine, &bytes) }.unwrap())
}

fn compile_layout(engine: &Engine, wasm: &[u8], order: &[u32], policy: StoreContextRestore) -> Result<Module, String> {
    let bytes = session_bytes(wasm, order, &[], &[], std::path::Path::new(""), policy, 0).inspect_err(|msg| {
        assert!(msg.starts_with("layout ordinal ") || msg.starts_with("duplicate layout ordinal "), "{msg}");
    })?;
    Ok(unsafe { Module::deserialize(engine, &bytes) }.unwrap())
}
"""


ROOT_CHECK = r"""
#[test]
fn nested_roots() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying).wasm_gc(true).gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let wasm = wat::parse_file(std::env::var_os("ROOT_TEST").unwrap()).unwrap();
    for module in [Module::new(&engine, &wasm).unwrap(), compile_image(&engine, &wasm).unwrap(),
                   compile_layout(&engine, &wasm, &[4, 3, 2, 1, 0], StoreContextRestore::Inline).unwrap()] {
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        let before = store.gc_count();
        assert_eq!(run.call(&mut store, 20000).unwrap(), 40044);
        assert!(store.gc_count() > before);
    }
}
"""


SPILL = "integer_spill_operands_match_wrapping_reference"
OUTLINE = "outlined_fixed_allocations_keep_roots_and_unwind_on_oom"
SCRIPTW = "real_scriptw_r_and_p_load_into_shared_engine"
# Emit the failures in CI. Only the exact known failure in each of these
# tests may pass the optional baseline check.
LAYOUT_GAPS = {
    SPILL: "assertion failed: text.len() + 32 < wave1_bytes",
    OUTLINE: "assertion `left == right` failed: cold=true prefix=4",
}
INCREMENTAL = "store_cdylib_incremental_cache_bit_exact_and_reuses_unchanged"
STORE_CASES = (
    INCREMENTAL,
    "config_pgo_profile_and_cross_module_inlines_native",
    "serialized_module_compatibility_tracks_cross_module_inlines",
    "precompile_layout_preserves_function_identity_and_calls",
    "precompiled_module_deserializes_across_opt_levels_and_reports_image_range",
    "cross_module_exceptions_wasm_and_host_thrown",
    "callee_saved_gc_regs_relocate_across_calls_reentry_and_tail_calls",
    "custom_descriptors_gc_relocation_snapshot_and_feature_gate",
    "exact_defined_enforced_in_host_global_table_and_imports",
    "host_and_guest_notifications_share_one_wait_queue",
    "shared_memory_multithreaded_atomics_wait_notify_and_grow",
    "cross_instance_tail_calls_preserve_the_suspended_callers_context",
    "local_indirect_tail_calls_reuse_frames_and_stack_arguments",
    "compact_v3_large_frame_roots_survive_minor_and_major_gc",
    "multi_module_r_and_p_linking_globals_tables_memory_and_multivalue",
    "generational_minor_gc_write_barriers_preserve_old_to_young_edges",
    "store_snapshot_roundtrips_gc_heap_funcrefs_globals_memory_and_weak_state",
    "store_snapshot_portable_bytes_roundtrip_across_engines_with_shifted_canon_ids",
    "store_snapshot_with_externs_roundtrips_host_payloads_and_weak_handles_across_engines",
    "restore_discards_initial_data_in_aliasable_private_pages",
    "serialized_wtms0002_starts_with_elf_and_zero_copy_file_range_roundtrips",
    "interrupt_finite_compute_and_reuse_store",
    "interrupt_handle_preempts_infinite_wasm_loop_and_recovers",
    "aggregate_linear_memory_budget_tracks_guest_growth_and_last_owner",
    "host_import_preserves_callee_saved_xmm8_13_across_c_abi",
    "snapshot_restore_preserves_grown_imports_without_replaying_start",
    "loop_list_scheduler_preserves_call_result_raw_dependencies",
    "tail_argument_area_can_grow_on_each_trip_through_a_cycle",
    "reentrant_host_wasm_gc_stack_walking_and_cycles",
    "store_memoryless_transitive_cross_module_call_preserves_r13_r14_gc_and_scalars",
    "recoverable_gc_oom_and_bulk_i8_array_copy",
    "single_local_gc_alloc_loop_and_spilled_folded_batch_survive_minor_gc",
    "minor_gc_preserves_nursery_headroom_for_large_array_alloc",
    "dynamic_array_traps_and_nullable_join_recover",
    "dynamic_array_segment_initializers_return_the_array_base",
    "outlined_constant_arrays_collect_at_non_loop_sites",
    "edge_alloc_fold_stub_dedup_minor_root_skips_and_warm_restore",
    *LAYOUT_GAPS,
)


def scriptw_pair(source):
    # The upstream test silently returns if its machine-local paths are
    # absent. Read both modules unconditionally when the caller opts in.
    start = source.index(f"fn {SCRIPTW}()")
    paths = source.index("    let p_path =", start)
    skip = source.index("    if !p_path.exists()", paths)
    engine = source.index("    let engine =", skip)
    end = source.index("\n}", engine) + 2
    body = ('    let dir = std::path::PathBuf::from(std::env::var_os("SCRIPTW_DIR").unwrap());\n'
            + source[paths:skip] + source[engine:end])
    assert body.count("Module::new(") == 2 and body.count("assert!(") == 4
    return "".join(f"\n#[test]\nfn {SCRIPTW}_{label}() {{\n" + body.replace("Module::new(", ctor)
                   for label, ctor in (("rust", "Module::new("), ("goose", "compile_image(")))


def spill_values(source):
    # Keep the original test. Add a second copy so a size failure cannot
    # prevent the independent numerical checks from running on both widths.
    start = source.index(f"fn {SPILL}()")
    layout = source.index("        let wave1_bytes =", start)
    values = source.index("        let mut store =", layout)
    end = source.index("\n}", values) + 2
    assert "assert!(text.len() + 32 < wave1_bytes);" in source[layout:values]
    assert "assert_eq!(actual, acc);" in source[values:end]
    return ("\n#[test]\n" + source[start:layout].replace(SPILL, "spill_values")
            + '        println!("{ty} text length {} bytes", text.len());\n'
            + source[values:end])


def outline_values(source):
    # The original checks the call opcode and exact helper prologue
    # before running the allocation, collection and recovery assertions.
    start = source.index(f"fn {OUTLINE}()")
    layout = source.index("        let f = module.functions()", start)
    values = source.index("        let mut store =", layout)
    end = source.index("\n}", values) + 2
    assert "assert_eq!(calls, expected," in source[layout:values]
    assert "Trap::AllocationTooLarge" in source[values:end]
    return ("\n#[test]\n" + source[start:layout].replace(OUTLINE, "outline_values")
            + source[values:end])


def tail_pairs(source):
    # The original builds the caller through a specialized Rust API,
    # so replacing Module::new only exercises a Goose callee. Also run
    # the original assertions with a Goose caller and each callee.
    start = source.index("fn check_suspended_caller(")
    body = source.index("    let r = parse_wat(", start)
    end = source.index("\n}", body) + 2
    caller = "Module::new_with_store_context_restore(engine, &p, policy)"
    callee = "Module::new(engine, &r)"
    test = source[body:end]
    assert test.count(caller) == test.count(callee) == 1
    test = test.replace(caller, "compile_image(engine, &p)")
    return "".join(
        f"\n#[test]\nfn goose_caller_{name}_callee() {{\n    let engine = &default_engine();\n"
        + test.replace(callee, constructor)
        for name, constructor in (("goose", "compile_image(engine, &r)"), ("rust", callee))
    )


def check_gaps(binary, host, env, allow_known):
    failures = []
    for case, marker in LAYOUT_GAPS.items():
        result = subprocess.run([binary, "--exact", case], cwd=host, env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=30)
        print(result.stdout, flush=True)
        if result.returncode == 0:
            assert "1 passed" in result.stdout, case
            continue
        if result.returncode != 101 or marker not in result.stdout:
            result.check_returncode()
        failures.append(case)
    print(f"Goose failed {len(failures)} of {len(STORE_CASES)} selected Store tests", flush=True)
    for case in failures:
        print(f"KNOWN FAILURE: {case}", flush=True)
    if failures and not allow_known:
        raise SystemExit(1)


def stack_profiles(source):
    """Keep the original engine options, including the two metered guests."""
    assert source.count("#[test]") == 29 and source.count("#[ignore") == 1
    none = "Module::new(&engine_on_none, &wasm)"
    assert source.count(none) == 1
    source = source.replace(none, "compile_profile(&engine_on_none, &wasm, false, true)")
    for name in ("call_async_fuel_async_yield_interval_inside_continuation_and_cancellation_drop",
                 "host_resumable_call_multi_yield_gc_relocation_and_fuel"):
        start = source.index(f"fn {name}()")
        end = source.index("\n}", start)
        body = source[start:end]
        ctor = "Module::new(&engine, &wasm)"
        assert ".consume_fuel(true)" in body and body.count(ctor) == 1
        source = source[:start] + body.replace(ctor, "compile_profile(&engine, &wasm, true, false)") + source[end:]
    return source


def incremental_options(source):
    # The Rust Engine keeps its directory private. Forward the same paths
    # to the embedding and assert actual hits in addition to the upstream
    # checks for byte identity, file creation and execution.
    start = source.index(f"fn {INCREMENTAL}()")
    end = source.index("\n}", start)
    body = source[start:end]
    inline = "StoreContextRestore::Inline"
    for old, new in (
        ("Module::new(&cold_engine, &wasm_v2)",
         f'cached_module(&cold_engine, &wasm_v2, &dir.join("cold"), {inline}, 0)'),
        ("Module::new(&inc_engine, &wasm_v1)", f"cached_module(&inc_engine, &wasm_v1, &dir, {inline}, 0)"),
        ("Module::new(&inc_engine, &wasm_v2)", f"cached_module(&inc_engine, &wasm_v2, &dir, {inline}, 3)"),
        ("let shared = |engine|", "let shared = |engine, path: &std::path::Path, hits|"),
        ("Module::new_with_store_context_restore(engine, &wasm_v2, StoreContextRestore::Shared)",
         "cached_module(engine, &wasm_v2, path, StoreContextRestore::Shared, hits)"),
        ("shared(&cold_engine)", 'shared(&cold_engine, &dir.join("cold"), 0)'),
        ("for _ in 0..2", "for pass in 0..2"),
        ("shared(&inc_engine)", "shared(&inc_engine, &dir, pass * 4)"),
        ("shared(&uncached)", 'shared(&uncached, std::path::Path::new(""), 0)'),
        ("""Module::new_with_store_context_restore(
            &inc_engine,
            &wasm_v2,
            StoreContextRestore::Inline,
        )""", f"cached_module(&inc_engine, &wasm_v2, &dir, {inline}, 4)"),
    ):
        assert body.count(old) == 1, old
        body = body.replace(old, new)
    return source[:start] + body + source[end:]


def store_options(source):
    # Capture the actual settings before Rust takes ownership. Preserve the
    # original engines and their compatibility and execution assertions.
    for cfg, specs, name in (
        ("cm_cfg", "CrossModuleInline::new(0, callee_wasm, 0)", "mix_specs"),
        ("cfg_one", "CrossModuleInline::new(0, leaf_one_wasm.clone(), 0)", "one_specs"),
    ):
        line = f"{cfg}.cross_module_inlines(vec![{specs}]);"
        assert source.count(line) == 1
        source = source.replace(line, f"let {name} = vec![{specs}];\n    {cfg}.cross_module_inlines({name}.clone());")
    for before, after in (
        ("pgo_cfg.pgo_profile(Some(profile));",
         "let pgo_data = profile.to_v2_bytes().unwrap();\n    pgo_cfg.pgo_profile(Some(profile));"),
        ("Module::new(&pgo_engine, &pgo_wasm)",
         "unsafe { Module::deserialize(&pgo_engine, &configured_bytes(&pgo_wasm, &[], &pgo_data, &[]).unwrap()) }"),
        ("Module::new(&cm_engine, &caller_wasm)",
         "unsafe { Module::deserialize(&cm_engine, &configured_bytes(&caller_wasm, &[], &[], &mix_specs).unwrap()) }"),
        ("engine_one\n        .precompile_module(&caller_wasm)",
         "configured_bytes(&caller_wasm, &[], &[], &one_specs)"),
    ):
        assert source.count(before) == 1, before
        source = source.replace(before, after)
    return source


def compare(host, runner, tmp, suite, cases, allow_known=False, embedding=None, scriptw_dir=None):
    result = subprocess.run(["cargo", "test", "--locked", "--test", suite,
                             "--message-format=json", "--no-run"], cwd=host,
                            check=True, stdout=subprocess.PIPE)
    libs = {}
    for line in result.stdout.splitlines():
        record = json.loads(line)
        if record.get("reason") != "compiler-artifact":
            continue
        if record["target"]["name"] == suite:
            original = Path(record["executable"])
        for path in record["filenames"]:
            if path.endswith(".rlib"):
                libs[record["target"]["name"]] = Path(path)
    source = (host / f"tests/{suite}.rs").read_text()
    if suite == "gc_array_bulk":
        assert source.count("Module::new(") == source.count("#[test]") == 2
    if suite == "stack_switching":
        source = stack_profiles(source)
    for case in cases:
        assert f"fn {case}()" in source, case
    adapted = tmp / f"{suite}.rs"
    extra = ROOT_CHECK + tail_pairs(source) if suite == "store_suite" else ""
    if extra:
        if scriptw_dir:
            extra += scriptw_pair(source)
        extra += LAYOUT_ADAPTER
        extra += (Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/store_options.rs.in").read_text()
        source = incremental_options(store_options(source))
        start = source.index("fn precompile_layout_preserves_function_identity_and_calls()")
        end = source.index("\n}", start)
        ordered = "Module::new_with_store_context_restore_and_layout(&engine, &wasm, policy, order)"
        stock = "Module::new_with_store_context_restore(&engine, &wasm, policy)"
        body = source[start:end]
        assert body.count(ordered) == body.count(stock) == 1
        source = (source[:start] + body.replace(ordered, "compile_layout(&engine, &wasm, order, policy)")
                  .replace(stock, "compile_layout(&engine, &wasm, &[], policy)") + source[end:])
        # Goose has one automatic compilation policy. Supply the original
        # file bytes directly to both compiler-disabled load paths.
        precompile = 'compile_engine.precompile_module(&wasm).expect("precompile")'
        assert source.count(precompile) == 1
        source = source.replace(precompile, 'compile_bytes(&wasm, false, false)').replace(
            "let compile_engine = Engine::new(&compile_cfg)", "let _compile_engine = Engine::new(&compile_cfg)")
        source += spill_values(source) + outline_values(source)
        for args in ("&engine, &wasm", "engine, &p"):
            ctor = f"Module::new_with_store_context_restore({args}, policy)"
            assert source.count(ctor) == 1
            source = source.replace(ctor, f"compile_layout({args}, &[], policy)")
    adapted.write_text(source.replace("Module::new(", "compile_image(") + ADAPTER + extra)
    binary = tmp / suite
    cmd = ["rustc", "--edition", "2024", "--test", adapted, "-L",
           f"dependency={libs['wtime_aot_host'].parent}", "-o", binary]
    for name in ("wtime_aot_host", "wat", "wtime_aot", "sha2"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    subprocess.run(cmd, check=True, cwd=host)
    fixture = Path(__file__).resolve().parents[1] / "tests/fixtures/c-api/gc-roots.wat"
    env = dict(os.environ, TMPDIR=str(tmp), IMAGE_DIR=str(tmp), GOOSE_RUN=str(runner), ROOT_TEST=str(fixture))
    if embedding:
        env["GOOSE_EMBED"] = str(embedding)
        env["GOOSE_BUILD_ID"] = hashlib.sha256(embedding.read_bytes()).hexdigest()
    for label, exe in (("Rust", original), ("Goose", binary)):
        print(f"Running {suite}.rs with {label} images on the original Rust Store", flush=True)
        selected = cases if exe == original else [
            case for case in cases if case not in LAYOUT_GAPS
        ]
        subprocess.run([exe, "--test-threads=1", "--exact", *selected],
                       cwd=host, env=env, check=True, timeout=120)
    if extra:
        if scriptw_dir:
            env["SCRIPTW_DIR"] = str(scriptw_dir.resolve(strict=True))
            for label in ("rust", "goose"):
                case = f"{SCRIPTW}_{label}"
                result = subprocess.run([binary, "--exact", case], cwd=host, env=env,
                                        stdout=subprocess.PIPE, text=True, timeout=300)
                print(result.stdout, flush=True)
                result.check_returncode()
                assert "1 passed" in result.stdout, case
        else:
            print(f"SKIPPED: {SCRIPTW} requires --scriptw-dir", flush=True)
        print("Checking nested stack roots and cross-instance tail calls", flush=True)
        subprocess.run([binary, "--test-threads=1", "--exact", "nested_roots", "incremental_roots",
                        "goose_caller_rust_callee", "goose_caller_goose_callee", "configured_calls", "profile_order"],
                       cwd=host, env=env, check=True, timeout=30)
        # All module compilations use the same private input and output paths.
        subprocess.run([binary, "--test-threads=1", "--exact", "spill_values", "outline_values", "--nocapture"],
                       cwd=host, env=env, check=True, timeout=30)
        check_gaps(binary, host, env, allow_known)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_store", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--scriptw-dir", type=Path, help="directory with smoke.wasm and smoke.wasm.runtime.wasm")
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    parser.add_argument("--allow-known", action="store_true",
                        help="accept only the listed x64 compiler gaps after reporting all failures")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        host = args.rust_store.resolve() / "tools/wtime-aot/host"
        runner = args.runner.resolve(strict=True)
        compare(host, runner, Path(work).resolve(), "gc_array_bulk", ())
        compiler = build_test(Path(work).resolve(), "store_compile", args.goosew, args.wtime_aot)
        compare(host, runner, Path(work).resolve(), "stack_switching", (), embedding=compiler)
        compare(host, runner, Path(work).resolve(), "store_suite", STORE_CASES, args.allow_known,
                embedding=compiler, scriptw_dir=args.scriptw_dir)

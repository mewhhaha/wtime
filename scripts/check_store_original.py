"""Compare native producers on the Rust Store and run standalone host API ports."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from test import build_linux_test, build_test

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
    compile_flags(wasm, fuel, omit_version, &[])
}

fn compile_flags(wasm: impl AsRef<[u8]>, fuel: bool, omit_version: bool, flags: &[&str]) -> Vec<u8> {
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
        cmd.arg("compile").args(flags);
        if fuel { cmd.arg("--fuel"); }
        cmd.arg(&src).arg("-o").arg(&dst).status().unwrap()
    };
    assert!(status.success());
    std::fs::read(dst).unwrap()
}
"""

BOUNDARY_ADAPTER = r"""
fn metered_boundary(engine: &Engine, wasm: impl AsRef<[u8]>) -> wtime_aot_host::Result<Module> {
    compile_profile(engine, wasm, true, false)
}

fn boundary_image(engine: &Engine, wasm: impl AsRef<[u8]>) -> wtime_aot_host::Result<Vec<u8>> {
    let mut flags = vec![];
    if engine.get_spectre_mitigations() { flags.push("--spectre"); }
    if engine.get_epoch_interruption() { flags.push("--epoch"); }
    Ok(compile_flags(wasm, false, false, &flags))
}

fn boundary_module(engine: &Engine, wasm: impl AsRef<[u8]>) -> wtime_aot_host::Result<Module> {
    let image = boundary_image(engine, wasm)?;
    // The test directory is private and the compiler is the local build.
    unsafe { Module::deserialize(engine, &image) }
}
"""


def boundary_profiles(source):
    # Keep all Rust compiler entry assertions. Also compile each original
    # negative input through the Goose Store with the same feature disabled.
    first = source.index("fn engine_policy_follows_shared_memory_and_serialized_code()")
    prefix, body = source[:first], source[first:]
    switches = re.findall(r"Config::(?:wasm_)?(\w+),", prefix)
    if len(switches) != 13:
        raise ValueError("review disabled feature cases")
    names = json.dumps(["simd128" if name == "simd" else name for name in switches])
    marker = "    for &(switch, wat) in cases {"
    assert prefix.count(marker) == 1
    prefix = prefix.replace(marker, f"""
    let names = {names};
    assert_eq!(names.len(), cases.len());
    for (disabled, &(switch, wat)) in names.into_iter().zip(cases) {{
        assert!(feature_image(wasm(wat), disabled).is_err(), "{{disabled}} accepted {{wat}}");
        checked_image(&Engine::new(switch(&mut Config::new(), false)).unwrap(),
                      wasm("(module)"), disabled).unwrap();
""")
    body, count = re.subn(r"\b(engine(?:_default|_spectre)?|source)\s*\.precompile_module\(",
                          r"boundary_image(&\1, ", body)
    if count != 9 or ".precompile_module(" in body:
        raise ValueError("review boundary compiler calls")
    start = body.index("fn fuel_charges_initialization_and_each_entry()")
    end = body.index("\n}", start)
    debit = body[start:end]
    assert debit.count("Module::new(") == 1
    body = body[:start] + debit.replace("Module::new(", "metered_boundary(") + body[end:]
    return prefix + body.replace("Module::new(", "boundary_module(")

FEATURE_ADAPTER = r"""
// Test adapter only. Use the original host to load each configuration.
fn feature_image(wasm: impl AsRef<[u8]>, disabled: &str) -> Result<Vec<u8>, String> {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    let src = dir.join("features.wasm");
    let dst = dir.join("features.cwasm");
    std::fs::write(&src, wasm).unwrap();
    if dst.exists() { std::fs::remove_file(&dst).unwrap(); }
    let result = std::process::Command::new(std::env::var_os("GOOSE_EMBED").unwrap())
        .arg("--allow-files").arg(&dir).arg("--").arg(src).arg(&dst)
        .arg("--disable").arg(disabled).output().unwrap();
    if !result.status.success() {
        assert_eq!(result.status.code(), Some(1));
        assert!(!dst.exists() && !result.stderr.is_empty());
        return Err(String::from_utf8(result.stderr).unwrap());
    }
    Ok(std::fs::read(dst).unwrap())
}

fn checked_image(engine: &Engine, wasm: impl AsRef<[u8]>, disabled: &str) -> Result<Module, String> {
    let image = feature_image(wasm, disabled)?;
    unsafe { Module::deserialize(engine, &image) }.map_err(|e| e.to_string())
}
"""

LEVEL_ADAPTER = r"""
fn level_image(wasm: &[u8], setter: usize, level: wtime_aot_host::OptLevel) -> Result<Vec<u8>, String> {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    let src = dir.join("level.wasm");
    let dst = dir.join("level.cwasm");
    std::fs::write(&src, wasm).unwrap();
    if dst.exists() { std::fs::remove_file(&dst).unwrap(); }
    let option = ["--opt-level", "--cranelift-opt-level"][setter];
    let result = std::process::Command::new(std::env::var_os("GOOSE_EMBED").unwrap())
        .arg("--allow-files").arg(&dir).arg("--").arg(src).arg(&dst)
        .arg(option).arg(format!("{level:?}")).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    if !matches!(level, wtime_aot_host::OptLevel::None | wtime_aot_host::OptLevel::SpeedAndSize) {
        assert_eq!(result.stdout, b"Speed\n");
    }
    Ok(std::fs::read(dst).unwrap())
}
"""

LAYOUT_ADAPTER = r"""
#[allow(dead_code)]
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
    let (bytes, reused) = compile_with_stats(wasm, order, profile, specs, cache, policy, previous)?;
    assert_eq!(reused, expected, "reused bodies");
    Ok(bytes)
}

fn compile_with_stats(wasm: &[u8], order: &[u32], profile: &[u8], specs: &[CrossModuleInline],
                      cache: &std::path::Path, policy: StoreContextRestore,
                      previous: Option<&[u8]>) -> Result<(Vec<u8>, usize), String> {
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
    let reused = String::from_utf8(out.stdout).unwrap().parse::<usize>().unwrap();
    Ok((std::fs::read(dst).unwrap(), reused))
}

#[allow(dead_code)]
fn cached_module(engine: &Engine, wasm: &[u8], cache: &std::path::Path, policy: StoreContextRestore,
                 expected: usize) -> Result<Module, String> {
    let bytes = session_bytes(wasm, &[], &[], &[], cache, policy, expected)?;
    Ok(unsafe { Module::deserialize(engine, &bytes) }.unwrap())
}

#[allow(dead_code)]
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
    let text = std::fs::read_to_string(std::env::var_os("ROOT_TEST").unwrap()).unwrap();
    let wasm = parse_wat(&text);
    let hinted = |bytes| {
        let source = text.replacen("(module", &format!(r#"(module (@custom "squid:cold" "{bytes}")"#), 1);
        compile_image(&engine, parse_wat(&source)).unwrap()
    };
    let normal = compile_image(&engine, &wasm).unwrap();
    // A truncated second index must invalidate the entire hint.
    assert_eq!(hinted("\\01\\02\\00\\80").text(), normal.text());
    assert_eq!(hinted("\\02\\01\\00").text(), normal.text());
    let cold = hinted("\\01\\01\\00");
    assert_ne!(cold.text(), normal.text());
    for module in [Module::new(&engine, &wasm).unwrap(), normal, cold,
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
INCREMENTAL = "store_cdylib_incremental_cache_bit_exact_and_reuses_unchanged"
# These cases construct no Wasm module. Replacing the producer would
# exercise only the Rust implementation. Run the separate Goose ports.
HOST_PORTS = (
    "wide_dynamic_callbacks_keep_simd_words_and_recover_after_a_trap",
    "nested_root_scopes_keep_outer_roots_and_reject_cross_engine_layouts",
    "packed_i16_array_borrow_preserves_units_and_checks_store_and_storage",
    "packed_i8_array_has_zeroed_padding_after_collection",
    "weak_anyref_ephemeron_chains_weakmap_table_and_externref_finalization",
    "generational_minor_gc_weakmap_ephemeron_and_externref_semantics",
    "large_byte_array_2gib_plus_16_survives_gc",
    "gc_semispace_stays_bounded_under_garbage_and_shrinks_after_burst",
    "warm_semispace_reuse_zero_initializes_large_arrays",
    "reclaim_inactive_gc_space_preserves_live_objects_and_subsequent_gcs",
    "shared_page_views_alias_only_the_reserved_pages_and_restore_the_arena",
    "private_views_alias_the_store_and_detach_only_on_successful_growth",
)
STORE_CASES = (
    SPILL,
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
    OUTLINE,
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


RUNTIME_CASES = (
    "debug_info_emits_eh_frame_and_debug_line_and_executes",
    "native_backedge_fuel_traps_preserves_remainder_refuels_and_resumes",
    "profiler_jitdump_emits_valid_hardened_jitd_and_rejects_symlink_and_fifo",
    "custom_page_sizes_pagesize_1_grow_oob_feature_gate_and_snapshot",
    "resident_incremental_cache_reuses_unchanged_functions_in_ram",
    "guest_fiber_async_host_import_yields_and_relocates_gc_roots_across_suspend",
    "fuel_async_yield_interval_cooperatively_slices_native_wasm_loop_with_gc_roots",
    "pooling_total_stacks_enforces_capacity_and_reuses_warm_stacks",
    "fiber_stack_guard_overflow_recovers_as_single_frame_trap_stack_overflow",
    "typed_func_call_steady_state_fast_path_is_exact_and_fast",
    "mpk_hardware_isolation_and_auto_fallback",
    "small_fiber_clamps_stack_floor_for_large_wasm_frames_without_skipping_guard_page",
    "call_async_is_not_send_and_forbids_suspension_inside_sync_host_callbacks",
    "host_func_call_async_reentering_wasm_detaches_and_restores_tls_active_frame",
    "call_async_gc_before_first_poll_relocates_young_reference_arguments",
    "mpk_preserves_host_pkru_across_async_poll_pending_resume_and_drop",
    "native_fuel_budget_and_async_yield_slice_are_shared_store_wide_across_instances",
    "incremental_gc_tri_color_satb_survives_wasm_and_host_mutations_minor_gc_weakmap_and_snapshot",
    "incremental_gc_auto_triggers_on_minor_gc_and_handles_straddling_large_arrays",
    "interrupt_arm_and_cancel_during_incremental_gc_preserves_old_to_old_mutation",
    "incremental_gc_guest_old_deletion_preserves_satb_snapshot_until_next_cycle",
    "dynamic_func_call_async_supports_many_args_multivalue_gc_and_errors",
    "incremental_old_gen_sweep_survives_mid_sweep_minor_gc_weakmaps_descriptors_and_drains",
)

# These exercise the Rust allocator and host configuration without a
# compiler entry point. Run the independent ports as well as the reference.
RUNTIME_HOST_PORTS = (
    "mark_sweep_old_gen_reuses_holes_in_place_above_heap_cap_without_2x_rss",
)
RUNTIME_SNAPSHOT = "direct_to_old_los_bypasses_nursery_and_roundtrips_snapshot"
RUNTIME_MPK = "mpk_key_exhaustion_fails_closed_under_yes_and_falls_back_without_aliasing_under_auto"

PLACEMENT_CASES = {
    "startup_layout": "split_br_table_preserves_return_pcs_and_store_metadata",
    "native_outline": "checked_leaf_preserves_interrupt_fault_recovery_and_recursive_stack_budget",
}


def outline_profile(source):
    # The fixture pins offsets in a particular compiler's unlinked bodies.
    # Preserve the Rust inputs for a negative check before selecting the
    # equivalent Goose instruction spans. Keep all original assertions.
    source = source.replace("Module::new_with_store_context_restore_layout_and_outline(", "compile_outline(")
    source = source.replace("Module::new_with_store_context_restore_and_layout(", "ordinary(")
    source = source.replace("&NativeOutlinePlan", "&OutlineInputs")
    marker = "    let base = build("
    assert source.count(marker) == 1
    return source.replace(marker, """
    assert!(build(&OutlineInputs::new(vec![a,b]).unwrap()).unwrap_err().contains("digest mismatch"));
    let a = goose_site_0();
    let b = goose_site_1();
""" + marker)


def inventory(binary):
    items = subprocess.check_output([binary, "--list", "--format", "terse"], text=True).splitlines()
    return {item.removesuffix(": test") for item in items if item.endswith(": test")}


def run_selection(exe, host, env, selection):
    tests = inventory(exe)
    expected = set(selection) if selection else tests
    if not expected or expected - tests:
        raise RuntimeError(f"{exe.name} missing Store tests {sorted(expected - tests)}")
    result = subprocess.run([exe, "--test-threads=1", "--exact", *selection],
                            cwd=host, env=env, stdout=subprocess.PIPE, text=True, timeout=120)
    print(result.stdout, flush=True)
    result.check_returncode()
    passed = set(re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M))
    ignored = set(re.findall(r"^test (\S+) \.\.\. ignored", result.stdout, re.M))
    benchmark = expected & {"bench_cont_switch_and_pooled_fanout"}
    if passed != expected - benchmark or ignored != benchmark:
        raise RuntimeError(f"{exe.name} missing passes {sorted(expected - passed)}, ignored {sorted(ignored)}")


RUNTIME_ADAPTER = r"""
use wtime_aot_host::{CrossModuleInline, StoreContextRestore};

fn metered(engine: &Engine, wasm: impl AsRef<[u8]>) -> wtime_aot_host::Result<Module> {
    compile_profile(engine, wasm, true, false)
}

fn resident_module(engine: &Engine, wasm: &[u8], prior: Option<&[u8]>) -> Result<(Module, usize), String> {
    let (image, hits) = compile_with_stats(wasm, &[], &[], &[], std::path::Path::new(""),
                                           StoreContextRestore::Inline, prior)?;
    Ok((unsafe { Module::deserialize(engine, &image) }.unwrap(), hits))
}
"""


def runtime_profiles(source):
    # The Rust loader expects the same fuel policy as the compiler.
    for case in RUNTIME_CASES:
        start = source.index(f"fn {case}()")
        end = source.index("\n}", start)
        body = source[start:end]
        assert "Module::new(" in body
        if "debug_info(true)" in body:
            source = source[:start] + body.replace("Module::new(", "debug_module(") + source[end:]
        elif "consume_fuel(true)" in body:
            source = source[:start] + body.replace("Module::new(", "metered(") + source[end:]
    disabled = "Module::new(&disabled_engine, &bytes)"
    assert source.count(disabled) == 1
    source = source.replace(disabled, 'checked_image(&disabled_engine, &bytes, "custom_page_sizes")')
    # The original queries reuse on the Rust Engine. Use the actual hit
    # count returned by the Goose session that produced each image.
    start = source.index("fn resident_incremental_cache_reuses_unchanged_functions_in_ram()")
    end = source.index("\n}", start)
    body = source[start:end]
    for old, new in (
        ("let m1 = Module::new(&engine, make_wat(7))",
         "let before = make_wat(7); let (m1, hits) = resident_module(&engine, &before, None)"),
        ("let m2 = Module::new(&engine, &wasm_v2)",
         "let (m2, hits) = resident_module(&engine, &wasm_v2, Some(&before))"),
        ("let cold_v2 = Module::new(&cold_engine, &wasm_v2)",
         "let (cold_v2, hits) = resident_module(&cold_engine, &wasm_v2, None)"),
    ):
        assert body.count(old) == 1
        body = body.replace(old, new)
    body = body.replace("cold_engine.last_incremental_reused_funcs()", "hits")
    body = body.replace("engine.last_incremental_reused_funcs()", "hits")
    return source[:start] + body + source[end:]


def snapshot_image_cases(source, tests):
    # Only the tests calling the module helper exercise the producer.
    # Check the split against the pinned source before reporting coverage.
    if source.count("Module::new(") != 1 or "fn module(engine:" not in source:
        raise ValueError("review snapshot compiler entry points")
    cases = []
    for name in sorted(tests):
        begin = source.index(f"fn {name}()")
        body = source[begin:source.index("\n}", begin)]
        if re.search(r"\bmodule\(", body):
            cases.append(name)
    if len(cases) != 6 or len(tests) != 14:
        raise ValueError(f"review snapshot coverage: {cases}")
    return cases


def trace_producer(binary, host, env, suite, names, evidence):
    """Attribute compiler invocations per test, including tests which return early."""
    tmp = Path(env["IMAGE_DIR"])
    observed = tmp / "producer.log"
    traced = dict(env, OBSERVED=str(observed))
    for key in ("GOOSE_RUN", "GOOSE_EMBED"):
        if key in env:
            shim = tmp / f"trace-{key}"
            shim.write_text('#!/bin/sh\nprintf "%s\\n" ' + key + ' >> "$OBSERVED"\n'
                            + 'exec "$REAL_' + key + '" "$@"\n')
            shim.chmod(0o700)
            traced["REAL_" + key] = env[key]
            traced[key] = str(shim)
    with evidence.open("a") as out:
        for name in sorted(names):
            observed.write_text("")
            run_selection(binary, host, traced, [name])
            calls = observed.read_text().splitlines()
            out.write(json.dumps(dict(suite=suite, name=name, calls=len(calls))) + "\n")


def compare(host, runner, tmp, suite, cases, embedding=None, scriptw_dir=None, snapshot=None):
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
    tests = inventory(original)
    if suite == "store_suite":
        assert tests == {*STORE_CASES, *HOST_PORTS, SCRIPTW}, tests
    elif suite == "wave2_runtime":
        assert tests == {*RUNTIME_CASES, RUNTIME_SNAPSHOT, *RUNTIME_HOST_PORTS, RUNTIME_MPK}, tests
    elif suite in PLACEMENT_CASES:
        assert tests == {PLACEMENT_CASES[suite]}, tests
    if suite == "gc_array_bulk":
        assert source.count("Module::new(") == source.count("#[test]") == 2
    if suite == "security_gc_val_snap":
        cases = snapshot_image_cases(source, tests)
        print("Rust host only, no guest compilation", flush=True)
        run_selection(original, host, dict(os.environ, TMPDIR=str(tmp)), sorted(tests - set(cases)))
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
        # Preserve the explicit SpeedAndSize setting. Both compiler-disabled
        # load paths should work with a different optimization setting.
        precompile = 'compile_engine.precompile_module(&wasm).expect("precompile")'
        assert source.count(precompile) == 1
        source = source.replace(precompile, 'level_image(&wasm, 1, wtime_aot_host::OptLevel::SpeedAndSize).unwrap()').replace(
            "let compile_engine = Engine::new(&compile_cfg)", "let _compile_engine = Engine::new(&compile_cfg)")
        for args in ("&engine, &wasm", "engine, &p"):
            ctor = f"Module::new_with_store_context_restore({args}, policy)"
            assert source.count(ctor) == 1
            source = source.replace(ctor, f"compile_layout({args}, &[], policy)")
    bridge = LEVEL_ADAPTER if suite in ("store_suite", "fast_compile") else ""
    if suite == "startup_layout":
        for ctor, adapter in (
            ("Module::new_with_store_startup_layout(", "compile_startup("),
            ("Module::new_with_store_context_restore_and_layout(", "ordinary("),
            ("Option<&NativeStartupPlan>", "Option<&StartupInputs>"),
            ("NativeStartupPlan::new(", "StartupInputs::new("),
        ):
            assert ctor in source
            source = source.replace(ctor, adapter)
        bridge = LAYOUT_ADAPTER + (Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/store_startup.rs.in").read_text()
    if suite == "native_outline":
        source = outline_profile(source)
        bridge = LAYOUT_ADAPTER + (Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/store_outline.rs.in").read_text()
    if suite == "fast_compile":
        assert source.count("#[test]") == 9
        for args, disabled in (("&engine, bad", "none"), ("&engine, &bytes", "none"),
                               ("&Engine::new(&config).unwrap(), bytes", "memory64")):
            ctor = f"Module::new({args})"
            assert source.count(ctor) == 1
            source = source.replace(ctor, f'checked_image({args}, "{disabled}")')
        start = source.index("fn speed_with_fuel_memory64_preserves_loop_values_and_traps()")
        source = source[:start] + source[start:].replace("Module::new(&engine, wasm)",
                                                        "compile_profile(&engine, wasm, true, false)")
        # Keep both Rust setters and their getter checks. Pass each
        # original spelling to the corresponding Goose setter as well.
        setters = "for set in [Config::opt_level, Config::cranelift_opt_level] {"
        assert source.count(setters) == 1
        source = source.replace(setters, "for (i, set) in [Config::opt_level, Config::cranelift_opt_level].into_iter().enumerate() {")
        source = source.replace("default.precompile_module(&wasm)", 'feature_image(&wasm, "none")')
        source = source.replace("engine.precompile_module(&wasm)", "level_image(&wasm, i, level)")
        bridge += FEATURE_ADAPTER + (Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/store_features.rs.in").read_text()
    if suite == "wave2_runtime":
        source = runtime_profiles(source)
        # Compare kernel support even on CI machines where the original
        # test can return early. Keep the hardware skip visible in the log.
        start = source.index(f"fn {RUNTIME_MPK}()")
        pos = source.index("    if !wtime_aot_host::mpk::is_supported()", start, source.index("\n}", start))
        source = source[:pos] + r"""
    let status = if wtime_aot_host::mpk::is_supported() { "active" } else { "unsupported" };
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    std::fs::write(dir.join("mpk-support"), status).unwrap();
""" + source[pos:]
        # Keep the original one-root assertions and exchange a second
        # snapshot that also retains the array of references.
        start = source.index(f"fn {RUNTIME_SNAPSHOT}()")
        end = source.index("\n}", start)
        marker = "    let snap = StoreSnapshot::from_bytes(&snap_bytes)"
        pos = source.index(marker, start, end)
        adapter = Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/host_snapshot.rs.in"
        source = source[:pos] + adapter.read_text() + source[pos:]
        bridge = FEATURE_ADAPTER + LAYOUT_ADAPTER + RUNTIME_ADAPTER
        bridge += (Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/store_debug.rs.in").read_text()
    if suite in ("join_allocation", "short_trap_guards"):
        ctor = "Module::new_with_store_context_restore("
        assert source.count(ctor) == 1
        source = source.replace(ctor, "compile_shared(")
        bridge = LAYOUT_ADAPTER + """
use wtime_aot_host::CrossModuleInline;
fn compile_shared(engine: &Engine, wasm: impl AsRef<[u8]>, policy: StoreContextRestore) -> Result<Module, String> {
    compile_layout(engine, wasm.as_ref(), &[], policy)
}
"""
    constructors = ADAPTER if "Module::new(" in source or "compile_profile(" in source else ""
    if suite == "security_host_boundary":
        adapted.write_text(boundary_profiles(source) + ADAPTER + BOUNDARY_ADAPTER + FEATURE_ADAPTER)
    else:
        adapted.write_text(source.replace("Module::new(", "compile_image(") + constructors + extra + bridge)
    binary = tmp / suite
    cmd = ["rustc", "--edition", "2024", "--test", adapted, "-L",
           f"dependency={libs['wtime_aot_host'].parent}", "-o", binary]
    for name in ("wtime_aot_host", "wat", "wtime_aot", "sha2", "libc"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    subprocess.run(cmd, check=True, cwd=host)
    fixture = Path(__file__).resolve().parents[1] / "tests/fixtures/c-api/gc-roots.wat"
    env = dict(os.environ, TMPDIR=str(tmp), IMAGE_DIR=str(tmp), GOOSE_RUN=str(runner), ROOT_TEST=str(fixture))
    if snapshot:
        env["GOOSE_HOST_SNAPSHOT"] = str(snapshot)
    if embedding:
        env["GOOSE_EMBED"] = str(embedding)
        env["GOOSE_BUILD_ID"] = hashlib.sha256(embedding.read_bytes()).hexdigest()
    for label, exe in (("Rust", original), ("Goose", binary)):
        print(f"Running {suite}.rs with {label} images on the original Rust Store", flush=True)
        selection = cases
        if suite == "wave2_runtime":
            if label == "Rust":
                selection = (*cases, RUNTIME_SNAPSHOT, *RUNTIME_HOST_PORTS, RUNTIME_MPK)
            else:
                selection = (*cases, RUNTIME_MPK, RUNTIME_SNAPSHOT, "dwarf_readelf_and_incremental")
        evidence = os.environ.get("WTIME_TEST_PRODUCERS")
        if evidence and label == "Goose":
            trace_producer(exe, host, env, suite, selection or tests, Path(evidence))
        else:
            run_selection(exe, host, env, selection)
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
        run_selection(binary, host, env, ("nested_roots", "incremental_roots", "incremental_adapter", "integer_leaves",
                      "goose_caller_rust_callee", "goose_caller_goose_callee", "configured_calls", "profile_order",
                      "custom_module_versions"))
    return libs["wtime_aot_host"]


def compare_pool_limits(host, tmp, goosew, bootstrap, runner, lib):
    source = Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/pool_limits.rs.in"
    oracle = tmp / "pool-receiver"
    subprocess.run(["rustc", "--edition=2024", source, "--crate-name", "pool_receiver",
                    "-L", f"dependency={lib.parent}", "--extern", f"wtime_aot_host={lib}",
                    "-o", oracle], cwd=host, check=True)
    binary = build_linux_test(tmp, "pool_limits", goosew, bootstrap)
    cases = {
        "memory": ["(memory 1 3)", "(memory 1 4)", "(memory 0)", '(import "m" "a" (memory 0 4))'],
        "small": ["(memory 0 3 (pagesize 1))", "(memory 0 4 (pagesize 1))", "(memory 0 1)"],
        "table": ["(table 1 2 funcref)", "(table 1 3 funcref)", "(table 1 funcref)",
                  '(import "m" "t" (table 1 2 funcref))'],
        "counts": ['(import "m" "a" (memory 0 1)) (memory 0 1)',
                   '(import "m" "t" (table 0 1 funcref)) (table 0 1 funcref)'],
        "context": [""],
    }
    for mode, declarations in cases.items():
        images = []
        for i, declaration in enumerate(declarations):
            wat = tmp / f"pool-{mode}-{i}.wat"
            wasm, image = wat.with_suffix(".wasm"), wat.with_suffix(".cwasm")
            wat.write_text(f"(module {declaration})")
            subprocess.run([runner.with_name("wtime-conformance"), "encode", wat, "-o", wasm], check=True)
            subprocess.run([runner, "compile", wasm, "-o", image], check=True, timeout=30)
            images.append(image)
        expected = subprocess.check_output([oracle, mode, *images], timeout=30)
        actual = subprocess.check_output([binary, "--allow-files", tmp, "--", mode, *images], timeout=30)
        count = 1 if mode in ("memory", "small", "table") else 0
        assert expected.splitlines().count(b"ok") == count, (mode, expected)
        assert actual == expected and len(actual.splitlines()) == len(images), (mode, expected, actual)
    print(f"Matched {sum(map(len, cases.values()))} pooled native admission decisions and diagnostics")


def replay_boundary_modules(host, tmp, goosew, bootstrap, runner):
    source = (host / "tests/security_host_boundary.rs").read_text()
    reference = host.parents[1] / "wtime-component-host"
    subprocess.run(["cargo", "build", "--locked", "--bin", "wtime-run"], cwd=reference, check=True)
    rust = reference / "target/debug/wtime-run"
    binaries = {}
    for test, name, flags in (
        ("pool_reuse", "store_pool_releases_capacity_at_drop", []),
        ("pool_reuse", "pooling_reuses_scrubbed_linear_memory_slots_and_enforces_limits", []),
        ("native_epoch", "epoch_interruption_preempts_live_native_loop_and_blocks_until_raised", ["--epoch"]),
    ):
        case = source.split(f"fn {name}()", 1)[1].split("\n}", 1)[0]
        stores = name == "store_pool_releases_capacity_at_drop"
        if stores:
            module, = re.findall(r'wasm\("([^"]+)"\)', case)
        else:
            module, = re.findall(r'r#"(.*?)"#', case, re.S)
        if test == "pool_reuse" and not stores:
            # Drive the two host growth steps through an extra guest export.
            module = module.rstrip()[:-1] + ' (func (export "grow") (param i32) (result i32) local.get 0 memory.grow))'
        wat, wasm = (tmp / f"{test}.{suffix}" for suffix in ("wat", "guest.wasm"))
        wat.write_text(module)
        subprocess.run([runner.with_name("wtime-conformance"), "encode", wat, "-o", wasm], check=True)
        if test not in binaries:
            binaries[test] = build_linux_test(tmp, test, goosew, bootstrap, memory_views=test == "native_epoch")
        binary = binaries[test]
        for label, producer in (("Rust", rust), ("Goose", runner)):
            image = tmp / f"{test}-{label}.cwasm"
            subprocess.run([producer, "compile", *flags, wasm, "-o", image], check=True, timeout=30)
            print(f"Replaying {name} with {label} image on Goose Store", flush=True)
            command = [binary, "--allow-files", tmp, "--", image]
            if stores:
                command.append("stores")
            subprocess.run(command, check=True, timeout=30)


def check_async_pool(host, tmp, goosew, bootstrap, runner):
    name = "pooling_total_stacks_enforces_capacity_and_reuses_warm_stacks"
    source = (host / "tests/wave2_runtime.rs").read_text()
    case = source.split(f"fn {name}()", 1)[1].split("\n}", 1)[0]
    module, = re.findall(r'r#"(.*?)"#', case, re.S)
    wat, wasm = (tmp / f"async-pool.{suffix}" for suffix in ("wat", "wasm"))
    wat.write_text(module)
    subprocess.run([runner.with_name("wtime-conformance"), "encode", wat, "-o", wasm], check=True)
    binary = build_linux_test(tmp, "async_pool", goosew, bootstrap, memory_views=True)
    rust = host.parents[1] / "wtime-component-host/target/debug/wtime-run"
    for label, producer in (("Rust", rust), ("Goose", runner)):
        image = tmp / f"async-pool-{label}.cwasm"
        subprocess.run([producer, "compile", wasm, "-o", image], check=True, timeout=30)
        print(f"Replaying {name} with {label} image on Goose Store", flush=True)
        subprocess.run([binary, "--allow-files", tmp, "--", image], check=True, timeout=30)


def native_poll_wat(host):
    source = (host / "tests/stack_switching.rs").read_text()
    name = "call_async_fuel_async_yield_interval_inside_continuation_and_cancellation_drop"
    case = source.split(f"fn {name}()", 1)[1].split("\n}", 1)[0]
    module, = re.findall(r'r#"(.*?)"#', case, re.S)
    return module


def check_native_poll(host, tmp, goosew, bootstrap, compiler, runner):
    wat, wasm, image = (tmp / f"poll.{suffix}" for suffix in ("wat", "wasm", "image"))
    module = native_poll_wat(host)
    wat.write_text(module)
    subprocess.run([runner.with_name("wtime-conformance"), "encode", wat, "-o", wasm], check=True)
    subprocess.run([compiler, "--allow-files", tmp, "--", wasm, image, "--fuel"], check=True, timeout=30)
    binary = build_linux_test(tmp, "native_poll", goosew, bootstrap)
    subprocess.run([binary, "--allow-files", tmp, "--", image], check=True, timeout=30)
    rust = host.parents[1] / "wtime-component-host/target/debug/wtime-run"
    rust_image = tmp / "poll-rust.image"
    subprocess.run([rust, "compile", "--fuel", wasm, "-o", rust_image], check=True, timeout=30)
    subprocess.run([binary, "--allow-files", tmp, "--", rust_image], check=True, timeout=30)


def compare_protection_keys(host, tmp, goosew, bootstrap, compiler, runner):
    support = (tmp / "mpk-support").read_text()
    assert support in ("active", "unsupported")
    if support == "unsupported":
        print("MPK hardware checks skipped by Rust, testing ordinary fuel polling and fallback", flush=True)
    names = {
        "mpk::tests::hardware_pkru_guard_enforces_per_key_bits_and_restores_on_escape_and_drop",
        "mpk::tests::mpk_pool_enforces_strict_exclusive_leases_and_fails_closed_when_required",
    }
    result = subprocess.run(["cargo", "test", "--locked", "--lib", "mpk::tests::"], cwd=host,
                            check=True, stdout=subprocess.PIPE, text=True, timeout=120)
    print(result.stdout, flush=True)
    assert set(re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M)) == names
    binary = build_linux_test(tmp, "protection_keys", goosew, bootstrap, memory_views=True)
    fixture = Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/keyed.wat"
    wasm, image = tmp / "keyed.wasm", tmp / "keyed.image"
    subprocess.run([runner.with_name("wtime-conformance"), "encode", fixture, "-o", wasm], check=True)
    subprocess.run([compiler, "--allow-files", tmp, "--", wasm, image, "--fuel"], check=True, timeout=30)
    subprocess.run([binary, "--allow-files", "/proc", "--allow-files", tmp, "--", support, image],
                   check=True, timeout=30)
    rust = host.parents[1] / "wtime-component-host/target/debug/wtime-run"
    rust_image = tmp / "keyed-rust.image"
    subprocess.run([rust, "compile", "--fuel", wasm, "-o", rust_image], check=True, timeout=30)
    subprocess.run([binary, "--allow-files", "/proc", "--allow-files", tmp, "--", support, rust_image, "rust"],
                   check=True, timeout=30)
    portable = build_test(tmp, "protection_keys", goosew, bootstrap)
    subprocess.run([portable, "--", "unsupported"], check=True, timeout=30)


def compare_outline_assembler(host, tmp, goosew, bootstrap):
    names = (
        "rebases_frame_operands_across_disp8_limit_and_preserves_join_and_root_pc",
        "valid_digest_cannot_authorize_opaque_bytes_stack_changes_or_partial_instructions",
    )
    prefix = "x64::asm::outline::tests::"
    result = subprocess.run(["cargo", "test", "--locked", "--lib", prefix], cwd=host.parent,
                            check=True, stdout=subprocess.PIPE, text=True)
    print(result.stdout, flush=True)
    passed = set(re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M))
    assert passed == {prefix + name for name in names}, passed
    binary = build_test(tmp, "store_outline", goosew, bootstrap)
    subprocess.run([binary, "--"], check=True, timeout=30)


def compare_host_ports(host, tmp, goosew, bootstrap):
    print("Checking original Rust host API cases and the Goose Store ports", flush=True)
    result = subprocess.run(["cargo", "test", "--locked", "--test", "store_suite",
                             "--", "--exact", *HOST_PORTS], cwd=host, stdout=subprocess.PIPE,
                            check=True, text=True, timeout=120)
    print(result.stdout, flush=True)
    for name in HOST_PORTS:
        assert f"test {name} ... ok" in result.stdout, name
    binary = build_test(tmp, "hosts", goosew, bootstrap)
    subprocess.run([binary, "--"], check=True, timeout=30)
    views = build_linux_test(tmp, "memory_views", goosew, bootstrap, memory_views=True)
    subprocess.run([views, "--"], check=True, timeout=30)
    print(f"Passed {len(HOST_PORTS)} Store and {len(RUNTIME_HOST_PORTS)} wave2 runtime host API ports", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_store", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--scriptw-dir", type=Path, help="directory with smoke.wasm and smoke.wasm.runtime.wasm")
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        host = args.rust_store.resolve() / "tools/wtime-aot/host"
        runner = args.runner.resolve(strict=True)
        compare_outline_assembler(host, Path(work).resolve(), args.goosew, args.wtime_aot)
        compare_host_ports(host, Path(work).resolve(), args.goosew, args.wtime_aot)
        compare(host, runner, Path(work).resolve(), "gc_array_bulk", ())
        compare(host, runner, Path(work).resolve(), "prepared_snapshot", ())
        compare(host, runner, Path(work).resolve(), "security_gc_val_snap", ())
        compiler = build_test(Path(work).resolve(), "store_compile", args.goosew, args.wtime_aot)
        lib = compare(host, runner, Path(work).resolve(), "security_host_boundary", (), embedding=compiler)
        compare_pool_limits(host, Path(work).resolve(), args.goosew, args.wtime_aot, runner, lib)
        replay_boundary_modules(host, Path(work).resolve(), args.goosew, args.wtime_aot, runner)
        for suite in ("fast_compile", "join_allocation", "short_trap_guards", "stack_switching", *PLACEMENT_CASES):
            compare(host, runner, Path(work).resolve(), suite, (), embedding=compiler)
        snapshot = build_test(Path(work).resolve(), "host_snapshot", args.goosew, args.wtime_aot)
        compare(host, runner, Path(work).resolve(), "wave2_runtime", RUNTIME_CASES,
                embedding=compiler, snapshot=snapshot)
        check_async_pool(host, Path(work).resolve(), args.goosew, args.wtime_aot, runner)
        check_native_poll(host, Path(work).resolve(), args.goosew, args.wtime_aot, compiler, runner)
        compare_protection_keys(host, Path(work).resolve(), args.goosew, args.wtime_aot, compiler, runner)
        compare(host, runner, Path(work).resolve(), "store_suite", STORE_CASES,
                embedding=compiler, scriptw_dir=args.scriptw_dir)

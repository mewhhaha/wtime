namespace wtype;

import types.error;

struct FeatureSet {
    mutable_globals: bool = true,
    saturating_float_to_int: bool = true,
    sign_extension: bool = true,
    multi_value: bool = true,
    reference_types: bool = true,
    bulk_memory: bool = true,
    simd128: bool = true,
    tail_call: bool = true,
    extended_const: bool = true,
    function_references: bool = true,
    gc: bool = true,
    multi_memory: bool = true,
    relaxed_simd: bool = true,
    exception_handling: bool = true,
    memory64: bool = true,
    threads: bool = true,
    compact_imports: bool = true,
    wide_arithmetic: bool = true,
    stack_switching: bool = true,
    custom_page_sizes: bool = true,
    custom_descriptors: bool = true,
    branch_hinting: bool = true,
}

fn features_mvp() -> FeatureSet {
    FeatureSet {
        mutable_globals: false,
        saturating_float_to_int: false,
        sign_extension: false,
        multi_value: false,
        reference_types: false,
        bulk_memory: false,
        simd128: false,
        tail_call: false,
        extended_const: false,
        function_references: false,
        gc: false,
        multi_memory: false,
        relaxed_simd: false,
        exception_handling: false,
        memory64: false,
        threads: false,
        compact_imports: false,
        wide_arithmetic: false,
        stack_switching: false,
        custom_page_sizes: false,
        custom_descriptors: false,
        branch_hinting: false,
    }
}

fn features_stable_core() -> FeatureSet {
    FeatureSet {
        mutable_globals: true,
        saturating_float_to_int: true,
        sign_extension: true,
        multi_value: true,
        reference_types: true,
        bulk_memory: true,
        simd128: true,
        tail_call: true,
        extended_const: true,
        function_references: true,
        gc: true,
        multi_memory: true,
        relaxed_simd: true,
        exception_handling: true,
        memory64: true,
        threads: false,
        compact_imports: false,
        wide_arithmetic: false,
        stack_switching: false,
        custom_page_sizes: false,
        custom_descriptors: false,
        branch_hinting: false,
    }
}

fn features_all_phase3_core() -> FeatureSet {
    FeatureSet {}
}

fn features_untrusted_worker() -> FeatureSet {
    features_stable_core()
}

fn features_validate(f: const FeatureSet&) -> Error {
    if f.custom_descriptors && !(f.gc && f.function_references) {
        return err_new(ErrorKind.DisabledFeature, "custom descriptors require GC and function references");
    }
    if f.gc && !(f.function_references && f.reference_types) {
        return err_new(ErrorKind.DisabledFeature, "GC requires function references and reference types");
    }
    if f.function_references && !f.reference_types {
        return err_new(ErrorKind.DisabledFeature, "function references require reference types");
    }
    if f.stack_switching && !(f.function_references && f.exception_handling) {
        return err_new(ErrorKind.DisabledFeature, "stack switching requires function references and exception handling");
    }
    if f.relaxed_simd && !f.simd128 {
        return err_new(ErrorKind.DisabledFeature, "relaxed SIMD requires SIMD");
    }
    return err_ok();
}

struct ResourceLimits {
    max_module_bytes: i64 = 67108864,
    max_types: i64 = 100000,
    max_functions: i64 = 100000,
    max_memories: i64 = 100,
    max_tables: i64 = 100,
    max_globals: i64 = 100000,
    max_tags: i64 = 1000,
    max_locals: i64 = 50000,
    max_total_locals: i64 = 1000000,
    max_stack_height: i64 = 100000,
    max_call_depth: i64 = 10000,
    max_memory_pages: u64 = 65536,
    max_memory_bytes: u64 = 4294967296,
    max_store_memory_bytes: u64 = 4294967296,
    max_store_table_elements: u64 = 10000000,
    max_store_objects: i64 = 1000000,
    max_table_elements: u64 = 10000000,
    max_canonical_types: i64 = 1000000,
    max_canonical_type_bytes: i64 = 268435456,
    max_gc_mark_work: i64 = 10000000,
    max_gc_bytes: i64 = 268435456,
    max_continuation_bytes: i64 = 268435456,
    max_type_work: i64 = 10000000,
    max_rec_group_size: i64 = 10000,
    max_elements: i64 = 100000,
    max_data_segments: i64 = 100000,
    max_instructions: i64 = 10000000,
    has_fuel: bool = false,
    fuel: u64 = 0,
    compile_threads: i64 = 0,
}

// The standalone bootstrap has a single calling thread. Hosts that
// provide a parallel compiler can supply their available worker count.
fn body_threads(limits: const ResourceLimits&, section_bytes: i64, available: i64 = 1) -> i64 {
    if limits.compile_threads > 0 { return limits.compile_threads; }
    if section_bytes < 524288 || available <= 1 { return 1; }
    return if available > 8 { 8 } else { available };
}

fn limits_default() -> ResourceLimits {
    ResourceLimits {}
}

// The Linux x64 compiler has a larger instruction region (AOT_HOST_PAGES).
fn limits_large_aot() -> ResourceLimits {
    ResourceLimits { max_instructions: 40000000, .. }
}

fn limits_untrusted_worker() -> ResourceLimits {
    ResourceLimits {
        max_module_bytes: 16777216,
        max_types: 10000,
        max_functions: 10000,
        max_memories: 4,
        max_tables: 8,
        max_globals: 1000,
        max_tags: 64,
        max_locals: 4096,
        max_total_locals: 65536,
        max_stack_height: 16384,
        max_call_depth: 1024,
        max_memory_pages: 1024,
        max_memory_bytes: 67108864,
        max_store_memory_bytes: 67108864,
        max_store_table_elements: 65536,
        max_store_objects: 65536,
        max_table_elements: 65536,
        max_canonical_types: 65536,
        max_canonical_type_bytes: 16777216,
        max_gc_mark_work: 1000000,
        max_gc_bytes: 33554432,
        max_continuation_bytes: 16777216,
        max_type_work: 1000000,
        max_rec_group_size: 1024,
        max_elements: 10000,
        max_data_segments: 10000,
        max_instructions: 1000000,
        has_fuel: true,
        fuel: 10000000,
        compile_threads: 1,
    }
}

struct Config {
    features: FeatureSet = FeatureSet {},
    limits: ResourceLimits = ResourceLimits {},
}

fn config_default() -> Config {
    // Rust v0.15 derives Config::default from FeatureSet::default.
    config_all_phase3()
}

fn config_all_phase3() -> Config {
    Config {
        features: features_all_phase3_core(),
        limits: limits_default(),
    }
}

fn config_untrusted_worker() -> Config {
    Config {
        features: features_untrusted_worker(),
        limits: limits_untrusted_worker(),
    }
}

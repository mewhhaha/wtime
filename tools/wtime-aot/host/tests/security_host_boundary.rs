//! Admission, resource accounting and signal handling through the public host API.
use std::process::Command;

use wtime_aot_host::{
    Config, Enabled, Engine, Instance, InstanceAllocationStrategy, MemoryType, Module,
    NativeOutlinePlan, PoolingAllocationConfig, SharedMemory, Store, StoreContextRestore, Trap,
};

fn wasm(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).unwrap()
}

#[test]
fn disabled_features_apply_to_every_compiler_entry() {
    type Switch = fn(&mut Config, bool) -> &mut Config;
    let cases: &[(Switch, &str)] = &[
        (Config::wasm_threads, "(module (memory 1 1 shared))"),
        (Config::shared_memory, "(module (memory 1 1 shared))"),
        (
            Config::wasm_simd,
            "(module (func (result v128) v128.const i32x4 0 0 0 0))",
        ),
        (
            Config::wasm_relaxed_simd,
            "(module (func (param v128 v128) (result v128) local.get 0 local.get 1 i8x16.relaxed_swizzle))",
        ),
        (Config::wasm_gc, "(module (type (struct (field i32))))"),
        (Config::gc_support, "(module (type (array i32)))"),
        (Config::wasm_memory64, "(module (memory i64 0))"),
        (Config::wasm_multi_memory, "(module (memory 0) (memory 0))"),
        (
            Config::wasm_reference_types,
            "(module (func (param externref)))",
        ),
        (
            Config::wasm_function_references,
            "(module (type $f (func)) (func (param (ref $f))))",
        ),
        (
            Config::wasm_tail_call,
            "(module (func $f) (func return_call $f))",
        ),
        (Config::wasm_exceptions, "(module (tag))"),
        (
            Config::wasm_branch_hinting,
            r#"(module (@custom "metadata.code.branch_hint" "\00"))"#,
        ),
    ];
    let default = Engine::default();
    for &(switch, wat) in cases {
        let bytes = wasm(wat);
        let mut cfg = Config::new();
        let engine = Engine::new(switch(&mut cfg, false)).unwrap();
        Module::validate(&default, &bytes).unwrap();
        Module::validate(&engine, wasm("(module)")).unwrap();
        assert!(Module::validate(&engine, &bytes).is_err(), "{wat}");
        assert!(Module::new(&engine, &bytes).is_err(), "{wat}");
        assert!(engine.precompile_module(&bytes).is_err(), "{wat}");
        assert!(
            Module::new_with_store_startup_layout(
                &engine,
                &bytes,
                StoreContextRestore::Inline,
                &[],
                &NativeOutlinePlan::default(),
                None,
            )
            .is_err(),
            "{wat}"
        );
    }
}

#[test]
fn engine_policy_follows_shared_memory_and_serialized_code() {
    let source = Engine::default();
    let artifact = source
        .precompile_module(&wasm("(module (memory 1 1 shared))"))
        .unwrap();
    let mut cfg = Config::new();
    let restricted = Engine::new(cfg.wasm_threads(false)).unwrap();
    assert!(SharedMemory::new(&source, MemoryType::shared(1, 1)).is_ok());
    assert!(SharedMemory::new(&restricted, MemoryType::shared(1, 1)).is_err());
    let error = unsafe { Module::deserialize(&restricted, artifact) }.unwrap_err();
    assert!(error.to_string().contains("version mismatch"));
}

#[test]
fn raw_native_load_requires_an_unsafe_call() {
    let engine = Engine::default();
    let artifact = engine.precompile_module(&wasm("(module)")).unwrap();
    let tail = &artifact[artifact.len() - 20..];
    let len = u64::from_le_bytes(tail[4..12].try_into().unwrap()) as usize;
    // SAFETY: this exact payload was just compiled for this Engine.
    unsafe { Module::from_so_bytes(&engine, artifact[..len].to_vec()) }.unwrap();
}

fn pooling(pool: PoolingAllocationConfig) -> wtime_aot_host::Result<Engine> {
    Engine::new(Config::new().allocation_strategy(InstanceAllocationStrategy::Pooling(pool)))
}

#[test]
fn pooling_keeps_independent_caps_and_fails_closed_on_mpk() {
    let mut pool = PoolingAllocationConfig::new();
    pool.max_memory_size(3 << 16).max_gc_heap_size(1 << 16);
    pool.memory_protection_keys(Enabled::Yes);
    assert!(
        pooling(pool.clone())
            .err()
            .unwrap()
            .to_string()
            .contains("MPK")
    );
    pool.memory_protection_keys(Enabled::No);
    let engine = pooling(pool).unwrap();
    assert_eq!(engine.get_gc_heap_initial_size(), 1 << 16);
    SharedMemory::new(&engine, MemoryType::shared(1, 3)).unwrap();
    assert!(SharedMemory::new(&engine, MemoryType::shared(1, 4)).is_err());
    Module::new(&engine, wasm("(module (memory 1 3))")).unwrap();
    assert!(Module::new(&engine, wasm("(module (memory 1 4))")).is_err());
}

#[test]
fn store_pool_releases_capacity_at_drop() {
    let mut pool = PoolingAllocationConfig::new();
    pool.total_gc_heaps(1);
    let engine = pooling(pool).unwrap();
    let module = Module::new(&engine, wasm("(module)")).unwrap();
    let mut first = Store::new(&engine, ());
    let mut second = Store::new(&engine, ());
    Instance::new(&mut first, &module, &[]).unwrap();
    Instance::new(&mut first, &module, &[]).unwrap();
    assert!(Instance::new(&mut second, &module, &[]).is_err());
    drop(first);
    Instance::new(&mut second, &module, &[]).unwrap();
}

#[test]
fn rejected_elf_permissions_are_hard_errors_for_bytes_and_files() {
    let engine = Engine::default();
    let original = engine.precompile_module(&wasm("(module)")).unwrap();
    let phoff = u64::from_le_bytes(original[32..40].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(original[56..58].try_into().unwrap()) as usize;
    for (flag, expected) in [(7u32, "writable executable"), (0, "must be readable")] {
        let mut artifact = original.clone();
        let header = artifact[phoff..phoff + count * 56]
            .as_chunks_mut::<56>()
            .0
            .iter_mut()
            .find(|h| h[..4] == 1u32.to_le_bytes() && h[16..24] == [0; 8])
            .unwrap();
        header[4..8].copy_from_slice(&flag.to_le_bytes());
        // All code and descriptor data come from the trusted compiler. Only a
        // header protection field was changed to exercise pre-execution rejection.
        let error = unsafe { Module::deserialize(&engine, &artifact) }.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        let path = std::env::temp_dir().join(format!("wtime-header-{}-{flag}", std::process::id()));
        let mut file = std::fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        std::io::Write::write_all(&mut file, &artifact).unwrap();
        let error = unsafe { Module::deserialize_open_file(&engine, file) }.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

// Each subprocess starts with empty process-wide registries and pristine signal dispositions.
fn isolated(test: &str) -> bool {
    if std::env::var("WTIME_BOUNDARY_CHILD").as_deref() == Ok(test) {
        return true;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("WTIME_BOUNDARY_CHILD", test)
        .status()
        .unwrap();
    assert!(status.success(), "{test}: {status}");
    false
}

#[cfg(target_os = "linux")]
#[test]
fn full_code_registry_rejects_loading_until_a_slot_is_released() {
    if !isolated("full_code_registry_rejects_loading_until_a_slot_is_released") {
        return;
    }
    let engine = Engine::default();
    let artifact = engine.precompile_module(&wasm("(module)")).unwrap();
    let load = || unsafe { Module::deserialize(&engine, &artifact) };
    let mut live: Vec<_> = (0..4096).map(|_| load().unwrap()).collect();
    assert!(load().unwrap_err().to_string().contains("registry is full"));
    live.remove(17);
    let _replacement = load().unwrap();
    assert!(load().unwrap_err().to_string().contains("registry is full"));
}

#[test]
fn signal_lookup_during_concurrent_load_and_drop() {
    let engine = Engine::default();
    let artifact = engine
        .precompile_module(&wasm(r#"(module (func (export "trap") unreachable))"#))
        .unwrap();
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..64 {
                    let module = unsafe { Module::deserialize(&engine, &artifact) }.unwrap();
                    let mut store = Store::new(&engine, ());
                    let instance = Instance::new(&mut store, &module, &[]).unwrap();
                    let trap = instance
                        .get_typed_func::<(), ()>(&mut store, "trap")
                        .unwrap();
                    let error = trap.call(&mut store, ()).unwrap_err();
                    assert_eq!(
                        error.downcast_ref::<Trap>(),
                        Some(&Trap::UnreachableCodeReached)
                    );
                }
            });
        }
    });
}

#[test]
fn signal_chain_preserves_ignored_disposition_with_siginfo() {
    if !isolated("signal_chain_preserves_ignored_disposition_with_siginfo") {
        return;
    }
    unsafe {
        let mut ignored: libc::sigaction = std::mem::zeroed();
        ignored.sa_sigaction = libc::SIG_IGN;
        ignored.sa_flags = libc::SA_SIGINFO;
        assert_eq!(
            libc::sigaction(libc::SIGILL, &ignored, std::ptr::null_mut()),
            0
        );
    }
    let _module = Module::new(&Engine::default(), wasm("(module)")).unwrap();
    assert_eq!(unsafe { libc::raise(libc::SIGILL) }, 0);
}

#[test]
fn fuel_charges_initialization_and_each_entry() {
    let engine = Engine::new(Config::new().consume_fuel(true)).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
        (func (export "sum") (result i32) i32.const 10 i32.const 20 i32.add))"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    store.set_fuel(2).unwrap();
    let instance = Instance::new(&mut store, &module, &[]).unwrap();
    assert_eq!(store.get_fuel().unwrap(), 1);
    let sum = instance
        .get_typed_func::<(), i32>(&mut store, "sum")
        .unwrap();
    assert_eq!(sum.call(&mut store, ()).unwrap(), 30);
    assert_eq!(store.get_fuel().unwrap(), 0);
    assert_eq!(
        sum.call(&mut store, ()).unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::OutOfFuel)
    );
}

#[test]
fn pooled_module_limits_also_apply_on_deserialization() {
    let source = Engine::default();
    let bounded = wasm("(module (memory 1 4))");
    let artifact = source.precompile_module(&bounded).unwrap();
    let mut pool = PoolingAllocationConfig::new();
    pool.max_memory_size(1 << 16);
    let engine = pooling(pool).unwrap();
    let error = unsafe { Module::deserialize(&engine, artifact) }.unwrap_err();
    assert!(error.to_string().contains("max_memory_size"));

    let mut pool = PoolingAllocationConfig::new();
    pool.table_elements(2).max_tables_per_module(1);
    let engine = pooling(pool).unwrap();
    Module::new(&engine, wasm("(module (table 1 2 funcref))")).unwrap();
    assert!(Module::new(&engine, wasm("(module (table 1 3 funcref))")).is_err());
    assert!(
        Module::new(
            &engine,
            wasm(r#"(module (import "m" "t" (table 1 2 funcref)))"#)
        )
        .is_err()
    );

    let mut pool = PoolingAllocationConfig::new();
    pool.total_memories(2);
    assert!(
        pooling(pool)
            .err()
            .unwrap()
            .to_string()
            .contains("total_memories")
    );
}

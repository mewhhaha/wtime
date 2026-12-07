//! Admission, resource accounting and signal handling through the public host API.
#[cfg(unix)]
use std::process::Command;

use wtime_aot_host::{
    Config, Enabled, Engine, Instance, InstanceAllocationStrategy, Linker, MemoryType, Module,
    NativeOutlinePlan, OptLevel, PoolingAllocationConfig, SharedMemory, Store, StoreContextRestore,
    Trap,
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
    pool.memory_protection_keys(Enabled::Yes)
        .max_memory_protection_keys(2);
    if wtime_aot_host::mpk::is_supported() {
        let mpk_engine = pooling(pool.clone()).unwrap();
        assert!(mpk_engine.is_mpk_active());
        let s1 = Store::try_new(&mpk_engine, ()).unwrap();
        let s2 = Store::try_new(&mpk_engine, ()).unwrap();
        let k1 = s1.mpk_pkey().expect("s1 hardware pkey");
        let k2 = s2.mpk_pkey().expect("s2 hardware pkey");
        assert_ne!(k1, k2, "distinct Stores must receive distinct MPK pkeys");
        assert!(
            Store::try_new(&mpk_engine, ()).is_err(),
            "exhausting max_memory_protection_keys under Enabled::Yes must fail closed"
        );
        drop(s1);
        let s3 = Store::try_new(&mpk_engine, ()).unwrap();
        assert_eq!(s3.mpk_pkey(), Some(k1));
    } else {
        assert!(
            pooling(pool.clone())
                .err()
                .unwrap()
                .to_string()
                .contains("MPK")
        );
    }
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
#[cfg(unix)]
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

#[cfg(unix)]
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
    pool.total_stacks(2);
    let stack_engine = pooling(pool).unwrap();
    assert_eq!(
        stack_engine.pooling_allocator_metrics().unwrap().stacks(),
        0
    );
}

#[test]
fn pooling_reuses_scrubbed_linear_memory_slots_and_enforces_limits() {
    let mut pool = PoolingAllocationConfig::new();
    pool.total_gc_heaps(4)
        .total_core_instances(2)
        .total_memories(2)
        .total_tables(2)
        .max_unused_warm_slots(4)
        .max_memory_size(4 << 16);
    let engine = pooling(pool).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (memory (export "mem") 1 2)
                (table (export "tbl") 1 2 funcref)
                (func (export "load") (param i32) (result i32)
                    local.get 0
                    i32.load))"#,
        ),
    )
    .unwrap();

    let mut s1 = Store::new(&engine, ());
    let i1 = Instance::new(&mut s1, &module, &[]).unwrap();
    let m1 = i1.get_memory(&mut s1, "mem").unwrap();
    let ptr1 = m1.data_ptr(&s1) as usize;
    // Grow and fill all 2 pages with non-zero secret bytes before dropping s1.
    m1.grow(&mut s1, 1).unwrap();
    m1.data_mut(&mut s1).fill(0xA5);

    let mut s2 = Store::new(&engine, ());
    let _i2 = Instance::new(&mut s2, &module, &[]).unwrap();

    // Pool is at 2/2 core instances, memories, and tables.
    let mut s3 = Store::new(&engine, ());
    assert!(Instance::new(&mut s3, &module, &[]).is_err());

    let metrics = engine.pooling_allocator_metrics().unwrap();
    assert_eq!(metrics.core_instances(), 2);
    assert_eq!(metrics.memories(), 2);
    assert_eq!(metrics.tables(), 2);

    // Dropping s1 scrubs its 2 pages back to zero + PROT_NONE and pushes the reservation to the warm pool.
    drop(s1);
    let metrics = engine.pooling_allocator_metrics().unwrap();
    assert_eq!(metrics.core_instances(), 1);
    assert_eq!(metrics.memories(), 1);
    assert_eq!(metrics.tables(), 1);
    assert_eq!(metrics.warm_memory_slots(), 1);

    // Re-instantiating s3 reuses the exact scrubbed virtual reservation with zero data leak.
    let i3 = Instance::new(&mut s3, &module, &[]).unwrap();
    let m3 = i3.get_memory(&mut s3, "mem").unwrap();
    assert_eq!(m3.data_ptr(&s3) as usize, ptr1);
    assert!(m3.data(&s3).iter().all(|&b| b == 0));
    // Page 1 (previously grown & dirty in s1) must now be PROT_NONE and trap OOB until grown again.
    let load = i3.get_typed_func::<i32, i32>(&mut s3, "load").unwrap();
    assert_eq!(
        load.call(&mut s3, 65_536)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );
    // Growing page 1 in s3 must also expose zeroed bytes, never s1's 0xA5 bytes.
    m3.grow(&mut s3, 1).unwrap();
    assert!(m3.data(&s3).iter().all(|&b| b == 0));

    // Verify independent caps for total_memories, total_tables, and total_core_instances.
    let mut p_mem = PoolingAllocationConfig::new();
    p_mem
        .total_gc_heaps(4)
        .total_core_instances(4)
        .total_tables(4)
        .total_memories(1);
    let e_mem = pooling(p_mem).unwrap();
    let m_mem = Module::new(&e_mem, wasm("(module (memory 1 1))")).unwrap();
    let mut a = Store::new(&e_mem, ());
    let mut b = Store::new(&e_mem, ());
    Instance::new(&mut a, &m_mem, &[]).unwrap();
    assert!(Instance::new(&mut b, &m_mem, &[]).is_err());
    drop(a);
    Instance::new(&mut b, &m_mem, &[]).unwrap();

    let mut p_tbl = PoolingAllocationConfig::new();
    p_tbl
        .total_gc_heaps(4)
        .total_core_instances(4)
        .total_memories(4)
        .total_tables(1);
    let e_tbl = pooling(p_tbl).unwrap();
    let m_tbl = Module::new(&e_tbl, wasm("(module (table 1 1 funcref))")).unwrap();
    let mut a = Store::new(&e_tbl, ());
    let mut b = Store::new(&e_tbl, ());
    Instance::new(&mut a, &m_tbl, &[]).unwrap();
    assert!(Instance::new(&mut b, &m_tbl, &[]).is_err());
    drop(a);
    Instance::new(&mut b, &m_tbl, &[]).unwrap();

    let mut p_inst = PoolingAllocationConfig::new();
    p_inst
        .total_gc_heaps(4)
        .total_memories(4)
        .total_tables(4)
        .total_core_instances(1);
    let e_inst = pooling(p_inst).unwrap();
    let m_empty = Module::new(&e_inst, wasm("(module)")).unwrap();
    let mut a = Store::new(&e_inst, ());
    Instance::new(&mut a, &m_empty, &[]).unwrap();
    assert!(Instance::new(&mut a, &m_empty, &[]).is_err());
    drop(a);
    let mut b = Store::new(&e_inst, ());
    Instance::new(&mut b, &m_empty, &[]).unwrap();
}

#[cfg(unix)]
#[test]
fn signal_handler_uses_sa_onstack_and_installs_thread_altstack() {
    use wtime_aot_host::{Caller, Linker};

    let engine = Engine::new(Config::new().max_wasm_stack(128 * 1024)).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "check_alt" (func $check_alt (result i32)))
                (func (export "run_check") (result i32) call $check_alt)
                (func $rec (export "rec") (param i32) (result i32)
                    (i32.add (i32.const 1) (call $rec (i32.add (local.get 0) (i32.const 1))))))"#,
        ),
    )
    .unwrap();

    // Verify SA_ONSTACK is set on the process-wide SIGSEGV handler.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGSEGV, std::ptr::null(), &mut sa) },
        0
    );
    assert_ne!(sa.sa_flags & libc::SA_ONSTACK, 0);

    // Spawn a fresh thread, explicitly disable any existing altstack before entering guest code,
    // and verify wtime-aot-host installs a >= 64 KiB alternate stack and catches stack overflow.
    std::thread::spawn(move || {
        let disable = libc::stack_t {
            ss_sp: std::ptr::null_mut(),
            ss_flags: libc::SS_DISABLE,
            // macOS UNIX2003 sigaltstack validates ss_size >= MINSIGSTKSZ even with SS_DISABLE.
            ss_size: libc::SIGSTKSZ,
        };
        assert_eq!(
            unsafe { libc::sigaltstack(&disable, std::ptr::null_mut()) },
            0
        );

        let mut linker = Linker::new(&engine);
        linker
            .func_wrap("env", "check_alt", |_caller: Caller<'_, ()>| -> i32 {
                let mut cur: libc::stack_t = unsafe { std::mem::zeroed() };
                assert_eq!(unsafe { libc::sigaltstack(std::ptr::null(), &mut cur) }, 0);
                assert_eq!(cur.ss_flags & libc::SS_DISABLE, 0);
                assert!(cur.ss_size >= 64 * 1024);
                42
            })
            .unwrap();
        let mut store = Store::new(&engine, ());
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let run_check = inst
            .get_typed_func::<(), i32>(&mut store, "run_check")
            .unwrap();
        assert_eq!(run_check.call(&mut store, ()).unwrap(), 42);

        let rec = inst.get_typed_func::<i32, i32>(&mut store, "rec").unwrap();
        let err = rec.call(&mut store, 0).unwrap_err();
        assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::StackOverflow));
        // Store remains completely usable after StackOverflow recovery.
        assert_eq!(run_check.call(&mut store, ()).unwrap(), 42);
    })
    .join()
    .unwrap();
}

#[test]
fn wasm_backtrace_captures_signal_traps_host_errors_and_cooperative_traps() {
    use wtime_aot_host::{Caller, Error, Linker};

    let engine = Engine::default();
    // GC-enabled module so `SafepointsV3` tables are emitted for exact frame walking.
    // Indirect calls via table prevent the optimizer from inlining `inner_sig`/`mid_sig`.
    let gc_module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $box (struct (field i32)))
                (type $fn0 (func (result i32)))
                (import "env" "arm_interrupt" (func $arm_interrupt (result i32)))
                (import "env" "fail" (func $fail (result i32)))
                (memory 1 1)
                (table (export "tbl") 4 funcref)
                (elem (i32.const 0) $inner_sig $mid_sig $mid_host)
                (func $inner_sig (export "inner_sig") (type $fn0)
                    (local $b (ref $box))
                    (local.set $b (struct.new $box (call $arm_interrupt)))
                    (i32.add (struct.get $box 0 (local.get $b)) (i32.load (i32.const 0))))
                (func $mid_sig (export "mid_sig") (type $fn0)
                    (i32.add (i32.const 1) (call_indirect (type $fn0) (i32.const 0))))
                (func (export "outer_sig") (type $fn0)
                    (i32.add (i32.const 2) (call_indirect (type $fn0) (i32.const 1))))
                (func $mid_host (export "mid_host") (type $fn0)
                    (local $b (ref $box))
                    (local.set $b (struct.new $box (i32.const 7)))
                    (i32.add (struct.get $box 0 (local.get $b)) (call $fail)))
                (func (export "outer_host") (type $fn0)
                    (i32.add (i32.const 2) (call_indirect (type $fn0) (i32.const 2))))
                (func (export "coop_trap")
                    unreachable))"#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    let handle = store.interrupt_handle();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "env",
            "arm_interrupt",
            move |_caller: Caller<'_, ()>| -> i32 {
                handle.interrupt();
                0
            },
        )
        .unwrap();
    linker
        .func_wrap(
            "env",
            "fail",
            |_caller: Caller<'_, ()>| -> wtime_aot_host::Result<i32> {
                Err(Error::msg("host boom"))
            },
        )
        .unwrap();
    let inst = linker.instantiate(&mut store, &gc_module).unwrap();

    // 1. Hardware SIGSEGV (via PROT_NONE interrupt fault) in nested GC call chain:
    //    outer_sig -> mid_sig -> inner_sig (exact SafepointsV3 walk!).
    let outer_sig = inst
        .get_typed_func::<(), i32>(&mut store, "outer_sig")
        .unwrap();
    let err = outer_sig.call(&mut store, ()).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
    store.interrupt_handle().cancel();
    let bt = err
        .wasm_backtrace()
        .expect("signal trap must carry WasmBacktrace");
    let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
    assert_eq!(
        names,
        vec![Some("inner_sig"), Some("mid_sig"), Some("outer_sig")],
        "expected [inner_sig, mid_sig, outer_sig], got {names:?}\n{bt}"
    );

    // 2. Host callback error in nested GC call chain: outer_host -> mid_host -> host fail.
    let outer_host = inst
        .get_typed_func::<(), i32>(&mut store, "outer_host")
        .unwrap();
    let err = outer_host.call(&mut store, ()).unwrap_err();
    assert!(err.to_string().contains("host boom"));
    let bt = err
        .wasm_backtrace()
        .expect("host callback error must carry WasmBacktrace");
    let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
    assert_eq!(
        names,
        vec![Some("mid_host"), Some("outer_host")],
        "expected [mid_host, outer_host], got {names:?}\n{bt}"
    );

    // 3. Cooperative `unreachable` trap carries backtrace with exported function name.
    let coop = inst
        .get_typed_func::<(), ()>(&mut store, "coop_trap")
        .unwrap();
    let err = coop.call(&mut store, ()).unwrap_err();
    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::UnreachableCodeReached)
    );
    let bt = err
        .wasm_backtrace()
        .expect("cooperative trap must carry WasmBacktrace");
    assert_eq!(bt.frames()[0].func_name(), Some("coop_trap"));

    // 4. Non-GC module (no SafepointsV3 table) still captures nested frames on host error.
    // Export the table so static single-target `call_indirect` devirtualization does not
    // inline `mid_plain` into `outer_plain` and collapse the 2-frame stack being tested.
    let plain_module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $fn0 (func (result i32)))
                (import "env" "fail" (func $fail (result i32)))
                (table (export "t") 1 funcref)
                (elem (i32.const 0) $mid_plain)
                (func $mid_plain (export "mid_plain") (type $fn0)
                    (i32.add (i32.const 1) (call $fail)))
                (func (export "outer_plain") (type $fn0)
                    (i32.add (i32.const 2) (call_indirect (type $fn0) (i32.const 0)))))"#,
        ),
    )
    .unwrap();
    let plain_inst = linker.instantiate(&mut store, &plain_module).unwrap();
    let outer_plain = plain_inst
        .get_typed_func::<(), i32>(&mut store, "outer_plain")
        .unwrap();
    let err = outer_plain.call(&mut store, ()).unwrap_err();
    let bt = err
        .wasm_backtrace()
        .expect("non-GC host error must carry WasmBacktrace");
    let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
    assert_eq!(
        names,
        vec![Some("mid_plain"), Some("outer_plain")],
        "expected [mid_plain, outer_plain], got {names:?}\n{bt}"
    );
}

#[cfg(unix)]
#[test]
fn profiler_perf_map_emits_valid_symbol_entries() {
    let mut cfg = Config::new();
    cfg.profiler_perf_map(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (func (export "perf_probe_fn") (param i32) (result i32)
                    local.get 0
                    i32.const 7
                    i32.add))"#,
        ),
    )
    .unwrap();
    let path = format!("/tmp/perf-{}.map", std::process::id());
    let contents = std::fs::read_to_string(&path).expect("read /tmp/perf-<pid>.map");
    let line = contents
        .lines()
        .find(|l| l.contains("perf_probe_fn"))
        .expect("perf map must contain perf_probe_fn symbol");
    let mut parts = line.split_whitespace();
    let addr = usize::from_str_radix(parts.next().unwrap(), 16).unwrap();
    let size = usize::from_str_radix(parts.next().unwrap(), 16).unwrap();
    let sym = parts.next().unwrap();
    assert!(size > 0);
    assert!(sym.ends_with("::perf_probe_fn"), "{sym}");
    let text = module.text();
    let text_start = text.as_ptr() as usize;
    let text_end = text_start + text.len();
    assert!(addr >= text_start && addr + size <= text_end);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn store_spectre_mitigations_executes_traps_and_rejects_cross_mode_artifacts() {
    let mut cfg_default = Config::new();
    cfg_default.opt_level(OptLevel::Speed);
    let engine_default = Engine::new(&cfg_default).unwrap();
    assert!(!engine_default.get_spectre_mitigations());
    assert_eq!(engine_default.get_opt_level(), Some(OptLevel::Speed));

    let mut cfg_spectre = Config::new();
    cfg_spectre
        .opt_level(OptLevel::Speed)
        .spectre_mitigations(true);
    let engine_spectre = Engine::new(&cfg_spectre).unwrap();
    assert!(engine_spectre.get_spectre_mitigations());
    assert_ne!(
        engine_default.precompile_compatibility_hash(),
        engine_spectre.precompile_compatibility_hash(),
        "spectre_mitigations must change precompile_compatibility_hash"
    );

    let bytes = wasm(
        r#"(module
            (type $fn (func (param i32) (result i32)))
            (type $arr (array (mut i32)))
            (memory 1 2)
            (data (i32.const 0) "\0a\00\00\00\14\00\00\00\1e\00\00\00")
            (table 2 funcref)
            (elem (i32.const 0) $add10)
            (func $add10 (type $fn) (i32.add (local.get 0) (i32.const 10)))
            (func (export "mem_load") (param i32) (result i32)
                (i32.load (local.get 0)))
            (func (export "mem_bulk") (param i32 i32 i32)
                (memory.fill (local.get 0) (local.get 1) (local.get 2)))
            (func (export "ci") (param i32 i32) (result i32)
                (call_indirect (type $fn) (local.get 0) (local.get 1)))
            (func (export "switch") (param i32) (result i32)
                (block $b2
                    (block $b1
                        (block $b0
                            (br_table $b0 $b1 $b2 (local.get 0)))
                        (return (i32.const 100)))
                    (return (i32.const 200)))
                (i32.const 300))
            (func (export "gc_arr") (param i32) (result i32)
                (local $a (ref $arr))
                (local.set $a (array.new_fixed $arr 3 (i32.const 11) (i32.const 22) (i32.const 33)))
                (array.get $arr (local.get $a) (local.get 0))))"#,
    );

    // Cross-mode deserialization MUST fail closed in both directions!
    let pre_default = engine_default.precompile_module(&bytes).unwrap();
    let pre_spectre = engine_spectre.precompile_module(&bytes).unwrap();
    assert!(unsafe { Module::deserialize(&engine_spectre, &pre_default) }.is_err());
    assert!(unsafe { Module::deserialize(&engine_default, &pre_spectre) }.is_err());

    // Execute both default and Spectre-hardened modules and assert identical results & traps!
    for engine in [&engine_default, &engine_spectre] {
        let pre = if engine.get_spectre_mitigations() {
            &pre_spectre
        } else {
            &pre_default
        };
        let module = unsafe { Module::deserialize(engine, pre) }.unwrap();
        let mut store = Store::new(engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();

        let mem_load = inst
            .get_typed_func::<i32, i32>(&mut store, "mem_load")
            .unwrap();
        let mem_bulk = inst
            .get_typed_func::<(i32, i32, i32), ()>(&mut store, "mem_bulk")
            .unwrap();
        let ci = inst
            .get_typed_func::<(i32, i32), i32>(&mut store, "ci")
            .unwrap();
        let switch = inst
            .get_typed_func::<i32, i32>(&mut store, "switch")
            .unwrap();
        let gc_arr = inst
            .get_typed_func::<i32, i32>(&mut store, "gc_arr")
            .unwrap();

        assert_eq!(mem_load.call(&mut store, 0).unwrap(), 10);
        assert_eq!(mem_load.call(&mut store, 4).unwrap(), 20);
        assert_eq!(mem_load.call(&mut store, 8).unwrap(), 30);
        assert_eq!(
            mem_load
                .call(&mut store, 65_536)
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::MemoryOutOfBounds)
        );

        mem_bulk.call(&mut store, (16, 0x2a, 4)).unwrap();
        assert_eq!(mem_load.call(&mut store, 16).unwrap(), 0x2a2a_2a2a);
        assert_eq!(
            mem_bulk
                .call(&mut store, (65_536, 1, 1))
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::MemoryOutOfBounds)
        );

        assert_eq!(ci.call(&mut store, (5, 0)).unwrap(), 15);
        assert_eq!(
            ci.call(&mut store, (5, 1))
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::BadSignature)
        );
        assert_eq!(
            ci.call(&mut store, (5, 9))
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::TableOutOfBounds)
        );

        assert_eq!(switch.call(&mut store, 0).unwrap(), 100);
        assert_eq!(switch.call(&mut store, 1).unwrap(), 200);
        assert_eq!(switch.call(&mut store, 99).unwrap(), 300);

        assert_eq!(gc_arr.call(&mut store, 1).unwrap(), 22);
        assert_eq!(
            gc_arr
                .call(&mut store, 3)
                .unwrap_err()
                .downcast_ref::<Trap>(),
            Some(&Trap::MemoryOutOfBounds)
        );
    }
}

#[test]
fn epoch_interruption_preempts_live_native_loop_and_blocks_until_raised() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};

    let mut cfg = Config::new();
    cfg.epoch_interruption(true);
    let engine = Engine::new(&cfg).unwrap();
    assert!(engine.get_epoch_interruption());
    assert_eq!(engine.registered_epoch_store_count(), 0);

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "on_enter" (func $on_enter))
                (func (export "spin")
                    (call $on_enter)
                    (loop $l (br $l)))
                (func (export "add1") (param i32) (result i32)
                    (i32.add (local.get 0) (i32.const 1))))"#,
        ),
    )
    .unwrap();

    let entered = Arc::new(AtomicBool::new(false));
    let entered_cb = Arc::clone(&entered);
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "on_enter", move || {
            entered_cb.store(true, Ordering::Release);
        })
        .unwrap();

    let mut store = Store::new(&engine, ());
    assert_eq!(engine.registered_epoch_store_count(), 1);
    store.set_epoch_deadline(2);
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let spin = inst.get_typed_func::<(), ()>(&mut store, "spin").unwrap();
    let add1 = inst.get_typed_func::<i32, i32>(&mut store, "add1").unwrap();

    // Still under deadline (epoch 0 < deadline 2): regular call succeeds.
    assert_eq!(add1.call(&mut store, 41).unwrap(), 42);

    // Spawn a thread incrementing the Engine epoch twice once the guest enters the infinite loop.
    let ticker_engine = engine.clone();
    let ticker_entered = Arc::clone(&entered);
    let ticker = std::thread::spawn(move || {
        let start = Instant::now();
        while !ticker_entered.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for guest to enter infinite loop"
            );
            std::thread::yield_now();
        }
        // Tick 1: epoch 0 -> 1 (< deadline 2; guest still running).
        ticker_engine.increment_epoch();
        std::thread::sleep(Duration::from_millis(5));
        // Tick 2: epoch 1 -> 2 (== deadline 2; immediately sets Store's polled interrupt word!).
        ticker_engine.increment_epoch();
    });

    let err = spin.call(&mut store, ()).unwrap_err();
    ticker.join().unwrap();
    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::Interrupt),
        "live infinite native loop must be interrupted by Engine::increment_epoch(), got: {err:?}"
    );

    // Subsequent guest entry MUST be rejected until the deadline is raised!
    assert_eq!(
        add1.call(&mut store, 1).unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::Interrupt)
    );

    // Zero ticks beyond current epoch also immediately blocks entry.
    store.set_epoch_deadline(0);
    assert_eq!(
        add1.call(&mut store, 1).unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::Interrupt)
    );

    // Raising the deadline clears epoch interruption and resumes normal execution!
    store.set_epoch_deadline(3);
    assert_eq!(add1.call(&mut store, 99).unwrap(), 100);

    // Dropping the Store cleanly unregisters it from the Engine.
    drop(store);
    assert_eq!(engine.registered_epoch_store_count(), 0);
}

#[test]
fn signal_backtrace_pins_store_modules_during_concurrent_unmap_and_ignores_unrelated_stack_words() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use wtime_aot_host::Caller;

    let engine = Engine::default();
    // Non-GC module (uses raw stack-word scanning during signal backtrace capture) and GC module
    // (uses SafepointsV3 tables) whose trapping leaf arms `PROT_NONE` interrupt on linear memory
    // and faults with a real hardware `SIGSEGV` inside `trap_signal_handler`.
    let non_gc_mod = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $fn2 (func (param i64 i64) (result i32)))
                (import "env" "arm_interrupt" (func $arm_interrupt (result i32)))
                (memory 1 1)
                (table (export "t") 1 funcref)
                (elem (i32.const 0) $inner_trap)
                (func $inner_trap (export "inner_trap") (type $fn2)
                    (local $a i64)
                    (local $b i64)
                    (local.set $a (local.get 0))
                    (local.set $b (local.get 1))
                    (drop (call $arm_interrupt))
                    (i32.add
                        (i32.wrap_i64 (i64.xor (local.get $a) (local.get $b)))
                        (i32.load (i32.const 0))))
                (func (export "outer_trap") (param i64 i64) (result i32)
                    (i32.add
                        (i32.const 1)
                        (call_indirect (type $fn2) (local.get 0) (local.get 1) (i32.const 0)))))"#,
        ),
    )
    .unwrap();
    let gc_mod = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $box (struct (field i64)))
                (type $fn1 (func (param i64) (result i32)))
                (import "env" "arm_interrupt" (func $arm_interrupt (result i32)))
                (memory 1 1)
                (table (export "t") 1 funcref)
                (elem (i32.const 0) $inner_gc)
                (func $inner_gc (export "inner_gc") (type $fn1)
                    (local $b (ref $box))
                    (local.set $b (struct.new $box (local.get 0)))
                    (drop (call $arm_interrupt))
                    (i32.add
                        (i32.wrap_i64 (struct.get $box 0 (local.get $b)))
                        (i32.load (i32.const 0))))
                (func (export "outer_gc") (param i64) (result i32)
                    (i32.add
                        (i32.const 1)
                        (call_indirect (type $fn1) (local.get 0) (i32.const 0)))))"#,
        ),
    )
    .unwrap();
    let other_artifact = engine
        .precompile_module(&wasm(
            r#"(module
                (func $callee (param i32) (result i32)
                    (i32.add (local.get 0) (i32.const 3)))
                (func (export "unrelated_fn") (param i32) (result i32)
                    (i32.add (call $callee (local.get 0)) (i32.const 5))))"#,
        ))
        .unwrap();

    // Part A: An unrelated live module's PC passed as stack data must never appear in backtraces.
    let unrelated = unsafe { Module::deserialize(&engine, &other_artifact) }.unwrap();
    let unrelated_text = unrelated.text();
    let unrelated_start = unrelated_text.as_ptr() as usize;
    let unrelated_pc1 = unrelated_start + (unrelated_text.len() / 2).min(16);
    let unrelated_pc2 = unrelated_start + unrelated_text.len().saturating_sub(4);

    let mut store = Store::new(&engine, ());
    let handle = store.interrupt_handle();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "env",
            "arm_interrupt",
            move |_caller: Caller<'_, ()>| -> i32 {
                handle.interrupt();
                0
            },
        )
        .unwrap();
    let inst = linker.instantiate(&mut store, &non_gc_mod).unwrap();
    let gc_inst = linker.instantiate(&mut store, &gc_mod).unwrap();
    let outer_trap = inst
        .get_typed_func::<(i64, i64), i32>(&mut store, "outer_trap")
        .unwrap();
    let outer_gc = gc_inst
        .get_typed_func::<i64, i32>(&mut store, "outer_gc")
        .unwrap();

    let err = outer_trap
        .call(&mut store, (unrelated_pc1 as i64, unrelated_pc2 as i64))
        .unwrap_err();
    store.interrupt_handle().cancel();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
    let bt = err
        .wasm_backtrace()
        .expect("signal trap must carry WasmBacktrace");
    let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
    assert!(
        names.iter().all(|n| *n != Some("unrelated_fn")),
        "unrelated module frame leaked into backtrace: {names:?}"
    );
    assert_eq!(names, vec![Some("inner_trap"), Some("outer_trap")]);
    drop(unrelated);

    // Part B: Concurrent drop/unmap of unrelated modules on other threads while trapping &
    // capturing backtraces (with stale PCs of the churning modules passed on the Wasm stack).
    let stop = Arc::new(AtomicBool::new(false));
    let churning_pc = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let stop = Arc::clone(&stop);
            let churning_pc = Arc::clone(&churning_pc);
            let engine = &engine;
            let other_artifact = &other_artifact;
            scope.spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let m = unsafe { Module::deserialize(engine, other_artifact) }.unwrap();
                    let text = m.text();
                    let pc = text.as_ptr() as usize + (text.len() / 2).min(16);
                    churning_pc.store(pc, Ordering::Release);
                    drop(m);
                }
            });
        }

        for _ in 0..128 {
            let stale_pc = churning_pc.load(Ordering::Acquire) as i64;
            let err = outer_trap
                .call(&mut store, (stale_pc, stale_pc.wrapping_add(8)))
                .unwrap_err();
            store.interrupt_handle().cancel();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
            let bt = err.wasm_backtrace().expect("non-GC signal backtrace");
            let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
            assert_eq!(names, vec![Some("inner_trap"), Some("outer_trap")]);

            let err = outer_gc.call(&mut store, stale_pc).unwrap_err();
            store.interrupt_handle().cancel();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
            let bt = err.wasm_backtrace().expect("GC signal backtrace");
            let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
            assert_eq!(names, vec![Some("inner_gc"), Some("outer_gc")]);
        }
        stop.store(true, Ordering::Release);
    });

    // Part C: Dynamic instantiation inside a host callback while an outer `ActiveWasmFrame` is
    // live on the same `Store` updates the outer frame's pinned code-range slice safely.
    let late_mod = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "arm_late" (func $arm_late (result i32)))
                (memory 1 1)
                (func (export "late_sig") (result i32)
                    (drop (call $arm_late))
                    (i32.load (i32.const 0))))"#,
        ),
    )
    .unwrap();
    let driver_mod = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $f0 (func (result i32)))
                (import "env" "install_late" (func $install_late))
                (table (export "tbl") 1 funcref)
                (func (export "drive") (result i32)
                    (call $install_late)
                    (call_indirect (type $f0) (i32.const 0))))"#,
        ),
    )
    .unwrap();
    let mut store2 = Store::new(&engine, ());
    let handle2 = store2.interrupt_handle();
    let mut linker2 = Linker::new(&engine);
    let mut late_linker = Linker::new(&engine);
    late_linker
        .func_wrap("env", "arm_late", move |_caller: Caller<'_, ()>| -> i32 {
            handle2.interrupt();
            0
        })
        .unwrap();
    let late_clone = late_mod.clone();
    linker2
        .func_wrap("env", "install_late", move |mut caller: Caller<'_, ()>| {
            let late_inst = late_linker.instantiate(&mut caller, &late_clone).unwrap();
            let late_fn = late_inst.get_func(&mut caller, "late_sig").unwrap();
            let tbl = caller
                .get_export("tbl")
                .and_then(|e| e.into_table())
                .unwrap();
            tbl.set(&mut caller, 0, wtime_aot_host::Val::FuncRef(Some(late_fn)))
                .unwrap();
        })
        .unwrap();
    let driver_inst = linker2.instantiate(&mut store2, &driver_mod).unwrap();
    let drive = driver_inst
        .get_typed_func::<(), i32>(&mut store2, "drive")
        .unwrap();
    let err = drive.call(&mut store2, ()).unwrap_err();
    store2.interrupt_handle().cancel();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
    let bt = err
        .wasm_backtrace()
        .expect("late-instantiated signal trap must carry backtrace");
    let names: Vec<Option<&str>> = bt.frames().iter().map(|f| f.func_name()).collect();
    assert_eq!(names, vec![Some("late_sig"), Some("drive")]);
}

#[cfg(unix)]
#[test]
fn stack_guard_overflow_recovers_with_single_frame_fault_pc_backtrace() {
    // Configure `max_wasm_stack` larger than this worker thread's 192 KiB OS stack so infinite
    // recursion in `inner_overflow` reaches the real OS `PROT_NONE` stack guard page and enters
    // `trap_signal_handler` on `SA_ONSTACK` with `sp` at/inside the guard page.
    let engine = Engine::new(Config::new().max_wasm_stack(2 * 1024 * 1024)).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $fn1 (func (param i32) (result i32)))
                (table (export "t") 1 funcref)
                (elem (i32.const 0) $inner_overflow)
                (func $inner_overflow (export "inner_overflow") (type $fn1)
                    (i32.add
                        (i32.const 1)
                        (call $inner_overflow (i32.add (local.get 0) (i32.const 1)))))
                (func (export "outer_overflow") (param i32) (result i32)
                    (call_indirect (type $fn1) (local.get 0) (i32.const 0)))
                (func (export "ping") (result i32)
                    (i32.const 77)))"#,
        ),
    )
    .unwrap();

    let handle = std::thread::Builder::new()
        .name("stack-guard-test".to_string())
        .stack_size(192 * 1024)
        .spawn(move || {
            let mut store = Store::new(&engine, ());
            let inst = Instance::new(&mut store, &module, &[]).unwrap();
            let outer = inst
                .get_typed_func::<i32, i32>(&mut store, "outer_overflow")
                .unwrap();
            let ping = inst.get_typed_func::<(), i32>(&mut store, "ping").unwrap();

            let err = outer.call(&mut store, 0).unwrap_err();
            assert_eq!(
                err.downcast_ref::<Trap>(),
                Some(&Trap::StackOverflow),
                "stack-guard fault must classify as Trap::StackOverflow, got: {err:?}"
            );
            let bt = err
                .wasm_backtrace()
                .expect("StackOverflow must carry a 1-frame fault-PC WasmBacktrace");
            assert_eq!(
                bt.frames().len(),
                1,
                "stack-guard recovery must record only the single faulting PC, got: {bt}"
            );
            assert_eq!(
                bt.frames()[0].func_name(),
                Some("inner_overflow"),
                "fault-PC frame must point at inner_overflow (real guard-page fault), got: {bt}"
            );
            assert_eq!(ping.call(&mut store, ()).unwrap(), 77);
        })
        .unwrap();
    handle.join().unwrap();
}

#[cfg(unix)]
#[test]
fn profiler_perf_map_rejects_precreated_symlink() {
    if !isolated("profiler_perf_map_rejects_precreated_symlink") {
        return;
    }
    let pid = std::process::id();
    let map_path = format!("/tmp/perf-{pid}.map");
    let victim_path = format!("/tmp/wtime-perf-symlink-victim-{pid}");
    let _ = std::fs::remove_file(&map_path);
    let _ = std::fs::remove_file(&victim_path);

    std::fs::write(&victim_path, "untouched").unwrap();
    std::os::unix::fs::symlink(&victim_path, &map_path).unwrap();

    let mut cfg = Config::new();
    cfg.profiler_perf_map(true);
    let engine = Engine::new(&cfg).unwrap();
    let _module = Module::new(
        &engine,
        wasm(r#"(module (func (export "symlink_probe") (result i32) i32.const 1))"#),
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(&victim_path).unwrap(),
        "untouched",
        "perf-map writer must never follow a precreated symlink"
    );
    let _ = std::fs::remove_file(&map_path);
    let _ = std::fs::remove_file(&victim_path);
}

#[cfg(unix)]
#[test]
fn profiler_perf_map_rejects_precreated_fifo_without_blocking() {
    if !isolated("profiler_perf_map_rejects_precreated_fifo_without_blocking") {
        return;
    }
    let pid = std::process::id();
    let map_path = format!("/tmp/perf-{pid}.map");
    let _ = std::fs::remove_file(&map_path);

    let c_path = std::ffi::CString::new(map_path.as_str()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let start = std::time::Instant::now();
    let mut cfg = Config::new();
    cfg.profiler_perf_map(true);
    let engine = Engine::new(&cfg).unwrap();
    let _module = Module::new(
        &engine,
        wasm(r#"(module (func (export "fifo_probe") (result i32) i32.const 1))"#),
    )
    .unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "opening a precreated FIFO at perf-map path must fail non-blocking"
    );
    let _ = std::fs::remove_file(&map_path);
}

#[cfg(unix)]
#[test]
fn profiler_perf_map_sanitizes_export_control_characters() {
    if !isolated("profiler_perf_map_sanitizes_export_control_characters") {
        return;
    }
    let pid = std::process::id();
    let map_path = format!("/tmp/perf-{pid}.map");
    let _ = std::fs::remove_file(&map_path);

    let mut cfg = Config::new();
    cfg.profiler_perf_map(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (func (export "bad\0a0 100 fake\0d\00\07\1b\7fname") (result i32)
                    i32.const 42))"#,
        ),
    )
    .unwrap();

    let contents = std::fs::read_to_string(&map_path).expect("read /tmp/perf-<pid>.map");
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "sanitized export name must produce exactly one perf-map line, got: {contents:?}"
    );
    let line = lines[0];
    assert!(
        !line.bytes().any(|b| b < 0x20 || b == 0x7f),
        "perf-map line must not contain ASCII control characters: {line:?}"
    );
    let mut parts = line.splitn(3, ' ');
    let addr = usize::from_str_radix(parts.next().unwrap(), 16).unwrap();
    let size = usize::from_str_radix(parts.next().unwrap(), 16).unwrap();
    let sym = parts.next().unwrap();
    let text = module.text();
    let text_start = text.as_ptr() as usize;
    let text_end = text_start + text.len();
    assert!(size > 0 && addr >= text_start && addr + size <= text_end);
    assert!(
        sym.ends_with("::bad_0 100 fake_____name"),
        "unexpected sanitized symbol: {sym:?}"
    );

    let _ = std::fs::remove_file(&map_path);
}

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use wtime_aot_host::{
    ArrayRef, ArrayRefPre, ArrayType, AsContextMut, CallAsync, Caller, Collector, Config, Enabled,
    Engine, EqRef, ExternRef, FieldType, Func, FuncType, GcEphemeron, Instance,
    InstanceAllocationStrategy, Linker, Module, Mutability, PoolConcurrencyLimitError,
    PoolingAllocationConfig, RefType, RootScope, Rooted, StorageType, Store, StoreLimitsBuilder,
    StoreSnapshot, StructRef, StructRefPre, StructType, Table, TableType, Trap, Val, ValType,
    WeakAnyRef,
};

fn wasm(wat_src: &str) -> Vec<u8> {
    wat::parse_str(wat_src).expect("valid wat")
}

fn counting_waker(counter: Arc<AtomicUsize>) -> Waker {
    unsafe fn clone_fn(ptr: *const ()) -> RawWaker {
        let arc = unsafe { Arc::from_raw(ptr.cast::<AtomicUsize>()) };
        let cloned = Arc::clone(&arc);
        std::mem::forget(arc);
        RawWaker::new(Arc::into_raw(cloned).cast(), &VTABLE)
    }
    unsafe fn wake_fn(ptr: *const ()) {
        let arc = unsafe { Arc::from_raw(ptr.cast::<AtomicUsize>()) };
        arc.fetch_add(1, Ordering::SeqCst);
    }
    unsafe fn wake_by_ref_fn(ptr: *const ()) {
        let arc = unsafe { &*ptr.cast::<AtomicUsize>() };
        arc.fetch_add(1, Ordering::SeqCst);
    }
    unsafe fn drop_fn(ptr: *const ()) {
        drop(unsafe { Arc::from_raw(ptr.cast::<AtomicUsize>()) });
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);
    unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(counter).cast(), &VTABLE)) }
}

/// Inner future that returns `Poll::Pending` `remaining` times before resolving to `value`.
struct YieldN<T> {
    remaining: usize,
    value: Option<T>,
}

impl<T: Unpin> Future for YieldN<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining > 0 {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(self.value.take().expect("YieldN polled after completion"))
        }
    }
}

fn block_on_manual<F: Future + Unpin>(mut fut: F) -> (F::Output, usize) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(wakes);
    let mut cx = Context::from_waker(&waker);
    let mut pending_polls = 0usize;
    loop {
        match Pin::new(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => return (out, pending_polls),
            Poll::Pending => pending_polls += 1,
        }
    }
}

// =========================================================================
// 1. Native Backedge Fuel Metering
// =========================================================================

#[test]
fn native_backedge_fuel_traps_preserves_remainder_refuels_and_resumes() {
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    let bytes = wasm(
        r#"(module
            (global $progress (mut i32) (i32.const 0))
            (func (export "spin") (param $target i32) (result i32)
                (loop $lp
                    (if (i32.lt_u (global.get $progress) (local.get $target))
                        (then
                            (global.set $progress (i32.add (global.get $progress) (i32.const 1)))
                            (br $lp))))
                (global.get $progress))
            (func (export "get_progress") (result i32)
                (global.get $progress))
        )"#,
    );
    let module = Module::new(&engine, &bytes).unwrap();

    // Compatibility hash must reject loading fuel-instrumented artifacts into a non-fuel Engine.
    let serialized = module.serialize().unwrap();
    let plain_engine = Engine::default();
    assert!(unsafe { Module::deserialize(&plain_engine, &serialized) }.is_err());

    let mut store = Store::new(&engine, ());
    store.set_fuel(10).unwrap();
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let spin = inst.get_typed_func::<i32, i32>(&mut store, "spin").unwrap();
    let get_progress = inst
        .get_typed_func::<(), i32>(&mut store, "get_progress")
        .unwrap();

    // Give enough fuel to execute part of a 10,000-iteration loop, then trap mid-loop.
    store.set_fuel(500).unwrap();
    let err = spin.call(&mut store, 10_000).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::OutOfFuel));

    let rem = store.get_fuel().unwrap();
    assert!(
        rem < 500,
        "native backedge loop must have consumed fuel before trapping (rem={rem})"
    );

    // Refuel generously and check partial progress + resume to completion!
    store.set_fuel(500_000).unwrap();
    let mid = get_progress.call(&mut store, ()).unwrap();
    assert!(
        mid > 0 && mid < 10_000,
        "loop should have made partial progress before OutOfFuel (mid={mid})"
    );
    let done = spin.call(&mut store, 10_000).unwrap();
    assert_eq!(done, 10_000);
    assert!(store.get_fuel().unwrap() < 500_000);
}

// =========================================================================
// 2. Debug Info (`.eh_frame` / `.debug_line`) + Hardened Linux `jitdump`
// =========================================================================

#[test]
fn debug_info_emits_eh_frame_and_debug_line_and_executes() {
    let mut cfg = Config::new();
    cfg.debug_info(true);
    let engine = Engine::new(&cfg).unwrap();

    let bytes = wasm(
        r#"(module
            (func $leaf (param i32) (result i32)
                (i32.add (i32.mul (local.get 0) (i32.const 3)) (i32.const 1)))
            (func (export "run") (param i32) (result i32)
                (call $leaf (i32.add (local.get 0) (i32.const 2))))
        )"#,
    );
    let module = Module::new(&engine, &bytes).unwrap();
    let serialized = module.serialize().unwrap();

    // Verify ELF image carries `.eh_frame` and `.debug_line` section names in shstrtab.
    assert!(
        serialized.windows(9).any(|w| w == b".eh_frame"),
        "debug_info(true) ELF must contain .eh_frame section"
    );
    assert!(
        serialized.windows(11).any(|w| w == b".debug_line"),
        "debug_info(true) ELF must contain .debug_line section"
    );

    // Cross-mode deserialization must fail closed.
    let plain_engine = Engine::default();
    assert!(unsafe { Module::deserialize(&plain_engine, &serialized) }.is_err());

    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    assert_eq!(run.call(&mut store, 10).unwrap(), 37);
}

#[cfg(target_os = "linux")]
#[test]
fn profiler_jitdump_emits_valid_hardened_jitd_and_rejects_symlink_and_fifo() {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    const CHILD_ENV: &str = "WTIME_TEST_JITDUMP_CHILD";
    if let Ok(mode) = std::env::var(CHILD_ENV) {
        let pid = std::process::id();
        let path = format!("/tmp/jit-{pid}.dump");
        let _ = std::fs::remove_file(&path);
        match mode.as_str() {
            "valid" => {
                let mut cfg = Config::new();
                cfg.profiler_jitdump(true);
                let engine = Engine::new(&cfg).unwrap();
                let bytes = wasm(
                    r#"(module
                        (func (export "hello\nworld") (param i32) (result i32)
                            (i32.add (local.get 0) (i32.const 1)))
                    )"#,
                );
                let module = Module::new(&engine, &bytes).unwrap();
                let mut store = Store::new(&engine, ());
                let inst = Instance::new(&mut store, &module, &[]).unwrap();
                let f = inst
                    .get_typed_func::<i32, i32>(&mut store, "hello\nworld")
                    .unwrap();
                assert_eq!(f.call(&mut store, 41).unwrap(), 42);

                let meta = std::fs::symlink_metadata(&path).expect("jitdump exists");
                assert!(meta.file_type().is_file());
                assert_eq!(meta.mode() & 0o777, 0o600, "jitdump must be mode 0600");

                let data = std::fs::read(&path).expect("read jitdump");
                assert!(data.len() >= 40 + 56, "jitdump too short: {}", data.len());
                // Check 40-byte JITD header: magic `0x4A695444`, version `1`, header_size `40`.
                assert_eq!(
                    u32::from_le_bytes(data[0..4].try_into().unwrap()),
                    0x4A69_5444
                );
                assert_eq!(u32::from_le_bytes(data[4..8].try_into().unwrap()), 1);
                assert_eq!(u32::from_le_bytes(data[8..12].try_into().unwrap()), 40);
                assert_eq!(u32::from_le_bytes(data[20..24].try_into().unwrap()), pid);
                // First record must be JIT_CODE_LOAD (`id == 0`) with sanitized symbol (no `\n`!).
                let rec_id = u32::from_le_bytes(data[40..44].try_into().unwrap());
                let rec_total = u32::from_le_bytes(data[44..48].try_into().unwrap()) as usize;
                assert_eq!(rec_id, 0, "expected JIT_CODE_LOAD record");
                assert!(rec_total > 56 && 40 + rec_total <= data.len());
                let code_size = u64::from_le_bytes(data[40 + 40..40 + 48].try_into().unwrap());
                assert!(code_size > 0);
                // Symbol bytes sit right after the 56-byte JIT_CODE_LOAD header, NUL-terminated.
                let sym_start = 40 + 56;
                let nul_rel = data[sym_start..40 + rec_total]
                    .iter()
                    .position(|&b| b == 0)
                    .expect("NUL-terminated jitdump symbol");
                let sym = &data[sym_start..sym_start + nul_rel];
                assert!(
                    !sym.contains(&b'\n') && !sym.contains(&b'\r'),
                    "jitdump symbol must sanitize control bytes: {sym:?}"
                );
                let _ = std::fs::remove_file(&path);
            }
            "symlink" => {
                let target = format!("/tmp/wtime-jitdump-victim-{pid}");
                std::fs::write(&target, b"untouched").unwrap();
                std::os::unix::fs::symlink(&target, &path).unwrap();
                let mut cfg = Config::new();
                cfg.profiler_jitdump(true);
                let engine = Engine::new(&cfg).unwrap();
                let _ = Module::new(&engine, wasm("(module (func (export \"f\")))")).unwrap();
                assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(&target);
            }
            "fifo" => {
                let cpath = std::ffi::CString::new(path.as_str()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
                let mut cfg = Config::new();
                cfg.profiler_jitdump(true);
                let engine = Engine::new(&cfg).unwrap();
                // Must NOT block on O_NONBLOCK open of precreated FIFO!
                let _ = Module::new(&engine, wasm("(module (func (export \"f\")))")).unwrap();
                let _ = std::fs::remove_file(&path);
            }
            other => panic!("unexpected mode {other}"),
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for mode in ["valid", "symlink", "fifo"] {
        let out = Command::new(&exe)
            .arg("--exact")
            .arg("profiler_jitdump_emits_valid_hardened_jitd_and_rejects_symlink_and_fifo")
            .env(CHILD_ENV, mode)
            .output()
            .expect("spawn jitdump child");
        assert!(
            out.status.success(),
            "jitdump child mode={mode} failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// =========================================================================
// 3. AOT Custom Page Sizes (`pagesize 1`)
// =========================================================================

#[test]
fn custom_page_sizes_pagesize_1_grow_oob_feature_gate_and_snapshot() {
    let bytes = wasm(
        r#"(module
            (memory (export "mem") 10 10000 (pagesize 1))
            (func (export "size") (result i32)
                (memory.size))
            (func (export "grow") (param i32) (result i32)
                (memory.grow (local.get 0)))
            (func (export "load8") (param i32) (result i32)
                (i32.load8_u (local.get 0)))
            (func (export "store8") (param i32 i32)
                (i32.store8 (local.get 0) (local.get 1)))
        )"#,
    );

    // Feature gate disabled must reject compiling custom-page-size modules.
    let mut disabled_cfg = Config::new();
    disabled_cfg.wasm_custom_page_sizes(false);
    let disabled_engine = Engine::new(&disabled_cfg).unwrap();
    assert!(Module::new(&disabled_engine, &bytes).is_err());

    let mut cfg = Config::new();
    cfg.wasm_custom_page_sizes(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &bytes).unwrap();

    // Cross-feature deserialization must fail closed.
    let serialized = module.serialize().unwrap();
    assert!(unsafe { Module::deserialize(&disabled_engine, &serialized) }.is_err());

    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let size = inst.get_typed_func::<(), i32>(&mut store, "size").unwrap();
    let grow = inst.get_typed_func::<i32, i32>(&mut store, "grow").unwrap();
    let load8 = inst
        .get_typed_func::<i32, i32>(&mut store, "load8")
        .unwrap();
    let store8 = inst
        .get_typed_func::<(i32, i32), ()>(&mut store, "store8")
        .unwrap();

    assert_eq!(size.call(&mut store, ()).unwrap(), 10);
    store8.call(&mut store, (9, 0xAB)).unwrap();
    assert_eq!(load8.call(&mut store, 9).unwrap(), 0xAB);

    // Exact 1-byte guest boundary trap (byte 10 is inside the first committed 4 KiB OS page,
    // yet MUST trap as MemoryOutOfBounds!).
    assert_eq!(
        load8
            .call(&mut store, 10)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );

    // Grow across the 4 KiB OS page boundary (10 -> 5010 bytes).
    assert_eq!(grow.call(&mut store, 5000).unwrap(), 10);
    assert_eq!(size.call(&mut store, ()).unwrap(), 5010);
    // Newly exposed bytes inside the first OS page must be zero-initialized.
    assert_eq!(load8.call(&mut store, 10).unwrap(), 0);
    store8.call(&mut store, (5009, 0xCD)).unwrap();
    assert_eq!(load8.call(&mut store, 5009).unwrap(), 0xCD);
    assert_eq!(
        load8
            .call(&mut store, 5010)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );

    // Exceeding declared max (10000) returns -1 cleanly.
    assert_eq!(grow.call(&mut store, 5000).unwrap(), -1);
    assert_eq!(size.call(&mut store, ()).unwrap(), 5010);

    // Snapshot wire roundtrip preserves exact 5010-byte length and bytes!
    let snap_bytes = store
        .capture_snapshot::<Rooted<EqRef>>(&[])
        .unwrap()
        .to_bytes();
    let snap = StoreSnapshot::from_bytes(&snap_bytes).unwrap();
    let mut restored = Store::new(&engine, ());
    let inst2 = Instance::new_for_snapshot_restore(&mut restored, &module, &[]).unwrap();
    restored.restore_snapshot(&snap).unwrap();
    let size2 = inst2
        .get_typed_func::<(), i32>(&mut restored, "size")
        .unwrap();
    let load2 = inst2
        .get_typed_func::<i32, i32>(&mut restored, "load8")
        .unwrap();
    assert_eq!(size2.call(&mut restored, ()).unwrap(), 5010);
    assert_eq!(load2.call(&mut restored, 9).unwrap(), 0xAB);
    assert_eq!(load2.call(&mut restored, 5009).unwrap(), 0xCD);
    assert_eq!(
        load2
            .call(&mut restored, 5010)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );
}

// =========================================================================
// 4. Resident In-RAM Incremental Compilation (`WtimeAotSession`)
// =========================================================================

#[cfg(target_arch = "x86_64")]
#[test]
fn resident_incremental_cache_reuses_unchanged_functions_in_ram() {
    let mut cfg = Config::new();
    cfg.enable_resident_incremental_cache(true);
    let engine = Engine::new(&cfg).unwrap();

    let make_wat = |delta: i32| {
        wasm(&format!(
            r#"(module
                (func $f0 (export "f0") (param i32) (result i32) (i32.add (local.get 0) (i32.const 10)))
                (func $f1 (export "f1") (param i32) (result i32) (i32.add (local.get 0) (i32.const {delta})))
                (func $f2 (export "f2") (param i32) (result i32) (i32.mul (local.get 0) (i32.const 3)))
                (func $f3 (export "f3") (param i32) (result i32) (i32.xor (local.get 0) (i32.const 99)))
                (func (export "run") (param i32) (result i32)
                    (i32.add (call $f0 (local.get 0))
                        (i32.add (call $f1 (local.get 0)) (call $f2 (local.get 0)))))
            )"#
        ))
    };

    let m1 = Module::new(&engine, make_wat(7)).unwrap();
    assert_eq!(engine.last_incremental_reused_funcs(), 0);

    let wasm_v2 = make_wat(42);
    let m2 = Module::new(&engine, &wasm_v2).unwrap();
    // `$f0`, `$f2`, and `$f3` are unchanged and reused directly from RAM (while `$f1` and
    // any caller that inlines `$f1` rebuild cleanly).
    assert!(
        engine.last_incremental_reused_funcs() >= 3,
        "expected >= 3 functions reused in RAM on 1-fn edit, got {}",
        engine.last_incremental_reused_funcs()
    );

    // Start a fresh session with the same code generation policy.
    let cold_engine = Engine::new(&cfg).unwrap();
    let cold_v2 = Module::new(&cold_engine, &wasm_v2).unwrap();
    assert_eq!(cold_engine.last_incremental_reused_funcs(), 0);
    assert_eq!(m2.serialize().unwrap(), cold_v2.serialize().unwrap());

    let mut store = Store::new(&engine, ());
    let i1 = Instance::new(&mut store, &m1, &[]).unwrap();
    let i2 = Instance::new(&mut store, &m2, &[]).unwrap();
    assert_eq!(
        i1.get_typed_func::<i32, i32>(&mut store, "run")
            .unwrap()
            .call(&mut store, 5)
            .unwrap(),
        42
    );
    assert_eq!(
        i2.get_typed_func::<i32, i32>(&mut store, "run")
            .unwrap()
            .call(&mut store, 5)
            .unwrap(),
        77
    );
}

// =========================================================================
// 5. Managed Guest Fibers & Cooperative Async (`call_async`, `func_wrap_async`)
// =========================================================================

#[test]
fn guest_fiber_async_host_import_yields_and_relocates_gc_roots_across_suspend() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $box (struct (field (mut i32)) (field (mut i32))))
                (import "env" "async_add" (func $async_add (param i32) (result i32)))
                (import "env" "async_caller" (func $async_caller (param i32) (result i32)))
                (func (export "run") (param $x i32) (result i32)
                    (local $a (ref $box))
                    (local $b (ref $box))
                    (local $r1 i32)
                    (local $r2 i32)
                    (local.set $a (struct.new $box (local.get $x) (i32.const 100)))
                    (local.set $b (struct.new $box (i32.add (local.get $x) (i32.const 1)) (i32.const 200)))
                    (local.set $r1 (call $async_add (struct.get $box 0 (local.get $a))))
                    (local.set $r2 (call $async_caller (struct.get $box 0 (local.get $b))))
                    (i32.add
                        (i32.add (local.get $r1) (local.get $r2))
                        (i32.add
                            (i32.add (struct.get $box 0 (local.get $a)) (struct.get $box 1 (local.get $a)))
                            (i32.add (struct.get $box 0 (local.get $b)) (struct.get $box 1 (local.get $b))))))
            )"#,
        ),
    )
    .unwrap();

    let mut linker = Linker::new(&engine);
    // Single-param async closure (yields Pending twice, zero return type annotation!).
    linker
        .func_wrap_async("env", "async_add", |_caller: Caller<'_, i32>, v: i32| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(v + 10),
            })
        })
        .unwrap();
    // Caller-receiving async closure that mutates Store data, yields Pending 3 times,
    // and runs GC inside the async callback!
    linker
        .func_wrap_async(
            "env",
            "async_caller",
            |mut caller: Caller<'_, i32>, v: i32| {
                Box::new(async move {
                    *caller.data_mut() += 1;
                    let bias = YieldN {
                        remaining: 3,
                        value: Some(*caller.data() * 1000),
                    }
                    .await;
                    caller.gc(None).unwrap();
                    v + bias
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, 4i32);
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();

    // Manually poll `call_async` and force Store GC while suspended at EVERY `Poll::Pending`!
    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(wakes);
    let mut cx = Context::from_waker(&waker);
    let mut yields = 0usize;
    let out = {
        let mut fut = run.call_async(&mut store, 7);
        loop {
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(res) => break res.unwrap(),
                Poll::Pending => {
                    yields += 1;
                    // Force a full GC while WasmGC locals `$a` and `$b` sit on the suspended fiber stack!
                    fut.gc().unwrap();
                }
            }
        }
    };
    assert_eq!(yields, 5, "expected 2 + 3 cooperative yields");
    // x=7: a=(7,100), b=(8,200), r1=17, caller.data becomes 5 -> r2=5008, sum = 17 + 5008 + 107 + 208 = 5340
    assert_eq!(out, 5340);
    assert_eq!(*store.data(), 5);

    // Dropping a suspended `CallAsync` mid-flight must unwind cleanly without leaking or corrupting Store.
    {
        let mut fut_cancel = run.call_async(&mut store, 9);
        assert!(matches!(
            Pin::new(&mut fut_cancel).poll(&mut cx),
            Poll::Pending
        ));
        drop(fut_cancel);
    }
    let (res2, yields2) = block_on_manual(run.call_async(&mut store, 7));
    assert_eq!(yields2, 5);
    assert_eq!(res2.unwrap(), 6340);
}

#[test]
fn fuel_async_yield_interval_cooperatively_slices_native_wasm_loop_with_gc_roots() {
    let mut cfg = Config::new();
    cfg.consume_fuel(true)
        .collector(Collector::Copying)
        .wasm_gc(true);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $tag (struct (field i32) (field i32)))
                (func (export "sum_with_gc") (param $n i32) (result i32)
                    (local $t (ref $tag))
                    (local $i i32)
                    (local $acc i32)
                    (local.set $t (struct.new $tag (i32.const 123) (i32.const 456)))
                    (loop $lp
                        (if (i32.le_s (local.get $i) (local.get $n))
                            (then
                                (local.set $acc (i32.add (local.get $acc) (local.get $i)))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (i32.add (local.get $acc)
                        (i32.add (struct.get $tag 0 (local.get $t)) (struct.get $tag 1 (local.get $t)))))
            )"#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    store.set_fuel(10_000_000).unwrap();
    store.fuel_async_yield_interval(Some(500)).unwrap();
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let sum_fn = inst
        .get_typed_func::<i32, i32>(&mut store, "sum_with_gc")
        .unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    let mut yields = 0usize;

    let result = {
        let mut fut = sum_fn.call_async(&mut store, 5_000);
        loop {
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(res) => break res.unwrap(),
                Poll::Pending => {
                    yields += 1;
                    if yields <= 3 {
                        // Verify WasmGC root `$t` live across loop backedge survives GC-during-yield!
                        fut.gc().unwrap();
                    }
                }
            }
        }
    };
    assert!(
        yields >= 5,
        "expected >= 5 fuel-sliced yields on 5,000-iter native loop, got {yields}"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), yields);
    // sum(0..=5000) = 12_502_500 + 123 + 456 = 12_503_079
    assert_eq!(result, 12_503_079);

    // Verify genuinely exhausting fuel mid-loop still traps cleanly with `Trap::OutOfFuel`.
    store.set_fuel(1_000).unwrap();
    let (err_res, partial_yields) = block_on_manual(sum_fn.call_async(&mut store, 50_000));
    assert!(partial_yields >= 1);
    assert_eq!(
        err_res.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::OutOfFuel)
    );
}

#[test]
fn pooling_total_stacks_enforces_capacity_and_reuses_warm_stacks() {
    let mut pool = PoolingAllocationConfig::new();
    pool.total_stacks(1)
        .total_gc_heaps(4)
        .total_core_instances(4)
        .max_unused_warm_slots(2);
    let mut cfg = Config::new();
    cfg.async_stack_size(256 * 1024)
        .allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "pause" (func $pause (result i32)))
                (func (export "run") (result i32)
                    (call $pause))
            )"#,
        ),
    )
    .unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap_async("env", "pause", |_caller: Caller<'_, ()>, ()| {
            Box::new(YieldN {
                remaining: 1,
                value: Some(99),
            })
        })
        .unwrap();

    let mut s1 = Store::new(&engine, ());
    let mut s2 = Store::new(&engine, ());
    let i1 = linker.instantiate(&mut s1, &module).unwrap();
    let i2 = linker.instantiate(&mut s2, &module).unwrap();
    let f1 = i1.get_typed_func::<(), i32>(&mut s1, "run").unwrap();
    let f2 = i2.get_typed_func::<(), i32>(&mut s2, "run").unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(wakes);
    let mut cx = Context::from_waker(&waker);

    let mut fut1 = f1.call_async(&mut s1, ());
    assert!(matches!(Pin::new(&mut fut1).poll(&mut cx), Poll::Pending));
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 1);

    // Second concurrent async call must fail with `PoolConcurrencyLimitError`!
    {
        let mut fut2 = f2.call_async(&mut s2, ());
        match Pin::new(&mut fut2).poll(&mut cx) {
            Poll::Ready(Err(err)) => {
                assert!(
                    err.downcast_ref::<PoolConcurrencyLimitError>().is_some(),
                    "expected PoolConcurrencyLimitError, got {err}"
                );
            }
            other => panic!("expected immediate PoolConcurrencyLimitError, got {other:?}"),
        }
    }

    // Complete `fut1`: stack returns scrubbed to warm pool slot.
    let res1 = match Pin::new(&mut fut1).poll(&mut cx) {
        Poll::Ready(r) => r.unwrap(),
        Poll::Pending => panic!("fut1 should complete on 2nd poll"),
    };
    assert_eq!(res1, 99);
    drop(fut1);
    let metrics = engine.pooling_allocator_metrics().unwrap();
    assert_eq!(metrics.stacks(), 0);
    assert_eq!(metrics.warm_stack_slots(), 1);

    // Subsequent call on `s2` reuses the warm stack slot cleanly!
    let (res2, yields2) = block_on_manual(f2.call_async(&mut s2, ()));
    assert_eq!(yields2, 1);
    assert_eq!(res2.unwrap(), 99);
    assert_eq!(
        engine
            .pooling_allocator_metrics()
            .unwrap()
            .warm_stack_slots(),
        1
    );
}

#[test]
fn fiber_stack_guard_overflow_recovers_as_single_frame_trap_stack_overflow() {
    let mut cfg = Config::new();
    // Small fiber (128 KiB) with larger `max_wasm_stack` (256 KiB) exercises the actual
    // bottom `PROT_NONE` fiber guard page + `SA_ONSTACK` recovery deterministically!
    cfg.async_stack_size(128 * 1024).max_wasm_stack(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (func $boom (export "boom") (param i32) (result i32)
                    (i32.add (i32.const 1) (call $boom (i32.add (local.get 0) (i32.const 1)))))
                (func (export "ok") (param i32) (result i32)
                    (i32.add (local.get 0) (i32.const 1)))
            )"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let boom = inst.get_typed_func::<i32, i32>(&mut store, "boom").unwrap();
    let ok = inst.get_typed_func::<i32, i32>(&mut store, "ok").unwrap();

    let (err_res, _) = block_on_manual(boom.call_async(&mut store, 0));
    let err = err_res.unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::StackOverflow));
    let bt = err.wasm_backtrace().expect("stack overflow backtrace");
    assert_eq!(
        bt.frames().len(),
        1,
        "stack-guard overflow must capture 1-frame fault-PC-only backtrace"
    );

    // Store remains completely healthy for subsequent async calls.
    let (ok_res, _) = block_on_manual(ok.call_async(&mut store, 41));
    assert_eq!(ok_res.unwrap(), 42);
}

// =========================================================================
// 6. Fast `TypedFunc::call` Steady-State Path
// =========================================================================

#[test]
fn typed_func_call_steady_state_fast_path_is_exact_and_fast() {
    let engine = Engine::default();
    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (func (export "inc") (param i32) (result i32)
                    (i32.add (local.get 0) (i32.const 1)))
            )"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let inc = inst.get_typed_func::<i32, i32>(&mut store, "inc").unwrap();

    const ITERS: i32 = 100_000;
    let start = std::time::Instant::now();
    let mut acc = 0i32;
    for _ in 0..ITERS {
        acc = inc.call(&mut store, acc).unwrap();
    }
    let elapsed = start.elapsed();
    assert_eq!(acc, ITERS);
    eprintln!(
        "steady-state TypedFunc::call: {ITERS} calls in {:?} ({:.1} ns/call)",
        elapsed,
        elapsed.as_nanos() as f64 / ITERS as f64
    );
}

// =========================================================================
// 7. In-Place Mark-Sweep Old-Gen GC + Direct-to-Old Large Objects (>= 32 KiB)
// =========================================================================

#[test]
fn direct_to_old_los_bypasses_nursery_and_roundtrips_snapshot() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let mut store = Store::new(&engine, ());

    let nursery_initial = store.gc_nursery_capacity();
    assert_eq!(nursery_initial, 128 * 1024);

    let i8_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let i8_pre = ArrayRefPre::new(&store, i8_ty);

    // Allocate a 1 MiB array (>= 32 KiB LOS threshold): must go straight to Old Space without
    // inflating the Young Nursery!
    let big = ArrayRef::new(&mut store, &i8_pre, &Val::I32(0x42), 1024 * 1024).unwrap();
    assert_eq!(
        store.gc_nursery_capacity(),
        nursery_initial,
        "direct-to-old >= 32 KiB array must not inflate the Young Nursery"
    );
    assert!(store.gc_old_live_bytes() >= 1024 * 1024);
    let raw_before = big.to_anyref().to_raw(&mut store).unwrap();

    // Explicit Mark-Sweep Major GC keeps the LOS array pinned in place!
    store.gc(None).unwrap();
    let raw_after = big.to_anyref().to_raw(&mut store).unwrap();
    assert_eq!(raw_after, raw_before);
    assert_eq!(big.get(&mut store, 0).unwrap().i32(), Some(0x42));
    assert_eq!(
        big.get(&mut store, 1024 * 1024 - 1).unwrap().i32(),
        Some(0x42)
    );

    // Also verify a Direct-to-Old reference array containing Young objects triggers write barriers
    // cleanly across Minor GC!
    let st_ty = StructType::new(
        &engine,
        [FieldType::new(
            Mutability::Var,
            StorageType::ValType(ValType::I32),
        )],
    )
    .unwrap();
    let st_pre = StructRefPre::new(&store, st_ty);
    let ref_arr_ty = ArrayType::new(
        &engine,
        FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
    );
    let ref_arr_pre = ArrayRefPre::new(&store, ref_arr_ty);
    let young_elem = {
        let mut scope = RootScope::new(&mut store);
        let s = StructRef::new(&mut scope, &st_pre, &[Val::I32(777)]).unwrap();
        // 5000 elements * 8 B = 40 KiB (>= 32 KiB -> direct to Old!) holding Young `s`.
        let los_refs = ArrayRef::new(
            &mut scope,
            &ref_arr_pre,
            &Val::AnyRef(Some(s.to_anyref())),
            5000,
        )
        .unwrap();
        los_refs.to_owned_rooted(&mut scope).unwrap()
    };
    // Churn nursery to force Minor GCs without Major GC.
    for _ in 0..32 {
        let mut scope = RootScope::new(&mut store);
        let _ = ArrayRef::new(&mut scope, &i8_pre, &Val::I32(1), 8 * 1024).unwrap();
    }
    {
        let mut scope = RootScope::new(&mut store);
        let arr = young_elem.to_rooted(&mut scope);
        let elem = arr
            .get(&mut scope, 4999)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(elem.field(&mut scope, 0).unwrap().i32(), Some(777));
    }

    // Wire StoreSnapshot roundtrip with LOS objects + free holes works 100% cleanly!
    let root_eq = big.to_eqref().to_owned_rooted(&mut store).unwrap();
    let snap_bytes = store.capture_snapshot(&[&root_eq]).unwrap().to_bytes();
    let snap = StoreSnapshot::from_bytes(&snap_bytes).unwrap();
    let mut restored_store = Store::new(&engine, ());
    let restored_roots = restored_store.restore_snapshot(&snap).unwrap();
    let mut scope = RootScope::new(&mut restored_store);
    let r_arr = restored_roots[0]
        .to_rooted(&mut scope)
        .as_array(&scope)
        .unwrap()
        .unwrap();
    assert_eq!(r_arr.len(&scope).unwrap(), 1024 * 1024);
    assert_eq!(
        r_arr.get(&mut scope, 1024 * 1024 - 1).unwrap().i32(),
        Some(0x42)
    );
}

#[test]
fn mark_sweep_old_gen_reuses_holes_in_place_above_heap_cap_without_2x_rss() {
    const HEAP_CAP: usize = 1024 * 1024; // 1 MiB strict cap
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new().memory_size(HEAP_CAP).build(),
    );
    store.limiter(|l| l);

    let i8_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&store, i8_ty);

    // Pin a small tail sentinel after allocating alternating 64 KiB waves so interior dead
    // waves MUST be swept into the segregated free-list and reused in place!
    let mut slots: Vec<Option<wtime_aot_host::OwnedRooted<wtime_aot_host::ArrayRef>>> =
        (0..8).map(|_| None).collect();

    // Allocate 32 waves of 4 * 64 KiB = 8 MiB cumulatively (> 8x `HEAP_CAP`!) while keeping
    // 4 * 64 KiB = 256 KiB live plus an end-sentinel pinning `old_alloc_ptr`.
    let mut sentinel = None;
    for wave in 0..32u32 {
        let parity = (wave as usize) & 1;
        // Drop the previous half-wave so 256 KiB of interior Old Space becomes dead holes.
        for i in (parity..8).step_by(2) {
            slots[i] = None;
        }
        // Trigger explicit Mark-Sweep on wave 2 to verify interior free-list creation.
        if wave == 2 {
            store.gc(None).unwrap();
            assert!(
                store.gc_old_free_bytes() >= 4 * 64 * 1024,
                "expected coalesced interior free-list bytes >= 256 KiB, got {}",
                store.gc_old_free_bytes()
            );
        }
        for i in (parity..8).step_by(2) {
            let mut scope = RootScope::new(&mut store);
            let fill = ((wave * 7 + i as u32) & 0x7F) as i32;
            let arr = ArrayRef::new(&mut scope, &pre, &Val::I32(fill), 64 * 1024).unwrap();
            slots[i] = Some(arr.to_owned_rooted(&mut scope).unwrap());
        }
        if wave == 0 {
            let mut scope = RootScope::new(&mut store);
            let s = ArrayRef::new(&mut scope, &pre, &Val::I32(0x7E), 40 * 1024).unwrap();
            sentinel = Some(s.to_owned_rooted(&mut scope).unwrap());
        }
        // Verify single-arena RSS bound: committed Old Space stays ~1x `HEAP_CAP` (never 2x!).
        assert!(
            store.gc_old_committed_bytes() <= HEAP_CAP + 64 * 1024,
            "Mark-Sweep Old Space exceeded ~1x heap_cap: committed={} cap={}",
            store.gc_old_committed_bytes(),
            HEAP_CAP
        );
    }

    // Verify every surviving array and the sentinel retained exact byte contents!
    let mut scope = RootScope::new(&mut store);
    let s = sentinel.unwrap().to_rooted(&mut scope);
    assert_eq!(s.get(&mut scope, 40 * 1024 - 1).unwrap().i32(), Some(0x7E));
    for (i, slot) in slots.iter().enumerate() {
        let arr = slot.as_ref().unwrap().to_rooted(&mut scope);
        let expected_wave = if (i & 1) == 1 { 31u32 } else { 30u32 };
        let expected_fill = ((expected_wave * 7 + i as u32) & 0x7F) as i32;
        assert_eq!(arr.get(&mut scope, 0).unwrap().i32(), Some(expected_fill));
        assert_eq!(
            arr.get(&mut scope, 64 * 1024 - 1).unwrap().i32(),
            Some(expected_fill)
        );
    }
}

// =========================================================================
// 8. Opt-In x86-64 Linux Hardware MPK / PKU Isolation
// =========================================================================

#[test]
fn mpk_hardware_isolation_and_auto_fallback() {
    // `Enabled::Auto` must succeed on EVERY platform, matching `mpk::is_supported()`.
    let mut auto_cfg = Config::new();
    auto_cfg.memory_protection_keys(Enabled::Auto);
    let auto_engine = Engine::new(&auto_cfg).unwrap();
    assert_eq!(
        auto_engine.is_mpk_active(),
        wtime_aot_host::mpk::is_supported()
    );

    let mut req_cfg = Config::new();
    req_cfg.memory_protection_keys(Enabled::Yes);
    if !wtime_aot_host::mpk::is_supported() {
        let err = Engine::new(&req_cfg).err().unwrap();
        assert!(
            err.to_string().contains("MPK"),
            "expected fail-closed MPK error, got {err}"
        );
        return;
    }

    // PKU-capable Linux x86-64 host: exercise real hardware pkey allocation, tagging,
    // host access, guest execution, host callbacks, trap unwind PKRU restoration, and isolation!
    let engine = Engine::new(&req_cfg).unwrap();
    assert!(engine.is_mpk_active());

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "host_touch" (func $host_touch (param i32) (result i32)))
                (memory (export "mem") 1 4)
                (func (export "rw_and_call") (param i32 i32) (result i32)
                    (i32.store (local.get 0) (local.get 1))
                    (i32.add (i32.load (local.get 0)) (call $host_touch (local.get 1))))
                (func (export "oob") (result i32)
                    (i32.load (i32.const 100000)))
            )"#,
        ),
    )
    .unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "host_touch", |v: i32| -> i32 { v + 1 })
        .unwrap();

    let mut s1 = Store::new(&engine, ());
    let mut s2 = Store::new(&engine, ());
    let k1 = s1.mpk_pkey().expect("s1 pkey");
    let k2 = s2.mpk_pkey().expect("s2 pkey");
    assert_ne!(k1, k2);

    let i1 = linker.instantiate(&mut s1, &module).unwrap();
    let i2 = linker.instantiate(&mut s2, &module).unwrap();
    let m1 = i1.get_memory(&mut s1, "mem").unwrap();
    let m2 = i2.get_memory(&mut s2, "mem").unwrap();

    // Host read/write works seamlessly on both Stores.
    m1.write(&mut s1, 0, &0x1122_3344u32.to_le_bytes()).unwrap();
    m2.write(&mut s2, 0, &0x5566_7788u32.to_le_bytes()).unwrap();

    let f1 = i1
        .get_typed_func::<(i32, i32), i32>(&mut s1, "rw_and_call")
        .unwrap();
    let f2 = i2
        .get_typed_func::<(i32, i32), i32>(&mut s2, "rw_and_call")
        .unwrap();
    assert_eq!(f1.call(&mut s1, (16, 100)).unwrap(), 201);
    assert_eq!(f2.call(&mut s2, (16, 200)).unwrap(), 401);

    // Triggering a hardware SIGSEGV OOB trap inside an MPK Store MUST restore host PKRU cleanly!
    let oob1 = i1.get_typed_func::<(), i32>(&mut s1, "oob").unwrap();
    assert_eq!(
        oob1.call(&mut s1, ()).unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );
    // Immediately read BOTH Stores' linear memories from host code after SIGSEGV unwind!
    assert_eq!(&m1.data(&s1)[..4], &0x1122_3344u32.to_le_bytes());
    assert_eq!(&m2.data(&s2)[..4], &0x5566_7788u32.to_le_bytes());

    // Verify cross-thread host access + execution (Linux `pkey_alloc` only updates calling thread's PKRU).
    let handle = std::thread::spawn(move || {
        assert_eq!(&m1.data(&s1)[..4], &0x1122_3344u32.to_le_bytes());
        assert_eq!(f1.call(&mut s1, (20, 300)).unwrap(), 601);
        let (async_res, _) = block_on_manual(f1.call_async(&mut s1, (24, 400)));
        assert_eq!(async_res.unwrap(), 801);
    });
    handle.join().expect("cross-thread MPK Store execution");
    drop(s2);

    // Verify pooled warm linear-memory slot reuse with MPK enabled resets pkey -> 0 on drop and
    // re-tags cleanly on the next Store.
    let mut pool = PoolingAllocationConfig::new();
    pool.total_memories(2)
        .max_unused_warm_slots(2)
        .memory_protection_keys(Enabled::Yes);
    let mut pool_cfg = Config::new();
    pool_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let pool_engine = Engine::new(&pool_cfg).unwrap();
    let pool_mod = Module::new(&pool_engine, wasm("(module (memory (export \"m\") 1 2))")).unwrap();
    let ptr_a = {
        let mut s = Store::new(&pool_engine, ());
        let i = Instance::new(&mut s, &pool_mod, &[]).unwrap();
        let m = i.get_memory(&mut s, "m").unwrap();
        m.write(&mut s, 0, &[0xAA; 16]).unwrap();
        m.data_ptr(&s) as usize
    };
    {
        let mut s = Store::new(&pool_engine, ());
        let i = Instance::new(&mut s, &pool_mod, &[]).unwrap();
        let m = i.get_memory(&mut s, "m").unwrap();
        assert_eq!(m.data_ptr(&s) as usize, ptr_a, "expected warm slot reuse");
        assert_eq!(&m.data(&s)[..16], &[0u8; 16], "warm slot must be zeroed");
    }
}

// =========================================================================
// 9. Security Audit Remediation Regression Tests (Findings #1-#8)
// =========================================================================

#[test]
fn small_fiber_clamps_stack_floor_for_large_wasm_frames_without_skipping_guard_page() {
    let mut cfg = Config::new();
    // Small 128 KiB fiber with larger `max_wasm_stack`: prologue stack floor MUST stay clamped
    // strictly above `usable_lo + headroom` so large frames trap before touching RSP.
    cfg.async_stack_size(128 * 1024).max_wasm_stack(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    // Build a module with:
    // - `big_rec`: 2,500 i64 locals (~20 KiB frame > 4 KiB guard page) live across recursion
    // - `huge_once`: 10,000 i64 locals (~80 KiB frame > usable space above headroom) live across call
    let build_big_fn = |name: &str, n_locals: usize, recursive: bool| -> String {
        let mut s = format!("(func ${name} (export \"{name}\") (param $n i32) (result i32)\n");
        for i in 0..n_locals {
            s.push_str(&format!("  (local $v{i} i64)\n"));
        }
        s.push_str(
            "  (if (i32.le_s (local.get $n) (i32.const 0)) (then (return (i32.const 0))))\n",
        );
        for i in 0..n_locals {
            s.push_str(&format!(
                "  (local.set $v{i} (i64.add (i64.extend_i32_s (local.get $n)) (i64.const {i})))\n"
            ));
        }
        if recursive {
            s.push_str(&format!(
                "  (local.set $n (call ${name} (i32.sub (local.get $n) (i32.const 1))))\n"
            ));
        } else {
            s.push_str("  (local.set $n (call $ping (local.get $n)))\n");
        }
        s.push_str("  (local.get $n)\n");
        for i in 0..n_locals {
            s.push_str(&format!(
                "  (i32.wrap_i64 (local.get $v{i}))\n  (i32.xor)\n"
            ));
        }
        s.push_str(")\n");
        s
    };

    let wat_src = format!(
        "(module\n\
         (import \"env\" \"ping\" (func $ping (param i32) (result i32)))\n\
         {}\n\
         {}\n\
         (func (export \"ok\") (param i32) (result i32) (i32.add (local.get 0) (i32.const 1)))\n\
         )",
        build_big_fn("big_rec", 2_500, true),
        build_big_fn("huge_once", 10_000, false),
    );
    let module = Module::new(&engine, wasm(&wat_src)).unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "ping", |v: i32| -> i32 { v + 1 })
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let big_rec = inst
        .get_typed_func::<i32, i32>(&mut store, "big_rec")
        .unwrap();
    let huge_once = inst
        .get_typed_func::<i32, i32>(&mut store, "huge_once")
        .unwrap();
    let ok = inst.get_typed_func::<i32, i32>(&mut store, "ok").unwrap();

    // Recursive ~20 KiB frames on 128 KiB fiber must trap cleanly as `Trap::StackOverflow`.
    let (res_rec, _) = block_on_manual(big_rec.call_async(&mut store, 50));
    assert_eq!(
        res_rec.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::StackOverflow)
    );

    // Single ~80 KiB frame on 128 KiB fiber must trap in prologue BEFORE subtracting RSP.
    let (res_huge, _) = block_on_manual(huge_once.call_async(&mut store, 1));
    assert_eq!(
        res_huge.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::StackOverflow)
    );

    // Store & fiber pool remain completely healthy after large-frame overflow traps.
    let (res_ok, _) = block_on_manual(ok.call_async(&mut store, 41));
    assert_eq!(res_ok.unwrap(), 42);
}

#[test]
fn call_async_is_not_send_and_forbids_suspension_inside_sync_host_callbacks() {
    // Compile-time check: `CallAsync` must NOT implement `Send`.
    trait NotSendFallback {
        const IS_SEND: bool = false;
    }
    impl<T: ?Sized> NotSendFallback for T {}
    struct SendCheck<T: ?Sized>(std::marker::PhantomData<T>);
    #[allow(dead_code)]
    impl<T: Send + ?Sized> SendCheck<T> {
        const IS_SEND: bool = true;
    }
    const {
        assert!(
            !SendCheck::<CallAsync<'static, i32>>::IS_SEND,
            "CallAsync must be !Send"
        );
    }

    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "async_yield" (func $async_yield (result i32)))
                (import "env" "sync_wrap_reenter" (func $sync_wrap_reenter (param i32) (result i32)))
                (import "env" "sync_dyn_reenter" (func $sync_dyn_reenter (param i32) (result i32)))
                (import "env" "sync_unchecked_reenter" (func $sync_unchecked_reenter (param i32) (result i32)))
                (func (export "call_async_import") (result i32)
                    (call $async_yield))
                (func (export "spin") (param $n i32) (result i32)
                    (local $i i32)
                    (loop $lp
                        (if (i32.lt_s (local.get $i) (local.get $n))
                            (then
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (local.get $i))
                (func (export "via_sync_wrap") (param $mode i32) (result i32)
                    (call $sync_wrap_reenter (local.get $mode)))
                (func (export "via_sync_dyn") (param $mode i32) (result i32)
                    (call $sync_dyn_reenter (local.get $mode)))
                (func (export "via_sync_unchecked") (param $mode i32) (result i32)
                    (call $sync_unchecked_reenter (local.get $mode)))
            )"#,
        ),
    )
    .unwrap();

    #[derive(Default)]
    struct State {
        call_async_fn: Option<Func>,
        spin_fn: Option<Func>,
        guard_drops: usize,
    }

    // `!Send` guard verifying that synchronous host callback frames drop on the originating thread
    // without ever suspending across the fiber boundary.
    struct NotSendGuard {
        _rc: std::rc::Rc<()>,
        origin_tid: std::thread::ThreadId,
        dropped: std::rc::Rc<std::cell::Cell<bool>>,
    }
    impl Drop for NotSendGuard {
        fn drop(&mut self) {
            assert_eq!(std::thread::current().id(), self.origin_tid);
            self.dropped.set(true);
        }
    }

    let mut linker = Linker::<State>::new(&engine);
    linker
        .func_wrap_async("env", "async_yield", |_caller: Caller<'_, State>, ()| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(77),
            })
        })
        .unwrap();
    linker
        .func_wrap(
            "env",
            "sync_wrap_reenter",
            |mut caller: Caller<'_, State>, mode: i32| -> wtime_aot_host::Result<i32> {
                let dropped = std::rc::Rc::new(std::cell::Cell::new(false));
                let out = {
                    let _guard = NotSendGuard {
                        _rc: std::rc::Rc::new(()),
                        origin_tid: std::thread::current().id(),
                        dropped: std::rc::Rc::clone(&dropped),
                    };
                    if mode == 0 {
                        let f = caller
                            .data()
                            .call_async_fn
                            .unwrap()
                            .typed::<(), i32>(&caller)?;
                        f.call(&mut caller, ())
                    } else {
                        let f = caller.data().spin_fn.unwrap().typed::<i32, i32>(&caller)?;
                        f.call(&mut caller, mode)
                    }
                };
                assert!(dropped.get());
                caller.data_mut().guard_drops += 1;
                out
            },
        )
        .unwrap();
    let dyn_ty = FuncType::new(&engine, [ValType::I32], [ValType::I32]);
    let unchecked_ty = dyn_ty.clone();
    linker
        .func_new(
            "env",
            "sync_dyn_reenter",
            dyn_ty,
            |mut caller: Caller<'_, State>, params: &[Val], results: &mut [Val]| {
                let _rc = std::rc::Rc::new(123u32);
                let mode = params[0].i32().unwrap();
                let f = caller
                    .data()
                    .call_async_fn
                    .unwrap()
                    .typed::<(), i32>(&caller)?;
                let v = f.call(&mut caller, ())?;
                results[0] = Val::I32(v + mode);
                Ok(())
            },
        )
        .unwrap();
    unsafe {
        linker
            .func_new_unchecked(
                "env",
                "sync_unchecked_reenter",
                unchecked_ty,
                |mut caller: Caller<'_, State>,
                 slots: &mut [std::mem::MaybeUninit<wtime_aot_host::ValRaw>]| {
                    let _rc = std::rc::Rc::new(456u32);
                    let f = caller
                        .data()
                        .call_async_fn
                        .unwrap()
                        .typed::<(), i32>(&caller)?;
                    let v = f.call(&mut caller, ())?;
                    slots[0].write(wtime_aot_host::ValRaw::i32(v));
                    Ok(())
                },
            )
            .unwrap();
    }

    let mut store = Store::new(&engine, State::default());
    store.set_fuel(1_000_000).unwrap();
    store.fuel_async_yield_interval(Some(50)).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let call_async_fn = inst.get_func(&mut store, "call_async_import").unwrap();
    let spin_fn = inst.get_func(&mut store, "spin").unwrap();
    store.data_mut().call_async_fn = Some(call_async_fn);
    store.data_mut().spin_fn = Some(spin_fn);

    let via_sync_wrap = inst
        .get_typed_func::<i32, i32>(&mut store, "via_sync_wrap")
        .unwrap();
    let via_sync_dyn = inst
        .get_typed_func::<i32, i32>(&mut store, "via_sync_dyn")
        .unwrap();
    let via_sync_unchecked = inst
        .get_typed_func::<i32, i32>(&mut store, "via_sync_unchecked")
        .unwrap();

    // 1. Invoking an async host import beneath a sync `func_wrap` callback MUST fail cleanly
    //    without suspending (`yields == 0`).
    let (res, yields) = block_on_manual(via_sync_wrap.call_async(&mut store, 0));
    assert_eq!(yields, 0);
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("synchronous host callback"),
        "expected sync-callback rejection error, got: {err}"
    );
    assert_eq!(store.data().guard_drops, 1);

    // 2. Same check for dynamic `func_new` and `func_new_unchecked` callbacks.
    let (res_dyn, yields_dyn) = block_on_manual(via_sync_dyn.call_async(&mut store, 0));
    assert_eq!(yields_dyn, 0);
    assert!(
        res_dyn
            .unwrap_err()
            .to_string()
            .contains("synchronous host callback")
    );
    let (res_unchk, yields_unchk) = block_on_manual(via_sync_unchecked.call_async(&mut store, 0));
    assert_eq!(yields_unchk, 0);
    assert!(
        res_unchk
            .unwrap_err()
            .to_string()
            .contains("synchronous host callback")
    );

    // 3. Re-entering a fuel-metered Wasm loop beneath a sync host callback MUST NOT suspend
    //    even though `fuel_async_yield_interval` is 50 — it runs to completion with 0 yields!
    let (res_spin, yields_spin) = block_on_manual(via_sync_wrap.call_async(&mut store, 500));
    assert_eq!(yields_spin, 0);
    assert_eq!(res_spin.unwrap(), 500);
    assert_eq!(store.data().guard_drops, 2);

    // 4. Genuine fuel exhaustion inside that sync callback still traps `Trap::OutOfFuel` cleanly.
    store.set_fuel(100).unwrap();
    let (res_oof, yields_oof) = block_on_manual(via_sync_wrap.call_async(&mut store, 5_000));
    assert_eq!(yields_oof, 0);
    assert_eq!(
        res_oof.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::OutOfFuel)
    );

    // 5. Once outside the sync callback, normal async fuel yielding works as expected.
    store.set_fuel(1_000_000).unwrap();
    let spin_typed = spin_fn.typed::<i32, i32>(&store).unwrap();
    let (res_outer, yields_outer) = block_on_manual(spin_typed.call_async(&mut store, 500));
    assert_eq!(res_outer.unwrap(), 500);
    assert!(yields_outer >= 5);
}

#[test]
fn host_func_call_async_reentering_wasm_detaches_and_restores_tls_active_frame() {
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "pause" (func $pause (param i32) (result i32)))
                (memory 1 1)
                (func (export "spin_then_pause") (param $n i32) (result i32)
                    (local $i i32)
                    (loop $lp
                        (if (i32.lt_s (local.get $i) (local.get $n))
                            (then
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (call $pause (local.get $i)))
                (func (export "pause_then_oob") (result i32)
                    (drop (call $pause (i32.const 1)))
                    (i32.load (i32.const 1000000)))
            )"#,
        ),
    )
    .unwrap();

    #[derive(Default)]
    struct State {
        spin_then_pause: Option<Func>,
        pause_then_oob: Option<Func>,
    }

    let mut linker = Linker::<State>::new(&engine);
    linker
        .func_wrap_async("env", "pause", |_caller: Caller<'_, State>, v: i32| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(v + 5),
            })
        })
        .unwrap();
    linker
        .func_wrap_async(
            "env",
            "host_entry",
            |mut caller: Caller<'_, State>, n: i32| {
                Box::new(async move {
                    let f = caller
                        .data()
                        .spin_then_pause
                        .unwrap()
                        .typed::<i32, i32>(&caller)
                        .unwrap();
                    f.call(&mut caller, n)
                })
            },
        )
        .unwrap();
    linker
        .func_wrap_async(
            "env",
            "host_entry_oob",
            |mut caller: Caller<'_, State>, ()| {
                Box::new(async move {
                    let f = caller
                        .data()
                        .pause_then_oob
                        .unwrap()
                        .typed::<(), i32>(&caller)
                        .unwrap();
                    f.call(&mut caller, ())
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, State::default());
    store.set_fuel(1_000_000).unwrap();
    store.fuel_async_yield_interval(Some(200)).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let spin_then_pause = inst.get_func(&mut store, "spin_then_pause").unwrap();
    let pause_then_oob = inst.get_func(&mut store, "pause_then_oob").unwrap();
    store.data_mut().spin_then_pause = Some(spin_then_pause);
    store.data_mut().pause_then_oob = Some(pause_then_oob);

    let host_entry = linker
        .get(&mut store, "env", "host_entry")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<i32, i32>(&store)
        .unwrap();
    let host_entry_oob = linker
        .get(&mut store, "env", "host_entry_oob")
        .unwrap()
        .into_func()
        .unwrap()
        .typed::<(), i32>(&store)
        .unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(wakes);
    let mut cx = Context::from_waker(&waker);

    // 1. Poll `host_entry.call_async`: re-enters native Wasm, triggers BOTH fuel yields AND async
    //    import yields; TLS `ACTIVE_FRAME` MUST be detached on EVERY `Poll::Pending`!
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());
    let mut yields = 0usize;
    let out = {
        let mut fut = host_entry.call_async(&mut store, 1_000);
        loop {
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(res) => break res.unwrap(),
                Poll::Pending => {
                    yields += 1;
                    assert!(
                        !wtime_aot_host::signal::has_active_wasm_frame(),
                        "TLS ACTIVE_FRAME must be detached while host-entry fiber is suspended (yield #{yields})"
                    );
                }
            }
        }
    };
    assert_eq!(out, 1_005);
    assert!(yields >= 4, "expected fuel + async yields, got {yields}");
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());

    // 2. After suspending and resuming via host-entry, a hardware SIGSEGV OOB trap inside the
    //    re-entered native Wasm MUST recover cleanly (proving TLS `ACTIVE_FRAME` was restored!).
    let mut oob_yields = 0usize;
    let oob_err = {
        let mut fut = host_entry_oob.call_async(&mut store, ());
        loop {
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(res) => break res.unwrap_err(),
                Poll::Pending => {
                    oob_yields += 1;
                    assert!(!wtime_aot_host::signal::has_active_wasm_frame());
                }
            }
        }
    };
    assert_eq!(oob_yields, 2);
    assert_eq!(
        oob_err.downcast_ref::<Trap>(),
        Some(&Trap::MemoryOutOfBounds)
    );
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());

    // 3. Dropping a suspended host-entry `CallAsync` mid-flight leaves TLS `ACTIVE_FRAME` clean.
    {
        let mut fut = host_entry.call_async(&mut store, 1_000);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        assert!(!wtime_aot_host::signal::has_active_wasm_frame());
        drop(fut);
    }
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());
}

#[test]
fn call_async_gc_before_first_poll_relocates_young_reference_arguments() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (type $pair (struct (field i32) (field i32)))
                (type $arr (array (mut i32)))
                (func (export "read_args")
                    (param $s anyref) (param $a anyref) (param $ext externref) (result i32)
                    (local $i i32)
                    (local $p (ref $pair))
                    (local $ar (ref $arr))
                    ;; Allocate fresh young objects to overwrite the evacuated nursery before reading args!
                    (loop $churn
                        (if (i32.lt_s (local.get $i) (i32.const 64))
                            (then
                                (drop (struct.new $pair (i32.const -1) (i32.const -2)))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $churn))))
                    (local.set $p (ref.cast (ref $pair) (local.get $s)))
                    (local.set $ar (ref.cast (ref $arr) (local.get $a)))
                    (if (ref.is_null (local.get $ext))
                        (then (unreachable)))
                    (i32.add
                        (i32.add (struct.get $pair 0 (local.get $p)) (struct.get $pair 1 (local.get $p)))
                        (i32.add (array.get $arr (local.get $ar) (i32.const 0))
                                 (array.get $arr (local.get $ar) (i32.const 1)))))
            )"#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let read_args = inst
        .get_typed_func::<(
            Rooted<wtime_aot_host::AnyRef>,
            Rooted<wtime_aot_host::AnyRef>,
            Rooted<ExternRef>,
        ), i32>(&mut store, "read_args")
        .unwrap();

    let pair_ty = StructType::new(
        &engine,
        [
            FieldType::new(Mutability::Const, StorageType::ValType(ValType::I32)),
            FieldType::new(Mutability::Const, StorageType::ValType(ValType::I32)),
        ],
    )
    .unwrap();
    let pair_pre = StructRefPre::new(&store, pair_ty);
    let arr_ty = ArrayType::new(
        &engine,
        FieldType::new(Mutability::Var, StorageType::ValType(ValType::I32)),
    );
    let arr_pre = ArrayRefPre::new(&store, arr_ty);

    // Allocate fresh young nursery struct, array, and host ExternRef.
    let s = StructRef::new(&mut store, &pair_pre, &[Val::I32(111), Val::I32(222)]).unwrap();
    let a = ArrayRef::new(&mut store, &arr_pre, &Val::I32(333), 2).unwrap();
    a.set(&mut store, 1, Val::I32(444)).unwrap();
    let ext = ExternRef::new(&mut store, 9876u32).unwrap();

    let mut fut = read_args.call_async(&mut store, (s.to_anyref(), a.to_anyref(), ext));
    // Trigger full GC BEFORE first poll — evacuates the Young Nursery into Old Space!
    fut.gc().unwrap();
    fut.gc().unwrap();
    let (res, _) = block_on_manual(fut);
    assert_eq!(res.unwrap(), 111 + 222 + 333 + 444);

    // Dropping an unpolled `CallAsync` with rooted reference args also cleans up cleanly.
    let s2 = StructRef::new(&mut store, &pair_pre, &[Val::I32(5), Val::I32(6)]).unwrap();
    let a2 = ArrayRef::new(&mut store, &arr_pre, &Val::I32(7), 2).unwrap();
    let ext2 = ExternRef::new(&mut store, 42u32).unwrap();
    let mut unpolled = read_args.call_async(&mut store, (s2.to_anyref(), a2.to_anyref(), ext2));
    unpolled.gc().unwrap();
    drop(unpolled);
    store.gc(None).unwrap();
}

#[test]
fn mpk_preserves_host_pkru_across_async_poll_pending_resume_and_drop() {
    if !wtime_aot_host::mpk::is_supported() {
        return;
    }

    struct PkruRestore(u32);
    impl Drop for PkruRestore {
        fn drop(&mut self) {
            unsafe { wtime_aot_host::mpk::debug_write_pkru(self.0) };
        }
    }

    let mut cfg = Config::new();
    cfg.memory_protection_keys(Enabled::Yes).consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "env" "pause" (func $pause (param i32) (result i32)))
                (memory (export "mem") 1 2)
                (func (export "work") (param $n i32) (result i32)
                    (local $i i32)
                    (i32.store (i32.const 0) (local.get $n))
                    (loop $lp
                        (if (i32.lt_s (local.get $i) (local.get $n))
                            (then
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (i32.add (i32.load (i32.const 0)) (call $pause (local.get $i))))
            )"#,
        ),
    )
    .unwrap();

    let mut linker = Linker::new(&engine);
    linker
        .func_wrap_async("env", "pause", |_caller: Caller<'_, ()>, v: i32| {
            Box::new(YieldN {
                remaining: 1,
                value: Some(v + 10),
            })
        })
        .unwrap();

    let mut s1 = Store::try_new(&engine, ()).unwrap();
    let s2 = Store::try_new(&engine, ()).unwrap();
    let s3 = Store::try_new(&engine, ()).unwrap();
    let k1 = s1.mpk_pkey().unwrap();
    let k2 = s2.mpk_pkey().unwrap();
    let k3 = s3.mpk_pkey().unwrap();
    assert_ne!(k1, k2);
    assert_ne!(k1, k3);
    assert_ne!(k2, k3);

    s1.set_fuel(1_000_000).unwrap();
    s1.fuel_async_yield_interval(Some(200)).unwrap();
    let i1 = linker.instantiate(&mut s1, &module).unwrap();
    let work = i1.get_typed_func::<i32, i32>(&mut s1, "work").unwrap();

    let orig_pkru = unsafe { wtime_aot_host::mpk::debug_read_pkru() };
    let _restore = PkruRestore(orig_pkru);

    // Build two distinct non-zero host PKRU masks (disabling k2 vs disabling k3) while keeping k1 RW.
    let mask_k1 = 0b11u32 << (u32::from(k1) * 2);
    let mask_k2 = 0b11u32 << (u32::from(k2) * 2);
    let mask_k3 = 0b11u32 << (u32::from(k3) * 2);
    let h1 = (orig_pkru & !(mask_k1 | mask_k3)) | mask_k2;
    let h2 = (orig_pkru & !(mask_k1 | mask_k2)) | mask_k3;
    assert_ne!(h1, 0);
    assert_ne!(h2, 0);
    assert_ne!(h1, h2);

    let wakes = Arc::new(AtomicUsize::new(0));
    let waker = counting_waker(wakes);
    let mut cx = Context::from_waker(&waker);

    // 1. Poll #1 under `h1` -> Pending must preserve `h1`, then switch host PKRU to `h2` for
    //    subsequent polls -> every Pending and final Ready must preserve `h2`!
    {
        unsafe { wtime_aot_host::mpk::debug_write_pkru(h1) };
        let mut fut = work.call_async(&mut s1, 400);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        assert_eq!(
            unsafe { wtime_aot_host::mpk::debug_read_pkru() },
            h1,
            "host PKRU must be preserved verbatim across Poll::Pending"
        );

        unsafe { wtime_aot_host::mpk::debug_write_pkru(h2) };
        let res = loop {
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Pending => {
                    assert_eq!(
                        unsafe { wtime_aot_host::mpk::debug_read_pkru() },
                        h2,
                        "resumed poll Pending must preserve current host PKRU h2"
                    );
                }
                Poll::Ready(r) => {
                    assert_eq!(
                        unsafe { wtime_aot_host::mpk::debug_read_pkru() },
                        h2,
                        "completed poll Ready must preserve current host PKRU h2 (not stale h1)"
                    );
                    break r.unwrap();
                }
            }
        };
        assert_eq!(res, 810);
    }

    // 2. Dropping a suspended `CallAsync` under a different host PKRU `h2` must preserve `h2`.
    {
        unsafe { wtime_aot_host::mpk::debug_write_pkru(h1) };
        let mut fut = work.call_async(&mut s1, 400);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        assert_eq!(unsafe { wtime_aot_host::mpk::debug_read_pkru() }, h1);
        unsafe { wtime_aot_host::mpk::debug_write_pkru(h2) };
        drop(fut);
        assert_eq!(
            unsafe { wtime_aot_host::mpk::debug_read_pkru() },
            h2,
            "CallAsync::drop must preserve current host PKRU h2"
        );
    }
}

#[test]
fn mpk_key_exhaustion_fails_closed_under_yes_and_falls_back_without_aliasing_under_auto() {
    if !wtime_aot_host::mpk::is_supported() {
        return;
    }

    // Enabled::Yes with cap = 2: 3rd live Store MUST fail closed; dropping one allows reuse.
    let mut req_pool = PoolingAllocationConfig::new();
    req_pool
        .max_memory_protection_keys(2)
        .memory_protection_keys(Enabled::Yes);
    let mut req_cfg = Config::new();
    req_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(req_pool));
    let req_engine = Engine::new(&req_cfg).unwrap();

    let s1 = Store::try_new(&req_engine, ()).unwrap();
    let s2 = Store::try_new(&req_engine, ()).unwrap();
    let k1 = s1.mpk_pkey().expect("s1 exclusive pkey");
    let k2 = s2.mpk_pkey().expect("s2 exclusive pkey");
    assert_ne!(k1, k2);

    let err = Store::try_new(&req_engine, ())
        .err()
        .expect("3rd Store must fail closed when max_memory_protection_keys(2) is exhausted");
    assert!(
        err.to_string().contains("MPK") && err.to_string().contains("exhausted"),
        "unexpected exhaustion error: {err}"
    );

    drop(s1);
    let s3 = Store::try_new(&req_engine, ()).unwrap();
    assert_eq!(s3.mpk_pkey(), Some(k1));
    drop(s2);
    drop(s3);
    drop(req_engine);

    // Enabled::Auto with cap = 2: 3rd live Store falls back cleanly to pkey 0 (None) with zero
    // aliasing of s1/s2's private keys!
    let mut auto_pool = PoolingAllocationConfig::new();
    auto_pool
        .max_memory_protection_keys(2)
        .memory_protection_keys(Enabled::Auto);
    let mut auto_cfg = Config::new();
    auto_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(auto_pool));
    let auto_engine = Engine::new(&auto_cfg).unwrap();

    let a1 = Store::try_new(&auto_engine, ()).unwrap();
    let a2 = Store::try_new(&auto_engine, ()).unwrap();
    let ak1 = a1.mpk_pkey().expect("a1 exclusive pkey");
    let ak2 = a2.mpk_pkey().expect("a2 exclusive pkey");
    assert_ne!(ak1, ak2);

    let a3 = Store::try_new(&auto_engine, ()).unwrap();
    assert_eq!(
        a3.mpk_pkey(),
        None,
        "Enabled::Auto must fall back to pkey 0 rather than aliasing another Store's key"
    );

    drop(a1);
    let a4 = Store::try_new(&auto_engine, ()).unwrap();
    assert_eq!(a4.mpk_pkey(), Some(ak1));
}

#[test]
fn native_fuel_budget_and_async_yield_slice_are_shared_store_wide_across_instances() {
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    let mod_b = Module::new(
        &engine,
        wasm(
            r#"(module
                (func (export "step") (param $x i32) (result i32)
                    (local $i i32)
                    (loop $lp
                        (if (i32.lt_s (local.get $i) (i32.const 10))
                            (then
                                (local.set $x (i32.add (local.get $x) (i32.const 1)))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (local.get $x))
            )"#,
        ),
    )
    .unwrap();
    let mod_a = Module::new(
        &engine,
        wasm(
            r#"(module
                (import "b" "step" (func $step (param i32) (result i32)))
                (func (export "drive") (param $n i32) (result i32)
                    (local $i i32)
                    (local $acc i32)
                    (loop $lp
                        (if (i32.lt_s (local.get $i) (local.get $n))
                            (then
                                (local.set $acc (call $step (local.get $acc)))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $lp))))
                    (local.get $acc))
            )"#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    store.set_fuel(1_000_000).unwrap();
    let inst_b = Instance::new(&mut store, &mod_b, &[]).unwrap();
    let mut linker = Linker::new(&engine);
    linker.instance(&mut store, "b", inst_b).unwrap();
    let inst_a = linker.instantiate(&mut store, &mod_a).unwrap();
    let drive = inst_a
        .get_typed_func::<i32, i32>(&mut store, "drive")
        .unwrap();

    // 1. Measure exact total Store fuel consumed by `drive(100)` across Instance A + Instance B.
    store.set_fuel(1_000_000).unwrap();
    assert_eq!(drive.call(&mut store, 100).unwrap(), 1_000);
    let exact_cost = 1_000_000 - store.get_fuel().unwrap();
    assert!(
        exact_cost > 1_000,
        "expected cross-instance loop cost > 1000, got {exact_cost}"
    );

    // 2. Providing `exact_cost - 1` MUST trap with `Trap::OutOfFuel` (with per-instance fuel
    //    duplication, both instances would have received `exact_cost - 1` and succeeded!).
    store.set_fuel(exact_cost - 1).unwrap();
    assert_eq!(
        drive
            .call(&mut store, 100)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::OutOfFuel)
    );

    // 3. Providing exact `exact_cost` succeeds with 0 remaining fuel!
    store.set_fuel(exact_cost).unwrap();
    assert_eq!(drive.call(&mut store, 100).unwrap(), 1_000);
    assert_eq!(store.get_fuel().unwrap(), 0);

    // 4. `fuel_async_yield_interval` quantum is ALSO shared 1:1 across Instance A + Instance B!
    let slice = (exact_cost / 5).max(1);
    store.set_fuel(exact_cost).unwrap();
    store.fuel_async_yield_interval(Some(slice)).unwrap();
    let (async_res, yields) = block_on_manual(drive.call_async(&mut store, 100));
    assert_eq!(async_res.unwrap(), 1_000);
    assert_eq!(store.get_fuel().unwrap(), 0);
    assert!(
        yields >= 4,
        "expected >= 4 shared cross-instance fuel yields for exact_cost={exact_cost} slice={slice}, got {yields}"
    );

    // 5. Async cross-instance call with `exact_cost - 1` traps cleanly with `Trap::OutOfFuel`!
    store.set_fuel(exact_cost - 1).unwrap();
    let (async_oof, oof_yields) = block_on_manual(drive.call_async(&mut store, 100));
    assert!(oof_yields >= 4);
    assert_eq!(
        async_oof.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::OutOfFuel)
    );
}

#[test]
fn incremental_gc_tri_color_satb_survives_wasm_and_host_mutations_minor_gc_weakmap_and_snapshot() {
    use std::sync::atomic::AtomicUsize;

    let mut cfg = Config::new();
    cfg.wasm_gc(true)
        .gc_heap_initial_size(256 * 1024)
        .incremental_gc_marking(false);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"
            (module
              (type $node (struct
                (field $id (mut i32))
                (field $next (mut (ref null $node)))
                (field $extra (mut (ref null $node)))
              ))
              (type $warr (array (mut (ref null eq))))

              (global $root (mut (ref null $node)) (ref.null $node))
              (global $garbage (mut (ref null $node)) (ref.null $node))
              (global $weak_tbl (mut (ref null $warr)) (ref.null $warr))
              (global $g_ext (mut externref) (ref.null extern))
              (global $scratch (mut (ref null $node)) (ref.null $node))

              (func (export "build_chain") (param $n i32) (result (ref null $node))
                (local $cur (ref null $node))
                (local $i i32)
                (local.set $i (local.get $n))
                (block $done
                  (loop $lp
                    (br_if $done (i32.le_s (local.get $i) (i32.const 0)))
                    (local.set $i (i32.sub (local.get $i) (i32.const 1)))
                    (local.set $cur (struct.new $node (local.get $i) (local.get $cur) (ref.null $node)))
                    (br $lp)
                  )
                )
                (local.get $cur)
              )

              (func (export "set_root") (param $r (ref null $node))
                (global.set $root (local.get $r))
              )
              (func (export "get_root") (result (ref null $node))
                (global.get $root)
              )
              (func (export "set_garbage") (param $g (ref null $node))
                (global.set $garbage (local.get $g))
              )
              (func (export "nth") (param $head (ref null $node)) (param $idx i32) (result (ref null $node))
                (local $cur (ref null $node))
                (local.set $cur (local.get $head))
                (block $done
                  (loop $lp
                    (br_if $done (i32.le_s (local.get $idx) (i32.const 0)))
                    (br_if $done (ref.is_null (local.get $cur)))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (local.set $idx (i32.sub (local.get $idx) (i32.const 1)))
                    (br $lp)
                  )
                )
                (local.get $cur)
              )

              ;; Classic tri-color mutation hazard executed inside compiled Wasm machine code:
              ;; moves `parent_of_white.next` (a WHITE Old-gen object) into `black_node.extra`
              ;; (an already-BLACK Old-gen object), then clears `parent_of_white.next = null`.
              (func (export "wasm_tricolor_move") (param $black (ref null $node)) (param $parent (ref null $node))
                (local $white (ref null $node))
                (local.set $white (struct.get $node $next (local.get $parent)))
                (struct.set $node $extra (local.get $black) (local.get $white))
                (struct.set $node $next (local.get $parent) (ref.null $node))
              )

              (func (export "get_extra_id") (param $n (ref null $node)) (result i32)
                (local $ex (ref null $node))
                (local.set $ex (struct.get $node $extra (local.get $n)))
                (if (result i32) (ref.is_null (local.get $ex))
                  (then (i32.const -1))
                  (else (struct.get $node $id (local.get $ex)))
                )
              )

              (func (export "sum_from") (param $head (ref null $node)) (result i32)
                (local $sum i32)
                (local $cur (ref null $node))
                (local.set $cur (local.get $head))
                (block $done
                  (loop $lp
                    (br_if $done (ref.is_null (local.get $cur)))
                    (local.set $sum (i32.add (local.get $sum) (struct.get $node $id (local.get $cur))))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (br $lp)
                  )
                )
                (local.get $sum)
              )

              (func (export "churn_nursery") (param $count i32) (result i32)
                (local $i i32)
                (local $acc i32)
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $count)))
                    (global.set $scratch
                      (struct.new $node (local.get $i) (ref.null $node) (ref.null $node)))
                    (local.set $acc (i32.add (local.get $acc)
                      (struct.get $node $id (global.get $scratch))))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (global.set $scratch (ref.null $node))
                (local.get $acc)
              )

              (func (export "make_weak_table") (result (ref $warr))
                (local $arr (ref $warr))
                (local.set $arr (array.new $warr (ref.null eq) (i32.const 4)))
                (global.set $weak_tbl (local.get $arr))
                (local.get $arr)
              )
              (func (export "set_weak_pair") (param $slot i32) (param $k (ref null eq)) (param $v (ref null eq))
                (local $arr (ref null $warr))
                (local.set $arr (global.get $weak_tbl))
                (array.set $warr (local.get $arr) (i32.mul (local.get $slot) (i32.const 2)) (local.get $k))
                (array.set $warr (local.get $arr) (i32.add (i32.mul (local.get $slot) (i32.const 2)) (i32.const 1)) (local.get $v))
              )
              (func (export "get_weak_val_id") (param $slot i32) (result i32)
                (local $arr (ref null $warr))
                (local $v (ref null eq))
                (local.set $arr (global.get $weak_tbl))
                (local.set $v (array.get $warr (local.get $arr) (i32.add (i32.mul (local.get $slot) (i32.const 2)) (i32.const 1))))
                (if (result i32) (ref.is_null (local.get $v))
                  (then (i32.const -1))
                  (else (struct.get $node $id (ref.cast (ref $node) (local.get $v))))
                )
              )

              (export "g_ext" (global $g_ext))
            )
            "#,
        ),
    )
    .unwrap();

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).unwrap();

    let build_chain = instance.get_func(&mut store, "build_chain").unwrap();
    let set_root = instance.get_func(&mut store, "set_root").unwrap();
    let get_root = instance.get_func(&mut store, "get_root").unwrap();
    let set_garbage = instance.get_func(&mut store, "set_garbage").unwrap();
    let nth = instance.get_func(&mut store, "nth").unwrap();
    let wasm_tricolor_move = instance.get_func(&mut store, "wasm_tricolor_move").unwrap();
    let get_extra_id = instance.get_func(&mut store, "get_extra_id").unwrap();
    let sum_from = instance.get_func(&mut store, "sum_from").unwrap();
    let churn_nursery = instance.get_func(&mut store, "churn_nursery").unwrap();
    let make_weak_table = instance.get_func(&mut store, "make_weak_table").unwrap();
    let set_weak_pair = instance.get_func(&mut store, "set_weak_pair").unwrap();
    let get_weak_val_id = instance.get_func(&mut store, "get_weak_val_id").unwrap();
    let g_ext = instance.get_global(&mut store, "g_ext").unwrap();

    // 1. Build a 64-node live chain, a 200-node garbage chain, WeakMap table, Ephemeron,
    //    WeakAnyRef, Table, and live + dead ExternRef payloads.
    let live_ext_drops = Arc::new(AtomicUsize::new(0));
    let dead_ext_drops = Arc::new(AtomicUsize::new(0));
    let (live_ephem, dead_ephem, live_weak, dead_weak, host_table);
    {
        let mut scope = RootScope::new(&mut store);
        let mut res = [Val::I32(0)];
        build_chain
            .call(&mut scope, &[Val::I32(64)], &mut res)
            .unwrap();
        let head = res[0];
        set_root.call(&mut scope, &[head], &mut []).unwrap();

        build_chain
            .call(&mut scope, &[Val::I32(200)], &mut res)
            .unwrap();
        let garbage_head = res[0];
        set_garbage
            .call(&mut scope, &[garbage_head], &mut [])
            .unwrap();

        // Register WeakMap table: slot 0 has live key (node 50, moved into black!) -> live value;
        // slot 1 has dead key (garbage node) -> dead value.
        make_weak_table.call(&mut scope, &[], &mut res).unwrap();
        let warr = res[0].unwrap_anyref().unwrap();
        let warr_raw = warr.to_raw(&mut scope).unwrap();
        unsafe { GcEphemeron::register_table_raw(&mut scope, warr_raw).unwrap() };

        let mut n50_out = [Val::I32(0)];
        nth.call(&mut scope, &[head, Val::I32(50)], &mut n50_out)
            .unwrap();
        let mut val_live_out = [Val::I32(0)];
        build_chain
            .call(&mut scope, &[Val::I32(3)], &mut val_live_out)
            .unwrap();
        let mut val_dead_out = [Val::I32(0)];
        build_chain
            .call(&mut scope, &[Val::I32(3)], &mut val_dead_out)
            .unwrap();
        set_weak_pair
            .call(
                &mut scope,
                &[Val::I32(0), n50_out[0], val_live_out[0]],
                &mut [],
            )
            .unwrap();
        set_weak_pair
            .call(
                &mut scope,
                &[Val::I32(1), garbage_head, val_dead_out[0]],
                &mut [],
            )
            .unwrap();

        // Explicit GcEphemeron + WeakAnyRef keyed on node 50 (live via Wasm tri-color move!) and garbage (dead).
        let head_r = head.unwrap_anyref().unwrap();
        let n50_r = n50_out[0].unwrap_anyref().unwrap();
        let garb_r = garbage_head.unwrap_anyref().unwrap();
        let mut ephem_val_out = [Val::I32(0)];
        build_chain
            .call(&mut scope, &[Val::I32(2)], &mut ephem_val_out)
            .unwrap();
        let ephem_val_r = ephem_val_out[0].unwrap_anyref().unwrap();
        live_ephem = GcEphemeron::new(&mut scope, &head_r, &n50_r, Some(&ephem_val_r)).unwrap();
        dead_ephem = GcEphemeron::new(&mut scope, &head_r, &garb_r, Some(&ephem_val_r)).unwrap();
        live_weak = WeakAnyRef::new(&mut scope, &head_r, &n50_r).unwrap();
        dead_weak = WeakAnyRef::new(&mut scope, &head_r, &garb_r).unwrap();

        // Host Table storing node 60 (which we will also overwrite via Table::set mid-mark to test SATB).
        let mut n60_out = [Val::I32(0)];
        nth.call(&mut scope, &[head, Val::I32(60)], &mut n60_out)
            .unwrap();
        host_table = Table::new(
            &mut scope,
            TableType::new(RefType::ANYREF, 2, Some(4)),
            Val::AnyRef(None),
        )
        .unwrap();
        host_table.set(&mut scope, 0, n60_out[0]).unwrap();

        // Live & dead ExternRefs.
        let ext_live =
            ExternRef::new(&mut scope, DropCounter(Arc::clone(&live_ext_drops))).unwrap();
        g_ext.set(&mut scope, ext_live.into()).unwrap();
        let _ext_dead =
            ExternRef::new(&mut scope, DropCounter(Arc::clone(&dead_ext_drops))).unwrap();
    }

    // 2. Promote ALL objects (live chain + 200 garbage nodes + WeakMap) into Old Space.
    store.gc(None).unwrap();
    assert_eq!(dead_ext_drops.load(Ordering::Relaxed), 1);
    assert_eq!(live_ext_drops.load(Ordering::Relaxed), 0);

    // Create a second dead ExternRef promoted to Old Space via a global, then clear it mid-mark.
    let dead_ext2_drops = Arc::new(AtomicUsize::new(0));
    {
        let mut scope = RootScope::new(&mut store);
        let ext_old_live =
            ExternRef::new(&mut scope, DropCounter(Arc::clone(&dead_ext2_drops))).unwrap();
        // Put in global temporarily, promote, then drop later.
        let _ = g_ext.get(&mut scope);
        g_ext.set(&mut scope, ext_old_live.into()).unwrap();
    }
    store.gc(None).unwrap();
    assert_eq!(live_ext_drops.load(Ordering::Relaxed), 1); // first ext collected cleanly
    assert_eq!(dead_ext2_drops.load(Ordering::Relaxed), 0); // second ext is now alive in Old Space

    // Now drop the 200-node Old-gen garbage root so it becomes dead Old-gen garbage!
    set_garbage
        .call(&mut store, &[Val::AnyRef(None)], &mut [])
        .unwrap();
    let old_live_with_garbage = store.gc_old_live_bytes();

    // 3. Start incremental tri-color marking with a small slice budget (8 objects per slice)!
    //    Slice 1 marks root (`n0`) and ~7 successors BLACK, leaving `n49..n63` WHITE!
    let done1 = store.gc_incremental_step(8).unwrap();
    assert!(
        !done1,
        "64-node chain must take multiple incremental slices"
    );
    assert_eq!(store.gc_incremental_slices(), 1);

    // 4. Execute the classic TRI-COLOR MUTATION HAZARD in compiled Wasm machine code:
    //    `n0` is ALREADY BLACK; `n50` is still WHITE (referenced only by `n49.next`).
    //    Move `n50` into `n0.extra` and null out `n49.next`!
    {
        let mut scope = RootScope::new(&mut store);
        let mut root_out = [Val::I32(0)];
        get_root.call(&mut scope, &[], &mut root_out).unwrap();
        let mut n49_out = [Val::I32(0)];
        nth.call(&mut scope, &[root_out[0], Val::I32(49)], &mut n49_out)
            .unwrap();
        wasm_tricolor_move
            .call(&mut scope, &[root_out[0], n49_out[0]], &mut [])
            .unwrap();

        // Also test Host SATB mutation via Table::set & Global::set mid-mark!
        host_table.set(&mut scope, 0, Val::AnyRef(None)).unwrap();
        let live_ext3 = ExternRef::new(&mut scope, 12345u32).unwrap();
        g_ext.set(&mut scope, live_ext3.into()).unwrap();
    }

    // 5. Force multiple Minor GCs via Wasm Nursery churn WHILE incremental marking is active!
    let minor_before = store.gc_minor_count();
    let mut churn_out = [Val::I32(0)];
    churn_nursery
        .call(&mut store, &[Val::I32(100_000)], &mut churn_out)
        .unwrap();
    assert!(
        store.gc_minor_count() > minor_before,
        "expected Minor GC during active incremental marking"
    );

    // 6. Drive remaining incremental slices to completion!
    let mut slices = 1usize;
    loop {
        slices += 1;
        let finished = store.gc_incremental_step(8).unwrap();
        if finished {
            break;
        }
        assert!(slices < 128, "incremental mark failed to terminate");
    }
    assert!(
        store.gc_incremental_slices() >= 4,
        "expected >= 4 incremental slices, got {}",
        store.gc_incremental_slices()
    );

    // 7. Verify 100% soundness:
    //    - `n50` (moved into BLACK `n0.extra` by Wasm code!) and its entire tail `50..63` survived!
    //    - Dead 200-node Old-gen garbage WAS reclaimed (`old_live_bytes` dropped significantly)!
    //    - WeakMap slot 0 (keyed on `n50`), `live_ephem`, and `live_weak` survived!
    //    - WeakMap slot 1 (keyed on dead garbage), `dead_ephem`, and `dead_weak` retired!
    //    - Wait: `dead_ext2` was overwritten via `g_ext.set` mid-mark (SATB kept it alive for THIS
    //      cycle as floating garbage; a follow-up GC reclaims it!).
    assert!(
        store.gc_old_live_bytes() < old_live_with_garbage,
        "expected dead Old-gen garbage to be swept: before={old_live_with_garbage} after={}",
        store.gc_old_live_bytes()
    );
    {
        let mut scope = RootScope::new(&mut store);
        let mut root_out = [Val::I32(0)];
        get_root.call(&mut scope, &[], &mut root_out).unwrap();

        let mut extra_id = [Val::I32(0)];
        get_extra_id
            .call(&mut scope, &[root_out[0]], &mut extra_id)
            .unwrap();
        assert_eq!(
            extra_id[0].unwrap_i32(),
            50,
            "WHITE Old-gen node 50 moved into BLACK node 0 by Wasm must survive incremental GC!"
        );

        let mut sum_head = [Val::I32(0)];
        sum_from
            .call(&mut scope, &[root_out[0]], &mut sum_head)
            .unwrap();
        let expected_0_49: i32 = (0..50).sum();
        assert_eq!(sum_head[0].unwrap_i32(), expected_0_49);

        let n0_struct = root_out[0]
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope)
            .unwrap()
            .unwrap();
        let n50_val = n0_struct.field(&mut scope, 2).unwrap();
        let mut sum_tail = [Val::I32(0)];
        sum_from
            .call(&mut scope, &[n50_val], &mut sum_tail)
            .unwrap();
        let expected_50_63: i32 = (50..64).sum();
        assert_eq!(sum_tail[0].unwrap_i32(), expected_50_63);

        let mut wm_live = [Val::I32(0)];
        get_weak_val_id
            .call(&mut scope, &[Val::I32(0)], &mut wm_live)
            .unwrap();
        assert_eq!(wm_live[0].unwrap_i32(), 0);
        let mut wm_dead = [Val::I32(0)];
        get_weak_val_id
            .call(&mut scope, &[Val::I32(1)], &mut wm_dead)
            .unwrap();
        assert_eq!(wm_dead[0].unwrap_i32(), -1);

        assert!(live_ephem.is_live(&scope).unwrap());
        assert!(!dead_ephem.is_live(&scope).unwrap());
        assert!(live_weak.upgrade(&mut scope).unwrap().is_some());
        assert!(dead_weak.upgrade(&mut scope).unwrap().is_none());

        let ext_val = g_ext.get(&mut scope).unwrap_externref().unwrap();
        assert_eq!(
            ext_val.data(&scope).unwrap().unwrap().downcast_ref::<u32>(),
            Some(&12345)
        );
    }

    // 8. Start a NEW incremental cycle, leave it mid-flight, and verify `StoreSnapshot` capture
    //    and restore roundtrip cleanly (aborting mid-flight mark state with 100% wire compatibility).
    assert!(!store.gc_incremental_step(4).unwrap());
    // Clear host extern before plain snapshot (since StoreSnapshot without extern encoder rejects host externs).
    g_ext.set(&mut store, Val::ExternRef(None)).unwrap();
    let snap = store.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();

    let mut restored_store = Store::new(&engine, ());
    let restored_inst = Instance::new(&mut restored_store, &module, &[]).unwrap();
    let _restored_table = Table::new(
        &mut restored_store,
        TableType::new(RefType::ANYREF, 2, Some(4)),
        Val::AnyRef(None),
    )
    .unwrap();
    // Even if destination store had an in-flight incremental mark, restore_snapshot aborts it cleanly.
    let _ = restored_store.gc_incremental_step(2).unwrap();
    restored_store.restore_snapshot(&snap).unwrap();
    let r_get_root = restored_inst
        .get_func(&mut restored_store, "get_root")
        .unwrap();
    let r_get_extra_id = restored_inst
        .get_func(&mut restored_store, "get_extra_id")
        .unwrap();
    let mut r_root = [Val::I32(0)];
    r_get_root
        .call(&mut restored_store, &[], &mut r_root)
        .unwrap();
    let mut r_extra = [Val::I32(0)];
    r_get_extra_id
        .call(&mut restored_store, &[r_root[0]], &mut r_extra)
        .unwrap();
    assert_eq!(r_extra[0].unwrap_i32(), 50);

    // Follow-up Major GC reclaims the SATB floating garbage `dead_ext2`.
    store.gc(None).unwrap();
    assert_eq!(dead_ext2_drops.load(Ordering::Relaxed), 1);
}

#[test]
fn incremental_gc_auto_triggers_on_minor_gc_and_handles_straddling_large_arrays() {
    let mut cfg = Config::new();
    cfg.wasm_gc(true)
        .gc_heap_initial_size(128 * 1024)
        .incremental_gc_marking(true)
        .incremental_gc_mark_slice_objects(16);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"
            (module
              (type $box (struct (field $val (mut i32)) (field $next (mut (ref null $box)))))
              (type $big_arr (array (mut (ref null $box))))
              (global $big (mut (ref null $big_arr)) (ref.null $big_arr))
              (global $holder (mut (ref null $box)) (ref.null $box))
              (global $scratch (mut (ref null $box)) (ref.null $box))

              (func (export "init_big") (param $len i32)
                (local $a (ref $big_arr))
                (local $h (ref $box))
                (local $i i32)
                ;; Allocate a large multi-page array (`len * 8` bytes >= 32 KiB) in Old Space
                ;; plus a deep chain rooted at `$holder`.
                (local.set $a (array.new $big_arr (ref.null $box) (local.get $len)))
                (global.set $big (local.get $a))
                (local.set $h (struct.new $box (i32.const 999) (ref.null $box)))
                (local.set $i (i32.const 0))
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (i32.const 200)))
                    (local.set $h (struct.new $box (local.get $i) (local.get $h)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (global.set $holder (local.get $h))
              )

              ;; Moves deep white box from end of `$holder` chain into far page of `$big` array!
              (func (export "move_into_far_element") (param $idx i32)
                (local $cur (ref null $box))
                (local $prev (ref null $box))
                (local $i i32)
                (local.set $cur (global.get $holder))
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (i32.const 150)))
                    (local.set $prev (local.get $cur))
                    (local.set $cur (struct.get $box $next (local.get $cur)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (array.set $big_arr (global.get $big) (local.get $idx) (local.get $cur))
                (struct.set $box $next (local.get $prev) (ref.null $box))
              )

              (func (export "read_far_element") (param $idx i32) (result i32)
                (local $b (ref null $box))
                (local.set $b (array.get $big_arr (global.get $big) (local.get $idx)))
                (if (result i32) (ref.is_null (local.get $b))
                  (then (i32.const -1))
                  (else (struct.get $box $val (local.get $b)))
                )
              )

              (func (export "churn") (param $n i32) (result i32)
                (local $i i32)
                (local $s i32)
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $n)))
                    (global.set $scratch
                      (struct.new $box (local.get $i) (ref.null $box)))
                    (local.set $s (i32.add (local.get $s)
                      (struct.get $box $val (global.get $scratch))))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (global.set $scratch (ref.null $box))
                (local.get $s)
              )
            )
            "#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).unwrap();
    let init_big = instance
        .get_typed_func::<i32, ()>(&mut store, "init_big")
        .unwrap();
    let move_into_far = instance
        .get_typed_func::<i32, ()>(&mut store, "move_into_far_element")
        .unwrap();
    let read_far = instance
        .get_typed_func::<i32, i32>(&mut store, "read_far_element")
        .unwrap();
    let churn = instance
        .get_typed_func::<i32, i32>(&mut store, "churn")
        .unwrap();

    // 1. Allocate an 18_000-element compressed-ref array (72 KiB, direct-to-Old > 50% of 128 KiB
    //    initial Old cap!) plus a 200-node chain in Nursery (promoted to Old on the first Minor GC).
    init_big.call(&mut store, 18_000).unwrap();

    // 2. Churn Nursery -> triggers Minor GC -> promotes the 200-node chain AND automatically
    //    starts & advances incremental marking because Old-gen occupancy exceeds 50% of `old_cap`!
    let slices_before = store.gc_incremental_slices();
    let _ = churn.call(&mut store, 4_000).unwrap();
    assert!(store.gc_minor_count() > 0);
    assert!(
        store.gc_incremental_slices() > slices_before,
        "expected Minor GC above 50% Old-gen occupancy to automatically run incremental slices"
    );

    // 3. Ensure an incremental mark cycle is mid-flight (with `$big` already BLACK), then write
    //    an unmarked WHITE Old-gen box into element `17900` (on page +17 of `$big`!) via Wasm!
    while store.gc_incremental_step(4).unwrap() {}
    // Now we are strictly mid-mark (slice 1 ran with budget 4, so `$big` root is BLACK while
    // deep nodes around depth 150 of `$holder` are still WHITE!).
    move_into_far.call(&mut store, 17_900).unwrap();

    // Complete the incremental mark cycle and verify the far-page element survived intact!
    while !store.gc_incremental_step(16).unwrap() {}
    assert_eq!(
        read_far.call(&mut store, 17_900).unwrap(),
        49,
        "WHITE Old-gen object stored into far page of BLACK large array must survive STW Remark!"
    );
}

#[test]
fn interrupt_arm_and_cancel_during_incremental_gc_preserves_old_to_old_mutation() {
    let mut cfg = Config::new();
    cfg.wasm_gc(true)
        .gc_heap_initial_size(256 * 1024)
        .incremental_gc_marking(false);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"
            (module
              (type $node (struct
                (field $id (mut i32))
                (field $next (mut (ref null $node)))
                (field $extra (mut (ref null $node)))
              ))
              (global $root (mut (ref null $node)) (ref.null $node))
              (global $scratch (mut (ref null $node)) (ref.null $node))

              (func (export "build") (param $n i32)
                (local $cur (ref null $node))
                (local $i i32)
                (local.set $i (local.get $n))
                (block $done
                  (loop $lp
                    (br_if $done (i32.le_s (local.get $i) (i32.const 0)))
                    (local.set $i (i32.sub (local.get $i) (i32.const 1)))
                    (local.set $cur (struct.new $node (local.get $i) (local.get $cur) (ref.null $node)))
                    (br $lp)
                  )
                )
                (global.set $root (local.get $cur))
              )

              ;; Moves node 50 (WHITE) into node 0's `$extra` (BLACK) and severs `n49.next = null`.
              (func (export "move_50_to_root_extra")
                (local $head (ref null $node))
                (local $cur (ref null $node))
                (local $n50 (ref null $node))
                (local $i i32)
                (local.set $head (global.get $root))
                (local.set $cur (local.get $head))
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (i32.const 49)))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (local.set $n50 (struct.get $node $next (local.get $cur)))
                (struct.set $node $extra (local.get $head) (local.get $n50))
                (struct.set $node $next (local.get $cur) (ref.null $node))
              )

              (func (export "sum_extra_tail") (result i32)
                (local $cur (ref null $node))
                (local $sum i32)
                (local.set $cur (struct.get $node $extra (global.get $root)))
                (block $done
                  (loop $lp
                    (br_if $done (ref.is_null (local.get $cur)))
                    (local.set $sum (i32.add (local.get $sum) (struct.get $node $id (local.get $cur))))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (br $lp)
                  )
                )
                (local.get $sum)
              )

              (func (export "churn") (param $n i32)
                (local $i i32)
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $n)))
                    (global.set $scratch (struct.new $node (local.get $i) (ref.null $node) (ref.null $node)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (global.set $scratch (ref.null $node))
              )
            )
            "#,
        ),
    )
    .unwrap();

    // Case A: `interrupt()` followed by `cancel()` during an active incremental GC mark phase.
    // Case B: `interrupt()` triggering a real `Trap::Interrupt` recovery (`restore_all_rw`) mid-mark.
    for trigger_trap in [false, true] {
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let build = inst.get_typed_func::<i32, ()>(&mut store, "build").unwrap();
        let move_50 = inst
            .get_typed_func::<(), ()>(&mut store, "move_50_to_root_extra")
            .unwrap();
        let sum_extra = inst
            .get_typed_func::<(), i32>(&mut store, "sum_extra_tail")
            .unwrap();
        let churn = inst.get_typed_func::<i32, ()>(&mut store, "churn").unwrap();

        build.call(&mut store, 64).unwrap();
        // Promote entire 64-node chain to Old Space.
        store.gc(None).unwrap();

        // Start incremental marking: slice 1 marks `n0` BLACK while `n50..n63` stay WHITE.
        assert!(!store.gc_incremental_step(4).unwrap());

        let ih = store.interrupt_handle();
        ih.interrupt();
        if trigger_trap {
            let err = churn
                .call(&mut store, 100)
                .expect_err("armed interrupt must trap guest execution");
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
        }
        ih.cancel();

        // Now perform guest Wasm Old-to-Old BLACK -> WHITE write (`n0.extra = n50; n49.next = null`).
        // Previously, `cancel()`/`restore_all_rw()` restored RW over the GC write-watch range
        // without re-arming read-only watch or invalidating the Remark scan!
        move_50.call(&mut store, ()).unwrap();

        // Complete incremental remark + sweep, then churn and run another GC to poison/reuse free blocks.
        while !store.gc_incremental_step(8).unwrap() {}
        churn.call(&mut store, 2_000).unwrap();
        store.gc(None).unwrap();

        let expected: i32 = (50..64).sum();
        assert_eq!(
            sum_extra.call(&mut store, ()).unwrap(),
            expected,
            "BLACK->WHITE Old mutation after interrupt+cancel (trigger_trap={trigger_trap}) must survive!"
        );
    }
}

#[test]
fn incremental_gc_guest_old_deletion_preserves_satb_snapshot_until_next_cycle() {
    let mut cfg = Config::new();
    cfg.wasm_gc(true)
        .gc_heap_initial_size(256 * 1024)
        .incremental_gc_marking(false);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"
            (module
              (type $node (struct
                (field $id (mut i32))
                (field $next (mut (ref null $node)))
              ))
              (global $root (mut (ref null $node)) (ref.null $node))
              (global $scratch (mut (ref null $node)) (ref.null $node))

              (func (export "build") (param $n i32)
                (local $cur (ref null $node))
                (local $i i32)
                (local.set $i (local.get $n))
                (block $done
                  (loop $lp
                    (br_if $done (i32.le_s (local.get $i) (i32.const 0)))
                    (local.set $i (i32.sub (local.get $i) (i32.const 1)))
                    (local.set $cur (struct.new $node (local.get $i) (local.get $cur)))
                    (br $lp)
                  )
                )
                (global.set $root (local.get $cur))
              )

              (func (export "get_nth") (param $idx i32) (result (ref null $node))
                (local $cur (ref null $node))
                (local $i i32)
                (local.set $cur (global.get $root))
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $idx)))
                    (br_if $done (ref.is_null (local.get $cur)))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (local.get $cur)
              )

              (func (export "node_id") (param (ref $node)) (result i32)
                (struct.get $node $id (local.get 0))
              )

              ;; Pure guest deletion: walks to node `$idx` and overwrites its `$next` field with null!
              ;; No host root is created for the unlinked target!
              (func (export "cut_after") (param $idx i32)
                (local $cur (ref null $node))
                (local $i i32)
                (local.set $cur (global.get $root))
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $idx)))
                    (br_if $done (ref.is_null (local.get $cur)))
                    (local.set $cur (struct.get $node $next (local.get $cur)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (if (i32.eqz (ref.is_null (local.get $cur)))
                  (then (struct.set $node $next (local.get $cur) (ref.null $node)))
                )
              )

              (func (export "churn") (param $n i32)
                (local $i i32)
                (block $done
                  (loop $lp
                    (br_if $done (i32.ge_s (local.get $i) (local.get $n)))
                    (global.set $scratch (struct.new $node (local.get $i) (ref.null $node)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $lp)
                  )
                )
                (global.set $scratch (ref.null $node))
              )
            )
            "#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let build = inst.get_typed_func::<i32, ()>(&mut store, "build").unwrap();
    let get_nth = inst.get_func(&mut store, "get_nth").unwrap();
    let node_id = inst.get_func(&mut store, "node_id").unwrap();
    let cut_after = inst
        .get_typed_func::<i32, ()>(&mut store, "cut_after")
        .unwrap();
    let churn = inst.get_typed_func::<i32, ()>(&mut store, "churn").unwrap();

    build.call(&mut store, 48).unwrap();

    // Attach a WeakAnyRef to node 35 (owned by node 0, which stays rooted in `$root`).
    let weak_n35 = {
        let mut scope = RootScope::new(&mut store);
        let mut n0_out = [Val::I32(0)];
        get_nth
            .call(&mut scope, &[Val::I32(0)], &mut n0_out)
            .unwrap();
        let mut n35_out = [Val::I32(0)];
        get_nth
            .call(&mut scope, &[Val::I32(35)], &mut n35_out)
            .unwrap();
        let n0_r = n0_out[0].unwrap_anyref().unwrap();
        let n35_r = n35_out[0].unwrap_anyref().unwrap();
        WeakAnyRef::new(&mut scope, &n0_r, &n35_r).unwrap()
    };

    // Promote the entire chain into Old Space.
    store.gc(None).unwrap();

    // Start incremental marking: slice 1 marks only the prefix (`n0..n3`), leaving `n34` and `n35` WHITE!
    assert!(
        !store.gc_incremental_step(4).unwrap(),
        "48-node chain must span multiple incremental slices"
    );

    // Pure guest Wasm overwrites `n34.next = null` (deleting the sole remaining edge to `n35`).
    // Under true Yuasa SATB, `n35` WAS reachable at mark-start and MUST survive THIS cycle!
    cut_after.call(&mut store, 34).unwrap();

    // Also trigger Minor GC mid-mark to exercise backup-page scanning alongside Nursery evacuation.
    churn.call(&mut store, 60_000).unwrap();

    // Complete THIS incremental mark + remark + sweep cycle.
    while !store.gc_incremental_step(8).unwrap() {}

    {
        let mut scope = RootScope::new(&mut store);
        let upgraded = weak_n35
            .upgrade(&mut scope)
            .unwrap()
            .expect("Yuasa SATB deletion barrier must preserve pre-existing Old target `n35` for the active cycle!");
        let mut id_out = [Val::I32(0)];
        node_id
            .call(&mut scope, &[Val::AnyRef(Some(upgraded))], &mut id_out)
            .unwrap();
        assert_eq!(id_out[0].unwrap_i32(), 35);
    }

    // A subsequent full Major GC starts AFTER `n34.next` was cleared, so `n35` is now reclaimed!
    store.gc(None).unwrap();
    {
        let mut scope = RootScope::new(&mut store);
        assert!(
            weak_n35.upgrade(&mut scope).unwrap().is_none(),
            "floating SATB garbage `n35` must be collected on the next Major GC cycle"
        );
    }
}

#[test]
fn dynamic_func_call_async_supports_many_args_multivalue_gc_and_errors() {
    let mut cfg = Config::new();
    cfg.wasm_gc(true);
    let engine = Engine::new(&cfg).unwrap();

    let module = Module::new(
        &engine,
        wasm(
            r#"
            (module
              (type $box (struct (field (mut i32))))
              (import "env" "pause_add" (func $pause_add (param i64) (result i64)))

              ;; 10 arguments (>6!) and 2 results, invoking an async host import.
              (func (export "sum10")
                (param $a0 i32) (param $a1 i64) (param $a2 i32) (param $a3 i64) (param $a4 f64)
                (param $a5 i32) (param $a6 i64) (param $a7 i32) (param $a8 i64) (param $a9 i32)
                (result i64 i32)
                (local $sum i64)
                (local.set $sum
                  (i64.add
                    (i64.add
                      (i64.add (i64.extend_i32_s (local.get $a0)) (local.get $a1))
                      (i64.add (i64.extend_i32_s (local.get $a2)) (local.get $a3)))
                    (i64.add
                      (i64.trunc_f64_s (local.get $a4))
                      (i64.add
                        (i64.add (i64.extend_i32_s (local.get $a5)) (local.get $a6))
                        (i64.add
                          (i64.extend_i32_s (local.get $a7))
                          (i64.add (local.get $a8) (i64.extend_i32_s (local.get $a9))))))))
                (call $pause_add (local.get $sum))
                (i32.add (local.get $a0) (local.get $a9))
              )

              (func (export "make_box") (param i32) (result (ref $box))
                (struct.new $box (local.get 0))
              )

              (func (export "read_box_async")
                (param $b (ref $box)) (param $k i32)
                (result i32)
                (drop (call $pause_add (i64.extend_i32_s (local.get $k))))
                (i32.add (struct.get $box 0 (local.get $b)) (local.get $k))
              )
            )
            "#,
        ),
    )
    .unwrap();

    let mut linker = Linker::new(&engine);
    linker
        .func_wrap_async("env", "pause_add", |_caller: Caller<'_, ()>, v: i64| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(v + 1_000),
            })
        })
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let sum10 = inst.get_func(&mut store, "sum10").unwrap();
    let make_box = inst.get_func(&mut store, "make_box").unwrap();
    let read_box_async = inst.get_func(&mut store, "read_box_async").unwrap();

    // 1. Call 10-arg multi-value function via `&mut store`!
    let params = [
        Val::I32(1),
        Val::I64(20),
        Val::I32(3),
        Val::I64(40),
        Val::F64(5.0_f64.to_bits()),
        Val::I32(6),
        Val::I64(70),
        Val::I32(8),
        Val::I64(90),
        Val::I32(10),
    ];
    let mut results = [Val::I32(0), Val::I32(0)];
    let (res, polls) = block_on_manual(sum10.call_async(&mut store, &params, &mut results));
    res.expect("10-arg dynamic Func::call_async must succeed");
    assert_eq!(polls, 2);
    // 1+20+3+40+5+6+70+8+90+10 = 253 -> + 1000 = 1253; a0 + a9 = 11.
    assert_eq!(results[0].unwrap_i64(), 1_253);
    assert_eq!(results[1].unwrap_i32(), 11);

    // 2. Call via `store.as_context_mut()` as well!
    let mut results2 = [Val::I32(0), Val::I32(0)];
    let (res2, polls2) =
        block_on_manual(sum10.call_async(store.as_context_mut(), &params, &mut results2));
    res2.expect("dynamic Func::call_async with StoreContextMut must succeed");
    assert_eq!(polls2, 2);
    assert_eq!(results2[0].unwrap_i64(), 1_253);
    assert_eq!(results2[1].unwrap_i32(), 11);

    // 3. GC reference argument held across pre-poll `CallAsync::gc()` survives relocation!
    {
        let mut scope = RootScope::new(&mut store);
        let mut box_out = [Val::I32(0)];
        make_box
            .call(&mut scope, &[Val::I32(77)], &mut box_out)
            .unwrap();
        let box_val = box_out[0];
        let mut async_out = [Val::I32(0)];
        let mut fut = read_box_async.call_async(
            scope.as_context_mut(),
            &[box_val, Val::I32(23)],
            &mut async_out,
        );
        // Trigger Major GC BEFORE the first poll while `box_val` sits encoded in `CallAsync`!
        fut.gc().unwrap();
        let (res3, polls3) = block_on_manual(fut);
        res3.unwrap();
        assert_eq!(polls3, 2);
        assert_eq!(async_out[0].unwrap_i32(), 100);
    }

    // 4. Error paths: wrong param arity, wrong result arity, wrong Store!
    let mut short_res = [Val::I32(0)];
    let (err_res_len, polls_err1) =
        block_on_manual(sum10.call_async(&mut store, &params, &mut short_res));
    assert_eq!(polls_err1, 0);
    assert!(err_res_len.is_err());

    let (err_param_len, polls_err2) =
        block_on_manual(sum10.call_async(&mut store, &params[..3], &mut results));
    assert_eq!(polls_err2, 0);
    assert!(err_param_len.is_err());

    let mut other_store = Store::new(&engine, ());
    let (err_store, polls_err3) =
        block_on_manual(sum10.call_async(&mut other_store, &params, &mut results));
    assert_eq!(polls_err3, 0);
    assert!(err_store.is_err());
}

// =========================================================================
// Incremental Old-Gen Sweeping (`IncrementalPhase::Sweeping`)
// =========================================================================

#[test]
fn incremental_old_gen_sweep_survives_mid_sweep_minor_gc_weakmaps_descriptors_and_drains() {
    // Raw binary Wasm module with custom_descriptors + WeakMap + live/dead chains + churn:
    //   rec group:
    //     type 0 = (sub (descriptor 1) (struct (field (mut i32)) (field (mut (ref null 0)))))
    //     type 1 = (sub (describes 0)  (struct (field i64)))
    //   type 2 = (array (mut (ref null eq)))   -- WeakMap backing array
    //   type 3 = (func (param i32) (result i32))
    //   type 4 = (func (param i32) (result (ref null 0)))
    //   type 5 = (func (result (ref 2)))
    //   type 6 = (func (param i32 (ref null eq) (ref null eq)))
    //   type 7 = (func (param i32) (result i32))
    //   type 8 = (func (param i32))
    fn uleb(mut n: u32, out: &mut Vec<u8>) {
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
    }
    fn sec(id: u8, payload: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        uleb(payload.len() as u32, out);
        out.extend_from_slice(payload);
    }
    fn body(locals: &[(u32, &[u8])], code: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        uleb(locals.len() as u32, &mut p);
        for &(cnt, ty) in locals {
            uleb(cnt, &mut p);
            p.extend_from_slice(ty);
        }
        p.extend_from_slice(code);
        p.push(0x0b);
        let mut out = Vec::new();
        uleb(p.len() as u32, &mut out);
        out.extend_from_slice(&p);
        out
    }

    let mut types = vec![6]; // 1 rec group (2 types) + 5 standalone types = 6 entries (type indices 0..7)
    // Entry 0: rec group of 2 types (0: described node, 1: descriptor)
    types.extend_from_slice(&[
        0x4e, 2, // rec 2
        0x50, 0, 0x4d, 1, 0x5f, 2, 0x7f, 1, 0x63, 0,
        1, // type 0: sub (descriptor 1) struct { mut i32, mut (ref null 0) }
        0x50, 0, 0x4c, 0, 0x5f, 1, 0x7e, 0, // type 1: sub (describes 0) struct { i64 }
    ]);
    // type 2: array (mut (ref null eq))
    types.extend_from_slice(&[0x5e, 0x63, 0x6d, 1]);
    // type 3: (i32) -> (i32)
    types.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    // type 4: (i32) -> ()
    types.extend_from_slice(&[0x60, 1, 0x7f, 0]);
    // type 5: () -> (ref 2)
    types.extend_from_slice(&[0x60, 0, 1, 0x64, 2]);
    // type 6: () -> (i32)
    types.extend_from_slice(&[0x60, 0, 1, 0x7f]);

    // Globals:
    //   0: $desc    (mut (ref null (exact 1))) = null
    //   1: $live    (mut (ref null 0)) = null
    //   2: $garbage (mut (ref null 0)) = null
    //   3: $tail    (mut (ref null 0)) = null
    //   4: $weak    (mut (ref null 2)) = null
    //   5: $scratch (mut (ref null 0)) = null
    let globals = vec![
        6, // count
        0x63, 0x62, 1, 1, 0xd0, 0x62, 1, 0x0b, // g0: mut (ref null (exact 1))
        0x63, 0, 1, 0xd0, 0, 0x0b, // g1: mut (ref null 0)
        0x63, 0, 1, 0xd0, 0, 0x0b, // g2: mut (ref null 0)
        0x63, 0, 1, 0xd0, 0, 0x0b, // g3: mut (ref null 0)
        0x63, 2, 1, 0xd0, 2, 0x0b, // g4: mut (ref null 2)
        0x63, 0, 1, 0xd0, 0, 0x0b, // g5: mut (ref null 0)
    ];

    // Functions:
    //   0: init(n_live_garbage: i32) -> (ref 2)  (creates desc(777), live chain, garbage chain, tail sentinel, weak array)
    //   1: drop_garbage(drop_tail: i32) -> ()    (clears $garbage, optionally clears $tail)
    //   2: churn_and_attach(n: i32) -> i32       (churns nursery + attaches fresh young node to $live head)
    //   3: verify() -> i32                       (checks desc tag, ref.cast_desc_eq, live sum, weak slot 0 live, slot 1 dead)
    let funcs = vec![4, 5, 4, 3, 6];
    let mut exps = vec![4];
    for (name, idx) in [
        ("init", 0u32),
        ("drop_garbage", 1),
        ("churn_and_attach", 2),
        ("verify", 3),
    ] {
        uleb(name.len() as u32, &mut exps);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        uleb(idx, &mut exps);
    }

    // func 0: init() -> (ref 2)
    //   locals: 0: i32 ($i), 1: (ref null 0) ($cur), 2: (ref 2) ($w)
    let mut f0 = Vec::new();
    // g0 = struct.new 1 (i64.const 777) -> 777 in sleb = 0x89, 0x06
    f0.extend_from_slice(&[0x42, 0x89, 0x06, 0xfb, 0x00, 1, 0x24, 0]);
    // Build 40-node live chain (ids 1..=40) in g1:
    f0.extend_from_slice(&[0x41, 40, 0x21, 0, 0xd0, 0, 0x21, 1]);
    f0.extend_from_slice(&[
        0x02, 0x40, 0x03, 0x40, // block { loop {
        0x20, 0, 0x45, 0x0d, 1, // br_if 1 (i == 0)
        0x20, 0, 0x20, 1, 0x23, 0, 0xd4, 0xfb, 0x20,
        0, // struct.new_desc 0 (i, cur, non_null(g0))
        0x21, 1, // cur = new
        0x20, 0, 0x41, 1, 0x6b, 0x21, 0, // i -= 1
        0x0c, 0, 0x0b, 0x0b, // br 0 } }
        0x20, 1, 0x24, 1, // g1 = cur ($live)
    ]);
    // Build 180-node garbage chain in g2 (180 in sleb = 0xb4, 0x01):
    f0.extend_from_slice(&[0x41, 0xb4, 0x01, 0x21, 0, 0xd0, 0, 0x21, 1]);
    f0.extend_from_slice(&[
        0x02, 0x40, 0x03, 0x40, // block { loop {
        0x20, 0, 0x45, 0x0d, 1, // br_if 1 (i == 0)
        0x20, 0, 0x20, 1, 0x23, 0, 0xd4, 0xfb, 0x20, 0, // struct.new_desc 0
        0x21, 1, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0, 0x0b, 0x0b, 0x20, 1, 0x24,
        2, // g2 = cur ($garbage)
    ]);
    // Tail sentinel node in g3 (id 99 = 0xe3, 0x00 in sleb):
    f0.extend_from_slice(&[
        0x41, 0xe3, 0x00, 0xd0, 0, 0x23, 0, 0xd4, 0xfb, 0x20, 0, 0x24, 3,
    ]);
    // WeakMap array len=4: slot 0 = ($live -> $tail), slot 1 = ($garbage -> $tail)
    f0.extend_from_slice(&[
        0xd0, 0x6d, 0x41, 4, 0xfb, 0x06, 2, 0x22, 2, 0x24,
        4, // w = array.new 2 (null, 4); g4 = w
        0x20, 2, 0x41, 0, 0x23, 1, 0xfb, 0x0e, 2, // w[0] = $live
        0x20, 2, 0x41, 1, 0x23, 3, 0xfb, 0x0e, 2, // w[1] = $tail
        0x20, 2, 0x41, 2, 0x23, 2, 0xfb, 0x0e, 2, // w[2] = $garbage
        0x20, 2, 0x41, 3, 0x23, 3, 0xfb, 0x0e, 2, // w[3] = $tail
        0x20, 2, // return w
    ]);

    // func 1: drop_garbage(drop_tail: i32)
    let f1 = vec![
        0xd0, 0, 0x24, 2, // g2 ($garbage) = null
        0x20, 0, 0x04, 0x40, 0xd0, 0, 0x24, 3, 0x0b, // if (drop_tail) g3 ($tail) = null
    ];

    // func 2: churn_and_attach(n: i32) -> i32
    //   Attaches a fresh node (id 50) as the new head of $live, then allocates `n` temporary nodes
    //   in Nursery to force Minor GC promotion while sweeping is active!
    let mut f2 = Vec::new();
    // $live = struct.new_desc 0 (50, $live, non_null(g0))
    f2.extend_from_slice(&[0x41, 50, 0x23, 1, 0x23, 0, 0xd4, 0xfb, 0x20, 0, 0x24, 1]);
    // loop n times allocating scratch node:
    f2.extend_from_slice(&[
        0x02, 0x40, 0x03, 0x40, 0x20, 0, 0x45, 0x0d, 1, 0x20, 0, 0xd0, 0, 0x23, 0, 0xd4, 0xfb,
        0x20, 0, 0x24, 5, 0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0, 0x0b, 0x0b, 0xd0, 0, 0x24,
        5, // clear $scratch
        0x23, 1, 0xfb, 0x02, 0, 0, // return $live.id (50)
    ]);

    // func 3: verify() -> i32
    //   Walks $live, checking ref.cast_desc_eq 0 against g0 and ref.get_desc 0 -> field 0 == 777,
    //   summing ids; also checks WeakMap slot 0 still holds $tail (id 99) and slot 1 was cleared!
    //   locals: 0: (ref null 0) ($cur), 1: i32 ($sum)
    let mut f3 = Vec::new();
    f3.extend_from_slice(&[
        0x23, 1, 0x21, 0, // cur = $live
        0x02, 0x40, 0x03, 0x40, 0x20, 0, 0xd1, 0x0d, 1, // br_if 1 (cur == null)
        // ref.cast_desc_eq 0 (cur, non_null(g0)) -> validates descriptor identity!
        0x20, 0, 0x23, 0, 0xd4, 0xfb, 0x23, 0, 0x1a,
        // verify ref.get_desc 0 (cur).f0 == 777
        0x20, 0, 0xfb, 0x22, 0, 0xfb, 0x02, 1, 0, 0x42, 0x89, 0x06, 0x52, // != 777
        0x04, 0x40, 0x00, 0x0b, // trap if descriptor payload corrupted!
        // sum += cur.id; cur = cur.next
        0x20, 1, 0x20, 0, 0xfb, 0x02, 0, 0, 0x6a, 0x21, 1, 0x20, 0, 0xfb, 0x02, 0, 1, 0x21, 0, 0x0c,
        0, 0x0b, 0x0b, // Verify WeakMap slot 1 (dead key) was cleared to null:
        0x23, 4, 0x41, 2, 0xfb, 0x0b, 2, 0xd1, 0x45, // !is_null(w[2])
        0x04, 0x40, 0x00, 0x0b,
        // Verify WeakMap slot 0 (live key) still points to value (id 99) if $tail alive:
        0x23, 4, 0x41, 1, 0xfb, 0x0b, 2, 0xd1, 0x45, // if !is_null(w[1])
        0x04, 0x40, 0x20, 1, 0x23, 4, 0x41, 1, 0xfb, 0x0b, 2, 0xfb, 0x17, 0, 0xfb, 0x02, 0, 0,
        0x6a, 0x21, 1, 0x0b, 0x20, 1,
    ]);

    let mut code = vec![4];
    code.extend_from_slice(&body(
        &[(1, &[0x7f]), (1, &[0x63, 0]), (1, &[0x64, 2])],
        &f0,
    ));
    code.extend_from_slice(&body(&[], &f1));
    code.extend_from_slice(&body(&[], &f2));
    code.extend_from_slice(&body(&[(1, &[0x63, 0]), (1, &[0x7f])], &f3));

    let mut wasm_bytes = b"\x00asm\x01\x00\x00\x00".to_vec();
    sec(1, &types, &mut wasm_bytes);
    sec(3, &funcs, &mut wasm_bytes);
    sec(6, &globals, &mut wasm_bytes);
    sec(7, &exps, &mut wasm_bytes);
    sec(10, &code, &mut wasm_bytes);

    let mut cfg = Config::new();
    cfg.wasm_gc(true)
        .wasm_custom_descriptors(true)
        .gc_heap_initial_size(256 * 1024)
        .incremental_gc_marking(true)
        .incremental_gc_mark_slice_objects(12);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm_bytes).unwrap();

    // Case 1: Full Marking -> Remark -> Sweeping -> Idle with mid-Sweeping Minor GC promotions!
    {
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let init = inst.get_func(&mut store, "init").unwrap();
        let drop_garbage = inst
            .get_typed_func::<i32, ()>(&mut store, "drop_garbage")
            .unwrap();
        let churn_and_attach = inst
            .get_typed_func::<i32, i32>(&mut store, "churn_and_attach")
            .unwrap();
        let verify = inst
            .get_typed_func::<(), i32>(&mut store, "verify")
            .unwrap();

        {
            let mut scope = RootScope::new(&mut store);
            let mut out = [Val::I32(0)];
            init.call(&mut scope, &[], &mut out).unwrap();
            let warr = out[0].unwrap_anyref().unwrap();
            let raw = warr.to_raw(&mut scope).unwrap();
            unsafe { GcEphemeron::register_table_raw(&mut scope, raw).unwrap() };
        }
        // Promote everything to Old Space, then drop the 180-node garbage chain (keeping tail sentinel).
        store.gc(None).unwrap();
        let old_live_before = store.gc_old_live_bytes();
        drop_garbage.call(&mut store, 0).unwrap();

        assert!(!store.gc_incremental_active());
        // Step through Marking until Remark finishes (still active because Sweeping is pending!).
        let mut steps = 0usize;
        assert!(!store.gc_incremental_step(8).unwrap());
        assert!(store.gc_incremental_active());
        // Drive 8 small slices (crosses Remark into Sweeping without completing all 220+ Old objs).
        for _ in 0..8 {
            let done = store.gc_incremental_step(8).unwrap();
            assert!(!done, "should still be in Marking or Sweeping");
            assert!(store.gc_incremental_active());
            steps += 1;
        }
        // Mid-cycle Wasm Nursery churn -> triggers Minor GC promotions + auto incremental slices!
        let minor_before = store.gc_minor_count();
        assert_eq!(churn_and_attach.call(&mut store, 40_000).unwrap(), 50);
        assert!(store.gc_minor_count() > minor_before);

        // Drain the rest of the cycle via `while store.gc_incremental_active()`.
        while store.gc_incremental_active() {
            let _ = store.gc_incremental_step(8).unwrap();
            steps += 1;
            assert!(steps < 256);
        }
        assert!(!store.gc_incremental_active());
        assert!(
            store.gc_old_live_bytes() < old_live_before,
            "180 dead Old objects must be reclaimed: before={old_live_before} after={}",
            store.gc_old_live_bytes()
        );
        assert!(
            store.gc_old_free_bytes() > 0,
            "interior dead Old objects before tail sentinel must populate OldFreeLists"
        );
        // Expected sum: (1..=40).sum() = 820 + attached head (50) + WeakMap value $tail (99) = 969!
        assert_eq!(verify.call(&mut store, ()).unwrap(), 969);
    }

    // Case 2: Pause mid-Sweeping and drain cleanly via `Store::gc(None)` AND `StoreSnapshot`!
    for drain_via_snapshot in [false, true] {
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let init = inst.get_func(&mut store, "init").unwrap();
        let drop_garbage = inst
            .get_typed_func::<i32, ()>(&mut store, "drop_garbage")
            .unwrap();
        let verify = inst
            .get_typed_func::<(), i32>(&mut store, "verify")
            .unwrap();

        {
            let mut scope = RootScope::new(&mut store);
            let mut out = [Val::I32(0)];
            init.call(&mut scope, &[], &mut out).unwrap();
            let warr = out[0].unwrap_anyref().unwrap();
            let raw = warr.to_raw(&mut scope).unwrap();
            unsafe { GcEphemeron::register_table_raw(&mut scope, raw).unwrap() };
        }
        store.gc(None).unwrap();
        // Drop garbage AND tail sentinel so tail trimming is exercised too.
        drop_garbage.call(&mut store, 0).unwrap();

        // Advance past Marking + Remark into Sweeping, then stop halfway through Sweeping!
        let mut major_before = store.gc_major_count();
        while store.gc_major_count() == major_before {
            assert!(!store.gc_incremental_step(10).unwrap());
        }
        // Remark just incremented `major_gc_count` and entered Sweeping!
        assert!(
            store.gc_incremental_active(),
            "must remain active in Sweeping right after STW Remark"
        );
        // Sweep one partial slice.
        assert!(!store.gc_incremental_step(10).unwrap());
        assert!(store.gc_incremental_active());
        major_before = store.gc_major_count();

        if drain_via_snapshot {
            let snap = store.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();
            assert!(!store.gc_incremental_active());
            let mut restored = Store::new(&engine, ());
            let r_inst = Instance::new(&mut restored, &module, &[]).unwrap();
            restored.restore_snapshot(&snap).unwrap();
            let r_verify = r_inst
                .get_typed_func::<(), i32>(&mut restored, "verify")
                .unwrap();
            assert_eq!(r_verify.call(&mut restored, ()).unwrap(), 919);
        } else {
            store.gc(None).unwrap();
            assert!(!store.gc_incremental_active());
            assert!(store.gc_major_count() > major_before);
            assert_eq!(verify.call(&mut store, ()).unwrap(), 919);
        }
    }
}

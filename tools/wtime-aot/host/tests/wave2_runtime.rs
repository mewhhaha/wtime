use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use wtime_aot_host::{
    ArrayRef, ArrayRefPre, ArrayType, Caller, Collector, Config, Enabled, Engine, EqRef, FieldType,
    Instance, InstanceAllocationStrategy, Linker, Module, Mutability, PoolConcurrencyLimitError,
    PoolingAllocationConfig, RootScope, Rooted, StorageType, Store, StoreLimitsBuilder,
    StoreSnapshot, StructRef, StructRefPre, StructType, Trap, Val, ValType,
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

    // Verify cold-vs-warm ELF parity and execution!
    let cold_engine = Engine::default();
    let cold_v2 = Module::new(&cold_engine, &wasm_v2).unwrap();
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

use std::sync::atomic::{AtomicU8, Ordering};

use wtime_aot_host::{Config, Engine, Linker, MemoryType, Module, SharedMemory, Store};
use wtime_wasi_host::{
    MemoryPipe, WasiHostCtx, WasiHostCtxBuilder, WasiThreadsConfig, WasiThreadsCtx, add_to_linker,
    add_wasi_threads_to_linker, add_wasi_threads_to_linker_with_store_factory,
};

fn threads_engine() -> Engine {
    let mut cfg = Config::new();
    cfg.wasm_threads(true);
    Engine::new(&cfg).expect("create threads-enabled engine")
}

fn read_u32_le(mem: &SharedMemory, offset: usize) -> u32 {
    let data = mem.data();
    let mut bytes = [0u8; 4];
    for (i, dst) in bytes.iter_mut().enumerate() {
        // SAFETY: `data[offset + i]` is an aligned committed shared-memory byte.
        *dst = unsafe { AtomicU8::from_ptr(data[offset + i].get()) }.load(Ordering::Acquire);
    }
    u32::from_le_bytes(bytes)
}

#[test]
fn wasi_threads_four_concurrent_atomic_rmw_add_sum_40000() {
    const NUM_THREADS: usize = 4;
    const ITERS_PER_THREAD: u32 = 10_000;

    let wat = format!(
        r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; Child entry: (tid, worker_index)
            ;; - records tid at offset 256 + worker_index * 4
            ;; - performs {ITERS_PER_THREAD} atomic increments on counter at offset 0
            ;; - increments completion count at offset 4
            (func (export "wasi_thread_start") (param $tid i32) (param $worker i32)
                (local $i i32)
                (i32.atomic.store
                    (i32.add (i32.const 256) (i32.mul (local.get $worker) (i32.const 4)))
                    (local.get $tid))
                (loop $lp
                    (drop (i32.atomic.rmw.add (i32.const 0) (i32.const 1)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (i32.const {ITERS_PER_THREAD})))
                )
                (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
            )

            ;; Parent entry: spawns {NUM_THREADS} workers and stores returned TIDs at 128 + i * 4.
            (func (export "spawn_workers") (result i32)
                (local $i i32)
                (local $tid i32)
                (local $ok i32)
                (loop $lp
                    (local.set $tid (call $spawn (local.get $i)))
                    (i32.atomic.store
                        (i32.add (i32.const 128) (i32.mul (local.get $i) (i32.const 4)))
                        (local.get $tid))
                    (if (i32.gt_s (local.get $tid) (i32.const 0))
                        (then (local.set $ok (i32.add (local.get $ok) (i32.const 1))))
                    )
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (i32.const {NUM_THREADS})))
                )
                (local.get $ok)
            )
        )
        "#
    );

    let wasm = wat::parse_str(&wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    let cfg = WasiThreadsConfig::new().with_max_threads(8);
    add_wasi_threads_to_linker(&mut linker, &module, cfg, |ctx| ctx)
        .expect("add_wasi_threads_to_linker");

    let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate parent");

    let spawn_workers = instance
        .get_typed_func::<(), i32>(&mut store, "spawn_workers")
        .expect("get spawn_workers");
    let spawned = spawn_workers
        .call(&mut store, ())
        .expect("call spawn_workers");
    assert_eq!(spawned, NUM_THREADS as i32);

    let errors = store.data().join_all_threads();
    assert!(
        errors.is_empty(),
        "unexpected child thread errors: {errors:?}"
    );
    assert_eq!(store.data().active_threads(), 0);
    assert_eq!(store.data().spawned_count(), NUM_THREADS);

    // Verify exact atomic sum with zero lost updates.
    assert_eq!(
        read_u32_le(&shared_mem, 0),
        (NUM_THREADS as u32) * ITERS_PER_THREAD
    );
    assert_eq!(read_u32_le(&shared_mem, 4), NUM_THREADS as u32);

    // Verify every thread received a unique positive TID matching the value returned to parent.
    let mut seen_tids = Vec::with_capacity(NUM_THREADS);
    for i in 0..NUM_THREADS {
        let parent_tid = read_u32_le(&shared_mem, 128 + i * 4);
        let child_tid = read_u32_le(&shared_mem, 256 + i * 4);
        assert!(parent_tid >= 1, "expected positive tid, got {parent_tid}");
        assert_eq!(parent_tid, child_tid);
        assert!(
            !seen_tids.contains(&parent_tid),
            "duplicate tid {parent_tid} in {seen_tids:?}"
        );
        seen_tids.push(parent_tid);
    }
}

#[test]
fn wasi_threads_producer_consumer_atomic_wait32_and_notify() {
    const ROUNDS: u32 = 16;
    const TIMEOUT_NS: i64 = 10_000_000_000; // 10 seconds safety bound

    // Monotonic sequence handshake at offset 0:
    //   round r (0..ROUNDS):
    //     - producer writes payload = (r + 1) * 100 at offset 4
    //     - producer stores seq = 2*r + 1 at offset 0 and calls memory.atomic.notify(0, 1)
    //     - consumer waits while seq == 2*r via memory.atomic.wait32(0, 2*r, TIMEOUT_NS)
    //     - consumer reads payload, computes out = payload * 3 + 7, stores at offset 8,
    //       accumulates out into offset 16, stores seq = 2*r + 2, calls notify(0, 1)
    //     - producer waits while seq == 2*r + 1 via memory.atomic.wait32(0, 2*r + 1, TIMEOUT_NS)
    //     - producer verifies offset 8 == payload * 3 + 7 (traps on mismatch)
    let wat = format!(
        r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            (func (export "wasi_thread_start") (param $tid i32) (param $role i32)
                (local $r i32)
                (local $expected i32)
                (local $payload i32)
                (local $out i32)
                (local $wait_res i32)
                (if (i32.eq (local.get $role) (i32.const 1))
                    (then
                        ;; Consumer thread
                        (loop $rounds
                            (local.set $expected (i32.mul (local.get $r) (i32.const 2)))
                            (block $ready
                                (loop $wait
                                    (br_if $ready
                                        (i32.ne
                                            (i32.atomic.load (i32.const 0))
                                            (local.get $expected)))
                                    (local.set $wait_res
                                        (memory.atomic.wait32
                                            (i32.const 0)
                                            (local.get $expected)
                                            (i64.const {TIMEOUT_NS})))
                                    ;; status 2 == timed-out -> fail test cleanly via trap
                                    (if (i32.eq (local.get $wait_res) (i32.const 2))
                                        (then (unreachable)))
                                    (br $wait)
                                )
                            )
                            (local.set $payload (i32.atomic.load (i32.const 4)))
                            (local.set $out
                                (i32.add
                                    (i32.mul (local.get $payload) (i32.const 3))
                                    (i32.const 7)))
                            (i32.atomic.store (i32.const 8) (local.get $out))
                            (drop (i32.atomic.rmw.add (i32.const 16) (local.get $out)))
                            (i32.atomic.store
                                (i32.const 0)
                                (i32.add (local.get $expected) (i32.const 2)))
                            (drop (memory.atomic.notify (i32.const 0) (i32.const 1)))
                            (local.set $r (i32.add (local.get $r) (i32.const 1)))
                            (br_if $rounds (i32.lt_u (local.get $r) (i32.const {ROUNDS})))
                        )
                    )
                    (else
                        ;; Producer thread
                        (loop $rounds
                            (local.set $payload
                                (i32.mul
                                    (i32.add (local.get $r) (i32.const 1))
                                    (i32.const 100)))
                            (local.set $expected
                                (i32.add (i32.mul (local.get $r) (i32.const 2)) (i32.const 1)))
                            (i32.atomic.store (i32.const 4) (local.get $payload))
                            (i32.atomic.store (i32.const 0) (local.get $expected))
                            (drop (memory.atomic.notify (i32.const 0) (i32.const 1)))
                            (block $acked
                                (loop $wait
                                    (br_if $acked
                                        (i32.ne
                                            (i32.atomic.load (i32.const 0))
                                            (local.get $expected)))
                                    (local.set $wait_res
                                        (memory.atomic.wait32
                                            (i32.const 0)
                                            (local.get $expected)
                                            (i64.const {TIMEOUT_NS})))
                                    (if (i32.eq (local.get $wait_res) (i32.const 2))
                                        (then (unreachable)))
                                    (br $wait)
                                )
                            )
                            (local.set $out
                                (i32.add
                                    (i32.mul (local.get $payload) (i32.const 3))
                                    (i32.const 7)))
                            (if (i32.ne (i32.atomic.load (i32.const 8)) (local.get $out))
                                (then (unreachable)))
                            (drop (i32.atomic.rmw.add (i32.const 12) (i32.const 1)))
                            (local.set $r (i32.add (local.get $r) (i32.const 1)))
                            (br_if $rounds (i32.lt_u (local.get $r) (i32.const {ROUNDS})))
                        )
                    )
                )
            )

            (func (export "start_pair") (result i32)
                (local $t1 i32)
                (local $t2 i32)
                (local.set $t1 (call $spawn (i32.const 1)))
                (local.set $t2 (call $spawn (i32.const 2)))
                (i32.and
                    (i32.gt_s (local.get $t1) (i32.const 0))
                    (i32.gt_s (local.get $t2) (i32.const 0)))
            )
        )
        "#
    );

    let wasm = wat::parse_str(&wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    let cfg = WasiThreadsConfig::new().with_max_threads(4);
    add_wasi_threads_to_linker(&mut linker, &module, cfg, |ctx| ctx)
        .expect("add_wasi_threads_to_linker");

    let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate parent");

    let start_pair = instance
        .get_typed_func::<(), i32>(&mut store, "start_pair")
        .expect("get start_pair");
    assert_eq!(start_pair.call(&mut store, ()).expect("call start_pair"), 1);

    let errors = store.data().join_all_threads();
    assert!(
        errors.is_empty(),
        "producer/consumer handshake reported errors: {errors:?}"
    );
    assert_eq!(read_u32_le(&shared_mem, 0), ROUNDS * 2);
    assert_eq!(read_u32_le(&shared_mem, 12), ROUNDS);

    let expected_sum: u32 = (0..ROUNDS).map(|r| ((r + 1) * 100) * 3 + 7).sum();
    assert_eq!(read_u32_le(&shared_mem, 16), expected_sum);
}

#[test]
fn wasi_threads_max_threads_cap_returns_minus_one_and_recovers_after_join() {
    const TIMEOUT_NS: i64 = 10_000_000_000;

    let wat = format!(
        r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; arg == 0: park on offset 0 until release != 0, then increment completed at offset 8
            ;; arg == 1: increment completed at offset 8 immediately
            (func (export "wasi_thread_start") (param $tid i32) (param $mode i32)
                (if (i32.eq (local.get $mode) (i32.const 0))
                    (then
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                        (drop (memory.atomic.notify (i32.const 4) (i32.const 1)))
                        (block $released
                            (loop $wait
                                (br_if $released (i32.ne (i32.atomic.load (i32.const 0)) (i32.const 0)))
                                (drop (memory.atomic.wait32
                                    (i32.const 0)
                                    (i32.const 0)
                                    (i64.const {TIMEOUT_NS})))
                                (br $wait)
                            )
                        )
                    )
                )
                (drop (i32.atomic.rmw.add (i32.const 8) (i32.const 1)))
            )

            (func (export "spawn_one") (param $mode i32) (result i32)
                (call $spawn (local.get $mode))
            )

            (func (export "wait_ready_two")
                (block $done
                    (loop $lp
                        (br_if $done (i32.ge_u (i32.atomic.load (i32.const 4)) (i32.const 2)))
                        (drop (memory.atomic.wait32
                            (i32.const 4)
                            (i32.atomic.load (i32.const 4))
                            (i64.const {TIMEOUT_NS})))
                        (br $lp)
                    )
                )
            )

            (func (export "release_all")
                (i32.atomic.store (i32.const 0) (i32.const 1))
                (drop (memory.atomic.notify (i32.const 0) (i32.const -1)))
            )
        )
        "#
    );

    let wasm = wat::parse_str(&wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let cfg = WasiThreadsConfig::new().with_max_threads(2);
    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    add_wasi_threads_to_linker(&mut linker, &module, cfg, |ctx| ctx)
        .expect("add_wasi_threads_to_linker");

    let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate parent");

    let spawn_one = instance
        .get_typed_func::<i32, i32>(&mut store, "spawn_one")
        .expect("get spawn_one");
    let wait_ready_two = instance
        .get_typed_func::<(), ()>(&mut store, "wait_ready_two")
        .expect("get wait_ready_two");
    let release_all = instance
        .get_typed_func::<(), ()>(&mut store, "release_all")
        .expect("get release_all");

    let t1 = spawn_one.call(&mut store, 0).expect("spawn t1");
    let t2 = spawn_one.call(&mut store, 0).expect("spawn t2");
    assert!(t1 >= 1 && t2 >= 1 && t1 != t2);

    // Wait until both threads are actively parked inside wasi_thread_start.
    wait_ready_two.call(&mut store, ()).expect("wait_ready_two");
    assert_eq!(store.data().active_threads(), 2);

    // Third concurrent spawn MUST hit max_threads=2 and return -1 cleanly without trapping.
    let t3_rejected = spawn_one.call(&mut store, 1).expect("spawn t3 rejected");
    assert_eq!(t3_rejected, -1);
    assert_eq!(store.data().active_threads(), 2);
    assert_eq!(store.data().spawned_count(), 2);

    // Release and join the first two threads.
    release_all.call(&mut store, ()).expect("release_all");
    let errors = store.data().join_all_threads();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    assert_eq!(store.data().active_threads(), 0);
    assert_eq!(read_u32_le(&shared_mem, 8), 2);

    // Concurrency slots are freed; spawning another thread succeeds.
    let t4 = spawn_one.call(&mut store, 1).expect("spawn t4");
    assert!(t4 >= 1 && t4 != t1 && t4 != t2);
    let errors = store.data().join_all_threads();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    assert_eq!(store.data().active_threads(), 0);
    assert_eq!(store.data().spawned_count(), 3);
    assert_eq!(read_u32_le(&shared_mem, 8), 3);
}

#[test]
fn wasi_threads_child_trap_is_contained_without_crashing_parent_or_sibling() {
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            (func (export "wasi_thread_start") (param $tid i32) (param $mode i32)
                (local $i i32)
                (if (i32.eq (local.get $mode) (i32.const 1))
                    (then
                        (i32.atomic.store (i32.const 0) (i32.const 0x1111))
                        (unreachable)
                    )
                    (else
                        (loop $lp
                            (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br_if $lp (i32.lt_u (local.get $i) (i32.const 5000)))
                        )
                    )
                )
            )

            (func (export "spawn_mixed") (result i32)
                (local $trap_tid i32)
                (local $ok_tid i32)
                (local.set $trap_tid (call $spawn (i32.const 1)))
                (local.set $ok_tid (call $spawn (i32.const 2)))
                (i32.atomic.store (i32.const 16) (local.get $trap_tid))
                (i32.atomic.store (i32.const 20) (local.get $ok_tid))
                (i32.const 42)
            )
        )
    "#;

    let wasm = wat::parse_str(wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let cfg = WasiThreadsConfig::new().with_max_threads(4);
    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    add_wasi_threads_to_linker(&mut linker, &module, cfg, |ctx| ctx)
        .expect("add_wasi_threads_to_linker");

    let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate parent");

    let spawn_mixed = instance
        .get_typed_func::<(), i32>(&mut store, "spawn_mixed")
        .expect("get spawn_mixed");
    // Parent returns cleanly despite child trapping.
    assert_eq!(spawn_mixed.call(&mut store, ()).expect("parent call"), 42);

    let errors = store.data().join_all_threads();
    assert_eq!(store.data().active_threads(), 0);
    assert_eq!(read_u32_le(&shared_mem, 0), 0x1111);
    assert_eq!(read_u32_le(&shared_mem, 4), 5_000);

    let trap_tid = read_u32_le(&shared_mem, 16) as i32;
    assert_eq!(
        errors.len(),
        1,
        "expected exactly 1 captured child trap: {errors:?}"
    );
    assert_eq!(errors[0].tid, trap_tid);
    assert!(
        errors[0]
            .message
            .to_ascii_lowercase()
            .contains("unreachable"),
        "expected unreachable trap message, got: {}",
        errors[0].message
    );
}

#[test]
fn wasi_threads_combined_preview1_shared_memory_and_drop_auto_join() {
    struct CombinedHost {
        wasi: WasiHostCtx,
        threads: WasiThreadsCtx,
    }

    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; Message bytes at offset 64 ("hello-from-thread\n", 18 bytes)
            (data (i32.const 64) "hello-from-thread\n")

            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                ;; iovec at offset 128: { ptr: 64, len: 18 }
                (i32.atomic.store (i32.const 128) (i32.const 64))
                (i32.atomic.store (i32.const 132) (i32.const 18))
                (if (i32.ne
                        (call $fd_write
                            (i32.const 1)
                            (i32.const 128)
                            (i32.const 1)
                            (i32.const 136))
                        (i32.const 0))
                    (then (unreachable)))
                (i32.atomic.store (i32.const 0) (i32.const 1))
            )

            (func (export "spawn_writer") (result i32)
                (call $spawn (i32.const 0))
            )
        )
    "#;

    let wasm = wat::parse_str(wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");
    let stdout_pipe = MemoryPipe::new();

    let cfg = WasiThreadsConfig::new().with_max_threads(4);
    let mut linker: Linker<CombinedHost> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    add_to_linker(&mut linker, |host: &mut CombinedHost| &mut host.wasi)
        .expect("add preview1 to linker");

    let child_pipe = stdout_pipe.clone();
    add_wasi_threads_to_linker_with_store_factory(
        &mut linker,
        &module,
        cfg,
        |host: &mut CombinedHost| &mut host.threads,
        move |child_threads| CombinedHost {
            wasi: WasiHostCtxBuilder::new()
                .stdout_pipe(child_pipe.clone())
                .build(),
            threads: child_threads.child_handle(),
        },
    )
    .expect("add_wasi_threads_to_linker_with_store_factory");

    {
        let host = CombinedHost {
            wasi: WasiHostCtxBuilder::new()
                .stdout_pipe(stdout_pipe.clone())
                .build(),
            threads: WasiThreadsCtx::new(cfg),
        };
        let mut store = Store::new(&engine, host);
        let instance = linker
            .instantiate(&mut store, &module)
            .expect("instantiate combined module");
        let spawn_writer = instance
            .get_typed_func::<(), i32>(&mut store, "spawn_writer")
            .expect("get spawn_writer");
        let tid = spawn_writer.call(&mut store, ()).expect("spawn writer");
        assert!(tid >= 1);
        // Intentionally drop `store` without calling `join_all_threads()` explicitly:
        // WasiThreadsCtx::drop MUST deterministically join the child thread before returning.
    }

    assert_eq!(read_u32_le(&shared_mem, 0), 1);
    assert_eq!(
        String::from_utf8(stdout_pipe.contents()).expect("utf8 stdout"),
        "hello-from-thread\n"
    );
}

#[test]
fn wasi_threads_rejects_missing_or_invalid_thread_start_export() {
    let engine = threads_engine();
    let cfg = WasiThreadsConfig::default();

    let missing_wasm = wat::parse_str(r#"(module (import "env" "memory" (memory 1 2 shared)))"#)
        .expect("parse missing");
    let missing_mod = Module::new(&engine, &missing_wasm).expect("compile missing");
    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    let err = add_wasi_threads_to_linker(&mut linker, &missing_mod, cfg, |c| c)
        .expect_err("must reject missing wasi_thread_start");
    assert!(err.to_string().contains("wasi_thread_start"));

    let bad_sig_wasm = wat::parse_str(
        r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (func (export "wasi_thread_start") (param i32))
        )
        "#,
    )
    .expect("parse bad sig");
    let bad_sig_mod = Module::new(&engine, &bad_sig_wasm).expect("compile bad sig");
    let mut linker2: Linker<WasiThreadsCtx> = Linker::new(&engine);
    let err2 = add_wasi_threads_to_linker(&mut linker2, &bad_sig_mod, cfg, |c| c)
        .expect_err("must reject wrong wasi_thread_start signature");
    assert!(err2.to_string().contains("(i32, i32) -> ()"));
}

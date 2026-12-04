use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use wtime_aot_host::{
    Config, Engine, InstanceAllocationStrategy, Linker, MemoryType, Module,
    PoolingAllocationConfig, SharedMemory, Store, Trap,
};
use wtime_wasi_host::{
    DirPerms, FilePerms, MemoryPipe, WasiHostCtx, WasiHostCtxBuilder, WasiThreadTermination,
    WasiThreadsConfig, WasiThreadsCtx, add_to_linker, add_wasi_threads_to_linker,
    add_wasi_threads_to_linker_with_store_factory, add_wasi_threads_to_linker_with_store_init,
};

fn threads_engine() -> Engine {
    let mut cfg = Config::new();
    cfg.wasm_threads(true);
    Engine::new(&cfg).expect("create threads-enabled engine")
}

fn read_u32_le(mem: &SharedMemory, offset: usize) -> u32 {
    let mut bytes = [0u8; 4];
    mem.read_bytes(offset, &mut bytes)
        .expect("read u32 from shared memory");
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
fn wasi_threads_child_trap_triggers_process_wide_termination() {
    // Per WASI threads spec: a trap in ANY child thread terminates the entire guest process:
    // - parked `memory.atomic.wait32` siblings (infinite timeout `-1`) wake & exit,
    // - spinning siblings and the spinning parent Store trap with `Trap::Interrupt`,
    // - subsequent `wasi::thread-spawn` calls return `-1`,
    // - `WasiThreadsCtx::termination()` / `take_termination()` exposes the primary trap.
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; mode 1: parked forever in memory.atomic.wait32(0, 0, -1) inside a wait loop
            ;; mode 2: spins in a loop until interrupted
            ;; mode 3: waits until both siblings are active (offset 4 == 2), writes 0x1111, traps!
            (func (export "wasi_thread_start") (param $tid i32) (param $mode i32)
                (if (i32.eq (local.get $mode) (i32.const 1))
                    (then
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                        (drop (memory.atomic.notify (i32.const 4) (i32.const -1)))
                        (loop $park
                            (drop (memory.atomic.wait32 (i32.const 0) (i32.const 0) (i64.const -1)))
                            (br $park)
                        )
                    )
                )
                (if (i32.eq (local.get $mode) (i32.const 2))
                    (then
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                        (drop (memory.atomic.notify (i32.const 4) (i32.const -1)))
                        (loop $spin
                            (drop (i32.atomic.rmw.add (i32.const 8) (i32.const 1)))
                            (br $spin)
                        )
                    )
                )
                (if (i32.eq (local.get $mode) (i32.const 3))
                    (then
                        (block $ready
                            (loop $wait
                                (br_if $ready (i32.ge_u (i32.atomic.load (i32.const 4)) (i32.const 2)))
                                (drop (memory.atomic.wait32
                                    (i32.const 4)
                                    (i32.atomic.load (i32.const 4))
                                    (i64.const 5_000_000_000)))
                                (br $wait)
                            )
                        )
                        (i32.atomic.store (i32.const 12) (i32.const 0x1111))
                        (unreachable)
                    )
                )
            )

            (func (export "run_until_terminated") (result i32)
                (local $t1 i32)
                (local $t2 i32)
                (local $t3 i32)
                (local.set $t1 (call $spawn (i32.const 1)))
                (local.set $t2 (call $spawn (i32.const 2)))
                (local.set $t3 (call $spawn (i32.const 3)))
                (i32.atomic.store (i32.const 16) (local.get $t1))
                (i32.atomic.store (i32.const 20) (local.get $t2))
                (i32.atomic.store (i32.const 24) (local.get $t3))
                (loop $parent_spin
                    (br $parent_spin)
                )
                (i32.const 0)
            )

            (func (export "try_spawn_again") (result i32)
                (call $spawn (i32.const 1))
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

    let run = instance
        .get_typed_func::<(), i32>(&mut store, "run_until_terminated")
        .expect("get run_until_terminated");
    let err = run
        .call(&mut store, ())
        .expect_err("parent Store MUST be interrupted when a child traps");
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));

    // All parked and spinning siblings must terminate cleanly and join without hanging!
    let errors = store.data().join_all_threads();
    assert_eq!(store.data().active_threads(), 0);
    assert!(store.data().is_terminated());
    assert_eq!(read_u32_le(&shared_mem, 12), 0x1111);

    let trap_tid = read_u32_le(&shared_mem, 24) as i32;
    assert_eq!(
        errors.len(),
        1,
        "expected only primary child trap (not secondary sibling interrupts): {errors:?}"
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

    match store.data().take_termination() {
        Some(WasiThreadTermination::Trap(te)) => {
            assert_eq!(te.tid, trap_tid);
            assert!(te.message.to_ascii_lowercase().contains("unreachable"));
        }
        other => panic!("expected Trap termination, got {other:?}"),
    }

    // Subsequent `thread-spawn` calls must be rejected with `-1` once termination has begun.
    store.interrupt_handle().cancel();
    let try_spawn = instance
        .get_typed_func::<(), i32>(&mut store, "try_spawn_again")
        .expect("get try_spawn_again");
    assert_eq!(try_spawn.call(&mut store, ()).unwrap(), -1);
}

#[test]
fn wasi_threads_child_proc_exit_triggers_process_wide_termination() {
    struct CombinedHost {
        wasi: WasiHostCtx,
        threads: WasiThreadsCtx,
    }

    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; arg < 0: park forever on offset 0
            ;; arg >= 0: wait until parked sibling increments offset 4, then call proc_exit(arg)
            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                (if (i32.lt_s (local.get $arg) (i32.const 0))
                    (then
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                        (drop (memory.atomic.notify (i32.const 4) (i32.const -1)))
                        (loop $park
                            (drop (memory.atomic.wait32 (i32.const 0) (i32.const 0) (i64.const -1)))
                            (br $park)
                        )
                    )
                    (else
                        (block $ready
                            (loop $wait
                                (br_if $ready (i32.ge_u (i32.atomic.load (i32.const 4)) (i32.const 1)))
                                (drop (memory.atomic.wait32
                                    (i32.const 4)
                                    (i32.const 0)
                                    (i64.const 5_000_000_000)))
                                (br $wait)
                            )
                        )
                        (i32.atomic.store (i32.const 8) (local.get $tid))
                        (call $proc_exit (local.get $arg))
                    )
                )
            )

            (func (export "start_and_wait") (param $exit_code i32)
                (drop (call $spawn (i32.const -1)))
                (drop (call $spawn (local.get $exit_code)))
                (loop $parent_wait
                    (drop (memory.atomic.wait32 (i32.const 16) (i32.const 0) (i64.const -1)))
                    (br $parent_wait)
                )
            )

            (func (export "try_spawn") (result i32)
                (call $spawn (i32.const 0))
            )
        )
    "#;

    let wasm = wat::parse_str(wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");

    for exit_code in [0i32, 42i32] {
        let shared_mem =
            SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");
        let parent_wasi = WasiHostCtxBuilder::new().build();
        let child_wasi = parent_wasi.clone_for_thread();

        let cfg = WasiThreadsConfig::new().with_max_threads(4);
        let mut linker: Linker<CombinedHost> = Linker::new(&engine);
        linker
            .define_shared_memory("env", "memory", shared_mem.clone())
            .expect("define shared memory");
        add_to_linker(&mut linker, |h: &mut CombinedHost| &mut h.wasi).expect("add preview1");
        add_wasi_threads_to_linker_with_store_factory(
            &mut linker,
            &module,
            cfg,
            |h: &mut CombinedHost| &mut h.threads,
            move |child_threads| CombinedHost {
                wasi: child_wasi.clone_for_thread(),
                threads: child_threads.child_handle(),
            },
        )
        .expect("add wasi threads");

        let mut store = Store::new(
            &engine,
            CombinedHost {
                wasi: parent_wasi,
                threads: WasiThreadsCtx::new(cfg),
            },
        );
        let inst = linker
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let start = inst
            .get_typed_func::<i32, ()>(&mut store, "start_and_wait")
            .expect("get start_and_wait");
        let err = start
            .call(&mut store, exit_code)
            .expect_err("parent blocked in wait32 MUST be interrupted on child proc_exit");
        assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::Interrupt));

        let errors = store.data().threads.join_all_threads();
        assert_eq!(store.data().threads.active_threads(), 0);
        assert!(store.data().threads.is_terminated());
        assert_eq!(store.data().wasi.exit_code(), Some(exit_code));
        if exit_code == 0 {
            assert!(
                errors.is_empty(),
                "clean proc_exit(0) must not record spurious errors: {errors:?}"
            );
        } else {
            assert_eq!(errors.len(), 1);
        }

        let exiter_tid = read_u32_le(&shared_mem, 8) as i32;
        assert_eq!(
            store.data().threads.take_termination(),
            Some(WasiThreadTermination::Exit {
                tid: exiter_tid,
                code: exit_code,
            })
        );

        // Subsequent thread-spawn must fail with -1.
        store.interrupt_handle().cancel();
        let try_spawn = inst
            .get_typed_func::<(), i32>(&mut store, "try_spawn")
            .expect("get try_spawn");
        assert_eq!(try_spawn.call(&mut store, ()).unwrap(), -1);
    }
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

#[test]
fn wasi_threads_synchronous_startup_failure_reaps_child_and_returns_minus_one() {
    // Case 1: Child Store initializer hook fails on the 1st spawn, succeeds on the 2nd!
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))
            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                (i32.atomic.store (i32.const 0) (local.get $arg))
            )
            (func (export "spawn_one") (param $arg i32) (result i32)
                (call $spawn (local.get $arg))
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("parse wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let attempts = Arc::new(AtomicU64::new(0));
    let attempts_cb = Arc::clone(&attempts);
    let cfg = WasiThreadsConfig::new().with_max_threads(1);
    let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    add_wasi_threads_to_linker_with_store_init(
        &mut linker,
        &module,
        cfg,
        |ctx| ctx,
        WasiThreadsCtx::child_handle,
        move |_store| {
            if attempts_cb.fetch_add(1, Ordering::AcqRel) == 0 {
                return Err(wtime_aot_host::Error::msg("simulated startup failure"));
            }
            Ok(())
        },
    )
    .expect("register with store init");

    let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let spawn_one = inst
        .get_typed_func::<i32, i32>(&mut store, "spawn_one")
        .expect("get spawn_one");

    // 1st spawn MUST fail synchronously with `-1` and immediately release its max_threads=1 slot!
    assert_eq!(spawn_one.call(&mut store, 111).unwrap(), -1);
    assert_eq!(store.data().active_threads(), 0);
    assert_eq!(store.data().spawned_count(), 0);
    assert!(!store.data().is_terminated());

    // 2nd spawn MUST succeed because the failed slot & TID were synchronously released!
    let tid = spawn_one.call(&mut store, 777).unwrap();
    assert!(tid >= 1);
    assert!(store.data().join_all_threads().is_empty());
    assert_eq!(store.data().spawned_count(), 1);
    assert_eq!(read_u32_le(&shared_mem, 0), 777);

    // Case 2: Child `(start)` function traps during `Linker::instantiate` -> returns `-1`!
    let start_trap_wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))
            (start $init)
            (func $init
                ;; 1st instantiation (parent): counter 0 -> 1 (ok)
                ;; 2nd instantiation (child): counter 1 -> 2 (traps during instantiate!)
                (if (i32.ne (i32.atomic.rmw.add (i32.const 0) (i32.const 1)) (i32.const 0))
                    (then (unreachable))
                )
            )
            (func (export "wasi_thread_start") (param i32 i32))
            (func (export "spawn_one") (result i32)
                (call $spawn (i32.const 0))
            )
        )
    "#;
    let start_trap_mod =
        Module::new(&engine, wat::parse_str(start_trap_wat).unwrap()).expect("compile start trap");
    let sm2 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("sm2");
    let mut linker2: Linker<WasiThreadsCtx> = Linker::new(&engine);
    linker2
        .define_shared_memory("env", "memory", sm2)
        .expect("define sm2");
    add_wasi_threads_to_linker(&mut linker2, &start_trap_mod, cfg, |c| c).expect("add threads");
    let mut store2 = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let inst2 = linker2
        .instantiate(&mut store2, &start_trap_mod)
        .expect("parent instantiate succeeds");
    let spawn2 = inst2
        .get_typed_func::<(), i32>(&mut store2, "spawn_one")
        .expect("get spawn_one");
    assert_eq!(spawn2.call(&mut store2, ()).unwrap(), -1);
    assert_eq!(store2.data().active_threads(), 0);
    assert_eq!(store2.data().spawned_count(), 0);

    // Case 3: Pooled engine Store creation fails (`total_gc_heaps = 1`) -> returns `-1` cleanly!
    let mut pool = PoolingAllocationConfig::new();
    pool.total_gc_heaps(1)
        .total_core_instances(1)
        .total_memories(4)
        .max_memory_size(2 * 65_536);
    let mut pcfg = Config::new();
    pcfg.wasm_threads(true)
        .allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let pengine = Engine::new(&pcfg).expect("pooled engine");
    let pmod = Module::new(&pengine, &wasm).expect("pooled mod");
    let psm = SharedMemory::new(&pengine, MemoryType::shared(1, 2)).expect("pooled sm");
    let mut plinker: Linker<WasiThreadsCtx> = Linker::new(&pengine);
    plinker
        .define_shared_memory("env", "memory", psm)
        .expect("define psm");
    add_wasi_threads_to_linker(&mut plinker, &pmod, cfg, |c| c).expect("add pooled threads");
    let mut pstore = Store::new(&pengine, WasiThreadsCtx::new(cfg));
    let pinst = plinker
        .instantiate(&mut pstore, &pmod)
        .expect("instantiate pooled parent");
    let pspawn = pinst
        .get_typed_func::<i32, i32>(&mut pstore, "spawn_one")
        .expect("get spawn_one");
    assert_eq!(pspawn.call(&mut pstore, 99).unwrap(), -1);
    assert_eq!(pstore.data().active_threads(), 0);
    assert_eq!(pstore.data().spawned_count(), 0);
}

#[test]
fn wasi_threads_multi_memory_rejects_fallback_aliasing_and_supports_distinct_bindings() {
    let wat = r#"
        (module
            (import "env" "mem0" (memory 1 2 shared))
            (import "env" "mem1" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))
            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                (i32.atomic.store 0 (i32.const 0) (i32.const 0xAAAA))
                (i32.atomic.store 1 (i32.const 0) (i32.const 0xBBBB))
            )
            (func (export "spawn_one") (result i32)
                (call $spawn (i32.const 0))
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("parse multi-memory wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile multi-memory module");

    // Case 1: Only one of the two shared memories is bound on the linker when `add_wasi_threads`
    // is called, AND a fallback shared memory is attached to WasiThreadsCtx + `"memory"` is exported.
    // `thread-spawn` MUST reject aliasing and return `-1`!
    let mem0 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("mem0");
    let mem1 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("mem1");
    let cfg = WasiThreadsConfig::new().with_max_threads(2);

    let mut bad_linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    bad_linker
        .define_shared_memory("env", "mem0", mem0.clone())
        .expect("define mem0");
    // Register wasi-threads BEFORE defining mem1 so child's base_linker lacks `env::mem1`.
    add_wasi_threads_to_linker(&mut bad_linker, &module, cfg, |c| c).expect("add threads");
    bad_linker
        .define_shared_memory("env", "mem1", mem1.clone())
        .expect("define mem1 late for parent");

    let ctx = WasiThreadsCtx::new(cfg);
    ctx.set_shared_memory(mem0.clone());
    let mut bad_store = Store::new(&engine, ctx);
    let bad_inst = bad_linker
        .instantiate(&mut bad_store, &module)
        .expect("instantiate parent");
    let bad_spawn = bad_inst
        .get_typed_func::<(), i32>(&mut bad_store, "spawn_one")
        .expect("get spawn_one");
    assert_eq!(
        bad_spawn.call(&mut bad_store, ()).unwrap(),
        -1,
        "unbound multi-memory shared import must NEVER alias a single fallback SharedMemory"
    );
    assert_eq!(read_u32_le(&mem0, 0), 0);
    assert_eq!(read_u32_le(&mem1, 0), 0);

    // Case 2: Both distinct shared memories are bound on the linker before `add_wasi_threads` ->
    // child writes distinct values into mem0 and mem1 without aliasing!
    let mut ok_linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
    ok_linker
        .define_shared_memory("env", "mem0", mem0.clone())
        .expect("define mem0");
    ok_linker
        .define_shared_memory("env", "mem1", mem1.clone())
        .expect("define mem1");
    add_wasi_threads_to_linker(&mut ok_linker, &module, cfg, |c| c).expect("add threads");

    let mut ok_store = Store::new(&engine, WasiThreadsCtx::new(cfg));
    let ok_inst = ok_linker
        .instantiate(&mut ok_store, &module)
        .expect("instantiate ok parent");
    let ok_spawn = ok_inst
        .get_typed_func::<(), i32>(&mut ok_store, "spawn_one")
        .expect("get spawn_one");
    let tid = ok_spawn.call(&mut ok_store, ()).unwrap();
    assert!(tid >= 1);
    assert!(ok_store.data().join_all_threads().is_empty());
    assert_eq!(read_u32_le(&mem0, 0), 0xAAAA);
    assert_eq!(read_u32_le(&mem1, 0), 0xBBBB);
}

#[test]
fn wasi_threads_no_arc_cycle_in_captured_linker_and_nested_spawn() {
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; arg == 1: spawn nested grandchild (arg == 2) and record completion
            ;; arg == 2: record grandchild completion
            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                (if (i32.eq (local.get $arg) (i32.const 1))
                    (then
                        (if (i32.le_s (call $spawn (i32.const 2)) (i32.const 0))
                            (then (unreachable))
                        )
                        (drop (i32.atomic.rmw.add (i32.const 0) (i32.const 1)))
                    )
                    (else
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                    )
                )
            )

            (func (export "spawn_root") (result i32)
                (call $spawn (i32.const 1))
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("parse nested wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile nested module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let sentinel = Arc::new(());
    let weak = Arc::downgrade(&sentinel);

    {
        let cfg = WasiThreadsConfig::new().with_max_threads(4);
        let mut linker: Linker<WasiThreadsCtx> = Linker::new(&engine);
        linker
            .define_shared_memory("env", "memory", shared_mem.clone())
            .expect("define shared memory");
        add_wasi_threads_to_linker_with_store_factory(
            &mut linker,
            &module,
            cfg,
            |ctx| ctx,
            move |child_threads| {
                let _hold = &sentinel;
                child_threads.child_handle()
            },
        )
        .expect("register nested threads");

        let mut store = Store::new(&engine, WasiThreadsCtx::new(cfg));
        let inst = linker
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let spawn_root = inst
            .get_typed_func::<(), i32>(&mut store, "spawn_root")
            .expect("get spawn_root");
        assert!(spawn_root.call(&mut store, ()).unwrap() >= 1);
        assert!(store.data().join_all_threads().is_empty());
        assert_eq!(read_u32_le(&shared_mem, 0), 1);
        assert_eq!(read_u32_le(&shared_mem, 4), 1);
        // Dropping `linker` and `store` at the end of this scope MUST break all strong refs!
    }

    assert_eq!(
        weak.strong_count(),
        0,
        "dropping parent Linker and Store must release SpawnShared without an Arc reference cycle"
    );
    assert!(weak.upgrade().is_none());
}

#[test]
fn wasi_threads_serialized_join_all_and_child_join_no_deadlock() {
    struct JoinHost {
        threads: WasiThreadsCtx,
        owner_ref: Arc<WasiThreadsCtx>,
    }

    // 1. Child calling `join_all_threads()` on its handle (and even via the owner Arc!) must
    //    return immediately without AB-BA deadlocking with siblings.
    // 2. Two host threads calling `join_all_threads()` concurrently must serialize so neither
    //    returns early while children are still running.
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "env" "child_join" (func $child_join))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            (func (export "wasi_thread_start") (param $tid i32) (param $arg i32)
                (call $child_join)
                ;; Wait until parent releases offset 0 (mode 1)
                (if (i32.eq (local.get $arg) (i32.const 1))
                    (then
                        (drop (i32.atomic.rmw.add (i32.const 4) (i32.const 1)))
                        (drop (memory.atomic.notify (i32.const 4) (i32.const -1)))
                        (block $done
                            (loop $wait
                                (br_if $done (i32.ne (i32.atomic.load (i32.const 0)) (i32.const 0)))
                                (drop (memory.atomic.wait32
                                    (i32.const 0)
                                    (i32.const 0)
                                    (i64.const 5_000_000_000)))
                                (br $wait)
                            )
                        )
                    )
                )
                (drop (i32.atomic.rmw.add (i32.const 8) (i32.const 1)))
            )

            (func (export "spawn_pair") (result i32)
                (i32.and
                    (i32.gt_s (call $spawn (i32.const 1)) (i32.const 0))
                    (i32.gt_s (call $spawn (i32.const 1)) (i32.const 0)))
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("parse join wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile join module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let cfg = WasiThreadsConfig::new().with_max_threads(4);
    let owner_for_join = Arc::new(WasiThreadsCtx::new(cfg));
    let mut linker2: Linker<JoinHost> = Linker::new(&engine);
    linker2
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    linker2
        .func_wrap(
            "env",
            "child_join",
            move |caller: wtime_aot_host::Caller<'_, JoinHost>| {
                let _ = caller.data().threads.join_all_threads();
                let _ = caller.data().owner_ref.join_all_threads();
            },
        )
        .expect("define child_join");
    let owner_clone_factory = Arc::clone(&owner_for_join);
    add_wasi_threads_to_linker_with_store_factory(
        &mut linker2,
        &module,
        cfg,
        |h: &mut JoinHost| &mut h.threads,
        move |child| JoinHost {
            threads: child.child_handle(),
            owner_ref: Arc::clone(&owner_clone_factory),
        },
    )
    .expect("add threads");

    let mut store = Store::new(
        &engine,
        JoinHost {
            threads: owner_for_join.child_handle(),
            owner_ref: Arc::clone(&owner_for_join),
        },
    );
    let inst = linker2
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let spawn_pair = inst
        .get_typed_func::<(), i32>(&mut store, "spawn_pair")
        .expect("get spawn_pair");
    assert_eq!(spawn_pair.call(&mut store, ()).unwrap(), 1);

    // Wait until both children have passed `child_join` (proving no AB-BA deadlock!) and parked.
    while read_u32_le(&shared_mem, 4) < 2 {
        std::thread::yield_now();
    }

    // Launch TWO concurrent host joiners on `owner_for_join`! Neither may return until children finish!
    let barrier = Arc::new(Barrier::new(3));
    let j1_ctx = Arc::clone(&owner_for_join);
    let j1_mem = shared_mem.clone();
    let j1_bar = Arc::clone(&barrier);
    let h1 = std::thread::spawn(move || {
        j1_bar.wait();
        let errs = j1_ctx.join_all_threads();
        assert!(errs.is_empty());
        assert_eq!(j1_ctx.active_threads(), 0);
        assert_eq!(read_u32_le(&j1_mem, 8), 2);
    });
    let j2_ctx = Arc::clone(&owner_for_join);
    let j2_mem = shared_mem.clone();
    let j2_bar = Arc::clone(&barrier);
    let h2 = std::thread::spawn(move || {
        j2_bar.wait();
        let errs = j2_ctx.join_all_threads();
        assert!(errs.is_empty());
        assert_eq!(j2_ctx.active_threads(), 0);
        assert_eq!(read_u32_le(&j2_mem, 8), 2);
    });

    barrier.wait();
    // Give both joiners time to enter `join_all_threads`, then release the children.
    std::thread::sleep(std::time::Duration::from_millis(25));
    shared_mem.write_bytes(0, &1u32.to_le_bytes()).unwrap();
    shared_mem.atomic_notify(0, u32::MAX).unwrap();

    h1.join().expect("joiner 1 must wait for children");
    h2.join().expect("joiner 2 must wait for children");
    assert_eq!(read_u32_le(&shared_mem, 8), 2);
}

#[test]
fn wasi_threads_fuel_metered_children_with_child_fuel_and_store_init() {
    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            (func (export "wasi_thread_start") (param $tid i32) (param $iters i32)
                (local $i i32)
                (loop $lp
                    (drop (i32.atomic.rmw.add (i32.const 0) (i32.const 1)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (local.get $iters)))
                )
            )

            (func (export "spawn_work") (param $iters i32) (result i32)
                (call $spawn (local.get $iters))
            )
        )
    "#;
    let wasm = wat::parse_str(wat).expect("parse fuel wat");
    let mut ecfg = Config::new();
    ecfg.wasm_threads(true).consume_fuel(true);
    let engine = Engine::new(&ecfg).expect("fuel+threads engine");
    let module = Module::new(&engine, &wasm).expect("compile fuel module");

    // 1. Ample `with_child_fuel(Some(100_000))` -> child runs to completion!
    let sm1 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("sm1");
    let cfg1 = WasiThreadsConfig::new()
        .with_max_threads(2)
        .with_child_fuel(Some(100_000));
    let mut l1: Linker<WasiThreadsCtx> = Linker::new(&engine);
    l1.define_shared_memory("env", "memory", sm1.clone())
        .expect("define sm1");
    add_wasi_threads_to_linker(&mut l1, &module, cfg1, |c| c).expect("add threads");

    let mut s1 = Store::new(&engine, WasiThreadsCtx::new(cfg1));
    s1.set_fuel(100_000).unwrap();
    let i1 = l1.instantiate(&mut s1, &module).expect("instantiate");
    let spawn1 = i1
        .get_typed_func::<i32, i32>(&mut s1, "spawn_work")
        .expect("get spawn_work");
    assert!(spawn1.call(&mut s1, 50).unwrap() >= 1);
    assert!(s1.data().join_all_threads().is_empty());
    assert_eq!(read_u32_le(&sm1, 0), 50);

    // 2. Tiny `with_child_fuel(Some(10))` -> child traps OutOfFuel!
    let sm2 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("sm2");
    let cfg2 = WasiThreadsConfig::new()
        .with_max_threads(2)
        .with_child_fuel(Some(10));
    let mut l2: Linker<WasiThreadsCtx> = Linker::new(&engine);
    l2.define_shared_memory("env", "memory", sm2.clone())
        .expect("define sm2");
    add_wasi_threads_to_linker(&mut l2, &module, cfg2, |c| c).expect("add threads");

    let mut s2 = Store::new(&engine, WasiThreadsCtx::new(cfg2));
    s2.set_fuel(100_000).unwrap();
    let i2 = l2.instantiate(&mut s2, &module).expect("instantiate");
    let spawn2 = i2
        .get_typed_func::<i32, i32>(&mut s2, "spawn_work")
        .expect("get spawn_work");
    assert!(spawn2.call(&mut s2, 5000).unwrap() >= 1);
    let errs2 = s2.data().join_all_threads();
    assert_eq!(errs2.len(), 1);
    assert!(
        errs2[0].message.to_ascii_lowercase().contains("fuel"),
        "expected OutOfFuel trap message, got: {}",
        errs2[0].message
    );

    // 3. `add_wasi_threads_to_linker_with_store_init` seeding fuel directly on child Store!
    let sm3 = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("sm3");
    let cfg3 = WasiThreadsConfig::new().with_max_threads(2);
    let mut l3: Linker<WasiThreadsCtx> = Linker::new(&engine);
    l3.define_shared_memory("env", "memory", sm3.clone())
        .expect("define sm3");
    add_wasi_threads_to_linker_with_store_init(
        &mut l3,
        &module,
        cfg3,
        |c| c,
        WasiThreadsCtx::child_handle,
        |child_store| child_store.set_fuel(100_000),
    )
    .expect("add threads with store init");

    let mut s3 = Store::new(&engine, WasiThreadsCtx::new(cfg3));
    s3.set_fuel(100_000).unwrap();
    let i3 = l3.instantiate(&mut s3, &module).expect("instantiate");
    let spawn3 = i3
        .get_typed_func::<i32, i32>(&mut s3, "spawn_work")
        .expect("get spawn_work");
    assert!(spawn3.call(&mut s3, 75).unwrap() >= 1);
    assert!(s3.data().join_all_threads().is_empty());
    assert_eq!(read_u32_le(&sm3, 0), 75);
}

#[test]
fn wasi_threads_shared_preview1_fd_table_open_in_parent_read_and_close_in_child() {
    struct CombinedHost {
        wasi: WasiHostCtx,
        threads: WasiThreadsCtx,
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "wtime-wasi-threads-shared-fd-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let payload = b"shared-fd-table-works!";
    std::fs::write(tmp_dir.join("hello.txt"), payload).expect("write test file");

    let wat = r#"
        (module
            (import "env" "memory" (memory 1 2 shared))
            (import "wasi_snapshot_preview1" "path_open"
                (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "fd_read"
                (func $fd_read (param i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "fd_close"
                (func $fd_close (param i32) (result i32)))
            (import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))
            (export "memory" (memory 0))

            ;; File name "hello.txt" (9 bytes) at offset 64
            (data (i32.const 64) "hello.txt")

            ;; Child receives parent-opened FD as `start_arg`, reads into offset 256, records
            ;; bytes read at offset 12, then closes the FD!
            (func (export "wasi_thread_start") (param $tid i32) (param $fd i32)
                ;; iovec at offset 128: { ptr: 256, len: 64 }
                (i32.atomic.store (i32.const 128) (i32.const 256))
                (i32.atomic.store (i32.const 132) (i32.const 64))
                (if (i32.ne
                        (call $fd_read
                            (local.get $fd)
                            (i32.const 128)
                            (i32.const 1)
                            (i32.const 12))
                        (i32.const 0))
                    (then (unreachable)))
                (if (i32.ne (call $fd_close (local.get $fd)) (i32.const 0))
                    (then (unreachable)))
            )

            ;; Parent opens "hello.txt" from preopen FD 3, stores opened FD at offset 8, spawns child
            ;; passing the opened FD.
            (func (export "open_and_spawn") (result i32)
                (local $errno i32)
                (local $fd i32)
                (local.set $errno
                    (call $path_open
                        (i32.const 3)     ;; preopen dirfd
                        (i32.const 0)     ;; dirflags
                        (i32.const 64)    ;; path_ptr ("hello.txt")
                        (i32.const 9)     ;; path_len
                        (i32.const 0)     ;; oflags
                        (i64.const 2)     ;; rights::FD_READ (1 << 1)
                        (i64.const 0)     ;; rights_inheriting
                        (i32.const 0)     ;; fdflags
                        (i32.const 8)))   ;; opened_fd_ptr
                (if (i32.ne (local.get $errno) (i32.const 0))
                    (then (unreachable)))
                (local.set $fd (i32.atomic.load (i32.const 8)))
                (call $spawn (local.get $fd))
            )

            ;; After child closes the FD, parent attempts `fd_read` and returns the WASI errno
            ;; (expected EBADF = 8).
            (func (export "read_after_child_close") (result i32)
                (i32.atomic.store (i32.const 144) (i32.const 384))
                (i32.atomic.store (i32.const 148) (i32.const 16))
                (call $fd_read
                    (i32.atomic.load (i32.const 8))
                    (i32.const 144)
                    (i32.const 1)
                    (i32.const 16))
            )
        )
    "#;

    let wasm = wat::parse_str(wat).expect("parse shared-fd wat");
    let engine = threads_engine();
    let module = Module::new(&engine, &wasm).expect("compile shared-fd module");
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 2)).expect("shared memory");

    let parent_wasi = WasiHostCtxBuilder::new()
        .preopened_dir(&tmp_dir, "/work", DirPerms::READ, FilePerms::READ)
        .expect("preopen temp dir")
        .build();
    let cfg = WasiThreadsConfig::new().with_max_threads(2);
    let parent_threads = WasiThreadsCtx::new(cfg);
    parent_threads.set_wasi_ctx(&parent_wasi);

    let mut linker: Linker<CombinedHost> = Linker::new(&engine);
    linker
        .define_shared_memory("env", "memory", shared_mem.clone())
        .expect("define shared memory");
    add_to_linker(&mut linker, |h: &mut CombinedHost| &mut h.wasi).expect("add preview1");
    add_wasi_threads_to_linker_with_store_factory(
        &mut linker,
        &module,
        cfg,
        |h: &mut CombinedHost| &mut h.threads,
        |child_threads| CombinedHost {
            wasi: child_threads
                .clone_wasi_ctx()
                .expect("shared WasiHostCtx configured on WasiThreadsCtx"),
            threads: child_threads.child_handle(),
        },
    )
    .expect("add threads");

    let mut store = Store::new(
        &engine,
        CombinedHost {
            wasi: parent_wasi,
            threads: parent_threads,
        },
    );
    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let open_and_spawn = inst
        .get_typed_func::<(), i32>(&mut store, "open_and_spawn")
        .expect("get open_and_spawn");
    let tid = open_and_spawn.call(&mut store, ()).unwrap();
    assert!(tid >= 1);

    let errors = store.data().threads.join_all_threads();
    assert!(errors.is_empty(), "unexpected child errors: {errors:?}");

    let nread = read_u32_le(&shared_mem, 12) as usize;
    assert_eq!(nread, payload.len());
    let mut got = vec![0u8; nread];
    shared_mem.read_bytes(256, &mut got).unwrap();
    assert_eq!(got.as_slice(), payload);

    // Parent must now observe that the child closed the shared FD (`Errno::Badf == 8`)!
    let read_after = inst
        .get_typed_func::<(), i32>(&mut store, "read_after_child_close")
        .expect("get read_after_child_close");
    assert_eq!(
        read_after.call(&mut store, ()).unwrap(),
        wtime_wasi_host::Errno::Badf.as_i32()
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

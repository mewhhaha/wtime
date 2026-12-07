//! End-to-end native integration tests for Wasm `stack-switching` continuations and
//! `compact-import-section` modules through `wtime-aot-host`.

use wtime_aot_host::{
    AsContextMut, Config, ContRef, ContType, Engine, EqRef, ExnRef, FuncType, Global, GlobalType,
    HeapType, InstanceAllocationStrategy, Linker, Memory, MemoryType, Module,
    ModuleVersionStrategy, Mutability, OptLevel, PoolConcurrencyLimitError,
    PoolingAllocationConfig, RefType, RootScope, Rooted, Store, Trap, Val, ValType,
};

fn default_engine(opt: OptLevel) -> Engine {
    let mut cfg = Config::new();
    cfg.opt_level(opt);
    Engine::new(&cfg).expect("engine")
}

// =========================================================================
// 1. Basic `cont.new` + `resume` (scalar, multi-value, `v128`)
// =========================================================================

#[test]
fn cont_new_resume_scalar_multivalue_and_v128() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_scalar (func (param i32 i64) (result i64)))
          (type $c_scalar (cont $f_scalar))
          (type $f_multi  (func (param i32 f64) (result i32 i64 f64)))
          (type $c_multi  (cont $f_multi))
          (type $f_v128   (func (param v128 i32) (result v128 i32)))
          (type $c_v128   (cont $f_v128))

          (elem declare func $w_scalar $w_multi $w_v128)

          (func $w_scalar (type $f_scalar) (param $a i32) (param $b i64) (result i64)
            (i64.add (i64.extend_i32_s (local.get $a)) (i64.mul (local.get $b) (i64.const 10)))
          )

          (func $w_multi (type $f_multi) (param $x i32) (param $y f64) (result i32 i64 f64)
            (i32.add (local.get $x) (i32.const 7))
            (i64.mul (i64.extend_i32_s (local.get $x)) (i64.const 100))
            (f64.add (local.get $y) (f64.const 2.5))
          )

          (func $w_v128 (type $f_v128) (param $v v128) (param $k i32) (result v128 i32)
            (i32x4.add (local.get $v) (i32x4.splat (local.get $k)))
            (i32.mul (local.get $k) (i32.const 3))
          )

          (func (export "run_scalar") (param i32 i64) (result i64)
            (local.get 0)
            (local.get 1)
            (cont.new $c_scalar (ref.func $w_scalar))
            (resume $c_scalar)
          )

          (func (export "run_multi") (param i32 f64) (result i32 i64 f64)
            (local.get 0)
            (local.get 1)
            (cont.new $c_multi (ref.func $w_multi))
            (resume $c_multi)
          )

          (func (export "run_v128") (param i32 i32) (result i32 i32 i32 i32 i32)
            (local $vec v128)
            (local $tag i32)
            (i32x4.splat (local.get 0))
            (local.get 1)
            (cont.new $c_v128 (ref.func $w_v128))
            (resume $c_v128)
            (local.set $tag)
            (local.set $vec)
            (i32x4.extract_lane 0 (local.get $vec))
            (i32x4.extract_lane 1 (local.get $vec))
            (i32x4.extract_lane 2 (local.get $vec))
            (i32x4.extract_lane 3 (local.get $vec))
            (local.get $tag)
          )
        )
        "#,
    )
    .expect("parse wat");

    for opt in [OptLevel::None, OptLevel::Speed] {
        let engine = default_engine(opt);
        assert!(engine.get_wasm_features().stack_switching());
        let module = Module::new(&engine, &wasm).expect("compile");
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");

        let run_scalar = inst
            .get_typed_func::<(i32, i64), i64>(&mut store, "run_scalar")
            .unwrap();
        assert_eq!(run_scalar.call(&mut store, (5, 42)).unwrap(), 425);

        let run_multi = inst
            .get_typed_func::<(i32, f64), (i32, i64, f64)>(&mut store, "run_multi")
            .unwrap();
        let (r0, r1, r2) = run_multi.call(&mut store, (9, 1.25)).unwrap();
        assert_eq!((r0, r1), (16, 900));
        assert!((r2 - 3.75).abs() < 1e-12);

        let run_v128 = inst
            .get_typed_func::<(i32, i32), (i32, i32, i32, i32, i32)>(&mut store, "run_v128")
            .unwrap();
        assert_eq!(
            run_v128.call(&mut store, (10, 4)).unwrap(),
            (14, 14, 14, 14, 12)
        );
    }
}

// =========================================================================
// 2. `cont.bind` partial application (GC structs + chained bind + v128)
// =========================================================================

#[test]
fn cont_bind_chained_with_gc_structs_and_v128() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (type $f3 (func (param (ref $box) v128 i32 (ref $box)) (result i32)))
          (type $c3 (cont $f3))
          (type $f2 (func (param v128 i32 (ref $box)) (result i32)))
          (type $c2 (cont $f2))
          (type $f1 (func (param (ref $box)) (result i32)))
          (type $c1 (cont $f1))

          (import "env" "gc" (func $host_gc))
          (elem declare func $worker)

          (func $worker (type $f3)
            (param $b1 (ref $box)) (param $v v128) (param $k i32) (param $b2 (ref $box))
            (result i32)
            (i32.add
              (i32.add
                (struct.get $box 0 (local.get $b1))
                (struct.get $box 0 (local.get $b2)))
              (i32.add
                (i32x4.extract_lane 2 (local.get $v))
                (local.get $k)))
          )

          (func (export "run") (param $a i32) (param $b i32) (param $c i32) (param $d i32) (result i32)
            (local $k3 (ref null $c3))
            (local $k2 (ref null $c2))
            (local $k1 (ref null $c1))
            (local $box1 (ref $box))
            (local $box2 (ref $box))

            (local.set $box1 (struct.new $box (local.get $a)))
            (local.set $box2 (struct.new $box (local.get $d)))

            ;; Create k3, bind box1 -> k2, trigger full GC, bind (v128, c) -> k1, trigger full GC, resume(box2)!
            (local.set $k3 (cont.new $c3 (ref.func $worker)))
            (local.set $k2 (cont.bind $c3 $c2 (local.get $box1) (local.get $k3)))
            (call $host_gc)
            (local.set $k1
              (cont.bind $c2 $c1
                (i32x4.splat (local.get $b))
                (local.get $c)
                (local.get $k2)))
            (call $host_gc)
            (resume $c1 (local.get $box2) (local.get $k1))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "gc", |mut caller: wtime_aot_host::Caller<'_, ()>| {
            caller.gc(None).unwrap();
        })
        .unwrap();
    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let run = inst
        .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, (11, 22, 33, 44)).unwrap(), 110);
    assert!(store.gc_count() >= 2);
}

// =========================================================================
// 3. Coroutine generator (`suspend` + `resume` loop)
// =========================================================================

#[test]
fn coroutine_generator_multiple_yields_and_replies() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_gen (func (param i32) (result i32)))
          (type $c_gen (cont $f_gen))
          (type $f_rem (func (param i32) (result i32)))
          (type $c_rem (cont $f_rem))

          (tag $yield (param i32) (result i32))
          (elem declare func $gen)

          ;; Yields i = 1..=n, summing the replies returned by the driver.
          (func $gen (type $f_gen) (param $n i32) (result i32)
            (local $i i32)
            (local $sum i32)
            (local.set $i (i32.const 1))
            (loop $lp
              (if (i32.le_s (local.get $i) (local.get $n))
                (then
                  (local.set $sum
                    (i32.add
                      (local.get $sum)
                      (suspend $yield (local.get $i))))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $lp)
                )
              )
            )
            (local.get $sum)
          )

          (func (export "drive") (param $n i32) (result i32)
            (local $k (ref null $c_gen))
            (local $arg i32)
            (local $yielded i32)
            (local $seen i32)
            (local.set $k (cont.new $c_gen (ref.func $gen)))
            (local.set $arg (local.get $n))
            (loop $step (result i32)
              (block $on_yield (result i32 (ref $c_rem))
                (return
                  (i32.add
                    (local.get $seen)
                    (resume $c_gen (on $yield $on_yield)
                      (local.get $arg)
                      (local.get $k))))
              )
              (local.set $k)
              (local.set $yielded)
              (local.set $seen (i32.add (local.get $seen) (local.get $yielded)))
              ;; Reply with yielded * 10
              (local.set $arg (i32.mul (local.get $yielded) (i32.const 10)))
              (br $step)
            )
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let drive = inst
        .get_typed_func::<i32, i32>(&mut store, "drive")
        .unwrap();
    // For n = 10: seen = sum(1..=10) = 55; replies sum = 550; total = 605.
    assert_eq!(drive.call(&mut store, 10).unwrap(), 605);
    assert_eq!(drive.call(&mut store, 0).unwrap(), 0);
}

// =========================================================================
// 4. Nested `resume` bubbling (inner ignores `$outer`, outer handles & resumes)
// =========================================================================

#[test]
fn nested_resume_bubbling_inner_and_outer_tags() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))

          (tag $outer (param i32) (result i32))
          (tag $inner (param i32) (result i32))
          (elem declare func $leaf $middle)

          (func $leaf (type $f0) (result i32)
            (local $a i32)
            (local $b i32)
            ;; First suspend on $outer (bubbles past $middle's resume!)
            (local.set $a (suspend $outer (i32.const 10)))
            ;; Then suspend on $inner (handled by $middle's resume!)
            (local.set $b (suspend $inner (i32.const 20)))
            ;; Then suspend on $outer a second time!
            (i32.add
              (i32.add (local.get $a) (local.get $b))
              (suspend $outer (i32.const 30)))
          )

          (func $middle (type $f0) (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $got_inner (result i32 (ref $c1))
              (return
                (resume $c0 (on $inner $got_inner)
                  (cont.new $c0 (ref.func $leaf))))
            )
            (local.set $k)
            (local.set $v)
            ;; Resume leaf with $inner reply = v * 2 (40), still under $inner handler
            (resume $c1 (i32.mul (local.get $v) (i32.const 2)) (local.get $k))
          )

          (func (export "run") (result i32)
            (local $k1 (ref null $c1))
            (local $k2 (ref null $c1))
            (local $v1 i32)
            (local $v2 i32)
            (block $got_outer1 (result i32 (ref $c1))
              (return
                (resume $c0 (on $outer $got_outer1)
                  (cont.new $c0 (ref.func $middle))))
            )
            (local.set $k1)
            (local.set $v1)
            (block $got_outer2 (result i32 (ref $c1))
              ;; Resume bubbled continuation with v1 + 100 (110)
              (return
                (resume $c1 (on $outer $got_outer2)
                  (i32.add (local.get $v1) (i32.const 100))
                  (local.get $k1)))
            )
            (local.set $k2)
            (local.set $v2)
            ;; Resume second bubbled continuation with v2 + 1000 (1030)
            (resume $c1 (i32.add (local.get $v2) (i32.const 1000)) (local.get $k2))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
    // 110 + 40 + 1030 = 1180
    assert_eq!(run.call(&mut store, ()).unwrap(), 1180);
}

// =========================================================================
// 5. `resume_throw` & `resume_throw_ref` (caught, uncaught, and unstarted!)
// =========================================================================

#[test]
fn resume_throw_and_resume_throw_ref_caught_uncaught_and_unstarted() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))

          (tag $yield (result i32))
          (tag $boom (param i32))
          (global $entered (mut i32) (i32.const 0))

          (elem declare func $catcher $uncaught_worker $never_start)

          (func $catcher (type $f0) (result i32)
            (block $caught (result i32)
              (try_table (result i32) (catch $boom $caught)
                (i32.add (suspend $yield) (i32.const 1))
              )
              (return)
            )
            (i32.add (i32.const 1000))
          )

          (func $uncaught_worker (type $f0) (result i32)
            (drop (suspend $yield))
            (i32.const 999)
          )

          (func $never_start (type $f0) (result i32)
            (global.set $entered (i32.const 1))
            (i32.const 777)
          )

          (func (export "throw_caught") (param $code i32) (result i32)
            (local $k (ref null $c1))
            (block $on_yield (result (ref $c1))
              (return
                (resume $c0 (on $yield $on_yield)
                  (cont.new $c0 (ref.func $catcher))))
            )
            (local.set $k)
            (resume_throw $c1 $boom (local.get $code) (local.get $k))
          )

          (func (export "throw_ref_caught") (param $code i32) (result i32)
            (local $k (ref null $c1))
            (local $ex exnref)
            ;; Capture an exnref via catch_all_ref
            (block $got_ex (result exnref)
              (try_table (catch_all_ref $got_ex)
                (throw $boom (local.get $code))
              )
              (unreachable)
            )
            (local.set $ex)
            (block $on_yield (result (ref $c1))
              (return
                (resume $c0 (on $yield $on_yield)
                  (cont.new $c0 (ref.func $catcher))))
            )
            (local.set $k)
            (resume_throw_ref $c1 (local.get $ex) (local.get $k))
          )

          (func (export "throw_uncaught_caught_by_resumer") (param $code i32) (result i32)
            (local $k (ref null $c1))
            (block $on_yield (result (ref $c1))
              (return
                (resume $c0 (on $yield $on_yield)
                  (cont.new $c0 (ref.func $uncaught_worker))))
            )
            (local.set $k)
            (block $caught (result i32)
              (try_table (result i32) (catch $boom $caught)
                (resume_throw $c1 $boom (local.get $code) (local.get $k))
              )
              (return)
            )
            (i32.add (i32.const 5000))
          )

          (func (export "throw_escapes_to_host") (param $code i32) (result i32)
            (local $k (ref null $c1))
            (block $on_yield (result (ref $c1))
              (return
                (resume $c0 (on $yield $on_yield)
                  (cont.new $c0 (ref.func $uncaught_worker))))
            )
            (local.set $k)
            (resume_throw $c1 $boom (local.get $code) (local.get $k))
          )

          ;; Throwing into a freshly created (not yet started) continuation must NOT enter its body!
          (func (export "throw_unstarted") (param $code i32) (result i32)
            (global.set $entered (i32.const 0))
            (block $caught (result i32)
              (try_table (result i32) (catch $boom $caught)
                (resume_throw $c0 $boom
                  (local.get $code)
                  (cont.new $c0 (ref.func $never_start)))
              )
              (return)
            )
            (i32.add (i32.mul (global.get $entered) (i32.const 10000)))
          )

          (func (export "throw_ref_null") (result i32)
            (resume_throw_ref $c0
              (ref.null noexn)
              (cont.new $c0 (ref.func $never_start)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");

    let throw_caught = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_caught")
        .unwrap();
    assert_eq!(throw_caught.call(&mut store, 42).unwrap(), 1042);

    let throw_ref_caught = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_ref_caught")
        .unwrap();
    assert_eq!(throw_ref_caught.call(&mut store, 88).unwrap(), 1088);

    let throw_uncaught_outer = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_uncaught_caught_by_resumer")
        .unwrap();
    assert_eq!(throw_uncaught_outer.call(&mut store, 73).unwrap(), 5073);

    let throw_escapes = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_escapes_to_host")
        .unwrap();
    assert!(throw_escapes.call(&mut store, 19).is_err());
    let pending: Option<wtime_aot_host::Rooted<ExnRef>> = store.take_pending_exception();
    assert!(
        pending.is_some(),
        "uncaught resume_throw exception must be pending on Store"
    );

    let throw_unstarted = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_unstarted")
        .unwrap();
    assert_eq!(
        throw_unstarted.call(&mut store, 55).unwrap(),
        55,
        "unstarted continuation body must not execute on resume_throw"
    );

    let throw_ref_null = inst
        .get_typed_func::<(), i32>(&mut store, "throw_ref_null")
        .unwrap();
    let err = throw_ref_null.call(&mut store, ()).unwrap_err();
    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::NullReference),
        "resume_throw_ref with null exnref must trap NullReference, got {err:?}"
    );
}

// =========================================================================
// 6. `switch` ping-pong between two cooperative continuations (500 rounds!)
// =========================================================================

#[test]
fn switch_ping_pong_cooperative_continuations() {
    let wasm = wat::parse_str(
        r#"
        (module
          (rec
            (type $f_ping (func (param i32 (ref null $c_pong)) (result i32)))
            (type $c_ping (cont $f_ping))
            (type $f_pong (func (param i32 (ref null $c_ping)) (result i32)))
            (type $c_pong (cont $f_pong))
          )

          (tag $sw (result i32))
          (elem declare func $ping $pong)

          ;; Ping increments counter by 1 and switches to pong until counter >= 500.
          (func $ping (type $f_ping) (param $n i32) (param $peer (ref null $c_pong)) (result i32)
            (loop $lp
              (if (i32.ge_s (local.get $n) (i32.const 500))
                (then (return (local.get $n)))
              )
              (i32.add (local.get $n) (i32.const 1))
              (local.get $peer)
              (switch $c_pong $sw)
              (local.set $peer)
              (local.set $n)
              (br $lp)
            )
            (unreachable)
          )

          ;; Pong increments counter by 2 and switches back to ping until counter >= 500.
          (func $pong (type $f_pong) (param $n i32) (param $peer (ref null $c_ping)) (result i32)
            (loop $lp
              (if (i32.ge_s (local.get $n) (i32.const 500))
                (then (return (local.get $n)))
              )
              (i32.add (local.get $n) (i32.const 2))
              (local.get $peer)
              (switch $c_ping $sw)
              (local.set $peer)
              (local.set $n)
              (br $lp)
            )
            (unreachable)
          )

          (func (export "run") (param $start i32) (result i32)
            (local $kp (ref $c_ping))
            (local $kq (ref $c_pong))
            (local.set $kp (cont.new $c_ping (ref.func $ping)))
            (local.set $kq (cont.new $c_pong (ref.func $pong)))
            (resume $c_ping (on $sw switch)
              (local.get $start)
              (local.get $kq)
              (local.get $kp))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    // 0 -> 1 -> 3 -> 4 -> 6 -> ...: 167 cycles: 3*166 = 498 -> ping: 499 -> pong: 501!
    assert_eq!(run.call(&mut store, 0).unwrap(), 501);
}

// =========================================================================
// 7. Live WasmGC relocation across suspended continuation + bound args
//    (both standard Cheney Minor+Major GC AND incremental tri-color SATB GC!)
// =========================================================================

#[test]
fn gc_relocation_across_suspended_continuation_and_bound_args() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $node (struct (field (mut i32)) (field (mut i64))))
          (type $f_work (func (param (ref $node) i32) (result i32)))
          (type $c_work (cont $f_work))
          (type $f_bound (func (param i32) (result i32)))
          (type $c_bound (cont $f_bound))
          (type $f_rem (func (param (ref $node)) (result i32)))
          (type $c_rem (cont $f_rem))

          (import "env" "gc_and_churn" (func $gc_and_churn))
          (tag $pause (param (ref $node)) (result (ref $node)))
          (elem declare func $worker)

          ;; Escaping sink global so optimizer cannot scalar-replace struct allocations.
          (global $sink (mut (ref null $node)) (ref.null $node))

          (func $worker (type $f_work) (param $bound_node (ref $node)) (param $seed i32) (result i32)
            (local $local_a (ref $node))
            (local $local_b (ref $node))
            (local $resumed_node (ref $node))

            ;; Allocate two young GC structs on THIS continuation fiber stack!
            (local.set $local_a
              (struct.new $node
                (i32.add (local.get $seed) (i32.const 100))
                (i64.const 1000)))
            (local.set $local_b
              (struct.new $node
                (i32.add (local.get $seed) (i32.const 200))
                (i64.const 2000)))
            (global.set $sink (local.get $local_a))

            ;; Suspend while holding $bound_node, $local_a, and $local_b live on the fiber stack!
            (local.set $resumed_node (suspend $pause (local.get $local_b)))

            ;; Trigger GC AGAIN while active inside the resumed continuation fiber (with resumer paused)!
            (call $gc_and_churn)

            ;; Verify ALL FOUR structs survived intact after multiple Cheney Minor+Major relocations!
            (i32.add
              (i32.add
                (struct.get $node 0 (local.get $bound_node))
                (struct.get $node 0 (local.get $local_a)))
              (i32.add
                (struct.get $node 0 (local.get $local_b))
                (struct.get $node 0 (local.get $resumed_node))))
          )

          (func (export "run") (param $seed i32) (result i32)
            (local $resumer_box (ref $node))
            (local $bound_box (ref $node))
            (local $yielded_box (ref $node))
            (local $reply_box (ref $node))
            (local $k_raw (ref null $c_work))
            (local $k_bound (ref null $c_bound))
            (local $k_rem (ref null $c_rem))
            (local $work_sum i32)

            (local.set $resumer_box
              (struct.new $node (i32.add (local.get $seed) (i32.const 10)) (i64.const 77)))
            (local.set $bound_box
              (struct.new $node (i32.add (local.get $seed) (i32.const 20)) (i64.const 88)))
            (global.set $sink (local.get $resumer_box))

            ;; Bind $bound_box into $k_bound and force GC BEFORE starting the fiber!
            (local.set $k_raw (cont.new $c_work (ref.func $worker)))
            (local.set $k_bound (cont.bind $c_work $c_bound (local.get $bound_box) (local.get $k_raw)))
            (call $gc_and_churn)

            (block $on_pause (result (ref $node) (ref $c_rem))
              (return (resume $c_bound (on $pause $on_pause) (local.get $seed) (local.get $k_bound)))
            )
            (local.set $k_rem)
            (local.set $yielded_box)

            ;; Allocate reply_box, then force MULTIPLE Minor + Major GCs while $k_rem is SUSPENDED!
            (local.set $reply_box
              (struct.new $node (i32.add (local.get $seed) (i32.const 300)) (i64.const 3000)))
            (global.set $sink (ref.null $node))
            (call $gc_and_churn)
            (call $gc_and_churn)

            ;; Resume $k_rem with $reply_box, then verify $resumer_box & $yielded_box are also intact!
            (local.set $work_sum (resume $c_rem (local.get $reply_box) (local.get $k_rem)))
            (i32.add
              (local.get $work_sum)
              (i32.add
                (struct.get $node 0 (local.get $resumer_box))
                (struct.get $node 0 (local.get $yielded_box))))
          )
        )
        "#,
    )
    .expect("parse wat");

    for inc_gc in [false, true] {
        let mut cfg = Config::new();
        cfg.opt_level(OptLevel::Speed)
            .incremental_gc_marking(inc_gc)
            .incremental_gc_mark_slice_objects(4);
        let engine = Engine::new(&cfg).expect("engine");
        let module = Module::new(&engine, &wasm).expect("compile");
        let mut store = Store::new(&engine, ());
        let mut linker = Linker::new(&engine);
        linker
            .func_wrap(
                "env",
                "gc_and_churn",
                move |mut caller: wtime_aot_host::Caller<'_, ()>| {
                    if inc_gc {
                        let _ = caller.as_context_mut().gc_incremental_step(4).unwrap();
                        let _ = caller.as_context_mut().gc_incremental_step(1024).unwrap();
                    }
                    // Force full Cheney Major GC (moves surviving objects across semi-spaces!).
                    caller.gc(None).unwrap();
                },
            )
            .unwrap();
        let inst = linker
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        // seed = 5:
        //   bound_node = 25, local_a = 105, local_b = 205, reply_box = 305 -> work_sum = 640
        //   resumer_box = 15, yielded_box (= local_b) = 205
        //   total = 640 + 15 + 205 = 860!
        assert_eq!(
            run.call(&mut store, 5).unwrap(),
            860,
            "GC relocation across suspended continuation failed (inc_gc={inc_gc})"
        );
        assert!(store.gc_count() >= 4);
    }
}

// =========================================================================
// 8. Linearity traps, null traps, feature gate, snapshot rejection, & pooling
// =========================================================================

#[test]
fn linearity_and_null_and_unhandled_traps() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))

          (tag $t (result i32))
          (elem declare func $noop $one $susp)

          (func $noop (type $f0) (result i32) (i32.const 1))
          (func $one (type $f1) (param i32) (result i32) (local.get 0))
          (func $susp (type $f0) (result i32) (suspend $t))

          (func (export "resume_twice") (result i32)
            (local $k (ref null $c0))
            (local.set $k (cont.new $c0 (ref.func $noop)))
            (drop (resume $c0 (local.get $k)))
            (resume $c0 (local.get $k))
          )

          (func (export "cont_new_null") (result i32)
            (drop (cont.new $c0 (ref.null $f0)))
            (i32.const 0)
          )

          (func (export "cont_bind_null") (result i32)
            (drop (cont.bind $c1 $c0 (i32.const 1) (ref.null $c1)))
            (i32.const 0)
          )

          (func (export "cont_bind_consumed") (result i32)
            (local $k (ref null $c1))
            (local.set $k (cont.new $c1 (ref.func $one)))
            (drop (cont.bind $c1 $c0 (i32.const 1) (local.get $k)))
            (drop (cont.bind $c1 $c0 (i32.const 2) (local.get $k)))
            (i32.const 0)
          )

          (func (export "resume_null") (result i32)
            (resume $c0 (ref.null $c0))
          )

          (func (export "unhandled_suspend_top") (result i32)
            (suspend $t)
          )

          (func (export "unhandled_suspend_in_resume") (result i32)
            (resume $c0 (cont.new $c0 (ref.func $susp)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");

    let cases: [(&str, Trap); 7] = [
        ("resume_twice", Trap::ContinuationAlreadyConsumed),
        ("cont_new_null", Trap::NullReference),
        ("cont_bind_null", Trap::NullReference),
        ("cont_bind_consumed", Trap::ContinuationAlreadyConsumed),
        ("resume_null", Trap::NullReference),
        ("unhandled_suspend_top", Trap::UnhandledTag),
        ("unhandled_suspend_in_resume", Trap::UnhandledTag),
    ];
    for (name, expected_trap) in cases {
        let f = inst.get_typed_func::<(), i32>(&mut store, name).unwrap();
        let err = f.call(&mut store, ()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Trap>(),
            Some(&expected_trap),
            "case `{name}` expected trap {expected_trap:?}, got {err:?}"
        );
    }
}

#[test]
fn feature_gate_rejects_new_and_deserialize_when_disabled() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f (func (result i32)))
          (type $c (cont $f))
          (elem declare func $w)
          (func $w (type $f) (result i32) (i32.const 7))
          (func (export "run") (result i32)
            (resume $c (cont.new $c (ref.func $w)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let mut cfg_on = Config::new();
    cfg_on.wasm_stack_switching(true);
    let engine_on = Engine::new(&cfg_on).unwrap();
    assert!(engine_on.get_wasm_features().stack_switching());

    let mut cfg_off = Config::new();
    cfg_off.wasm_stack_switching(false);
    let engine_off = Engine::new(&cfg_off).unwrap();
    assert!(!engine_off.get_wasm_features().stack_switching());
    assert_ne!(
        engine_on.precompile_compatibility_hash(),
        engine_off.precompile_compatibility_hash(),
        "wasm_stack_switching must affect precompile_compatibility_hash"
    );

    // 1. `Module::new` rejected when `wasm_stack_switching(false)`.
    assert!(
        Module::new(&engine_off, &wasm).is_err(),
        "Module::new must reject continuations when wasm_stack_switching(false)"
    );

    // 2. `Module::deserialize` rejected when `wasm_stack_switching(false)` (default versioning).
    let module_on = Module::new(&engine_on, &wasm).unwrap();
    let serialized = module_on.serialize().unwrap();
    assert!(
        unsafe { Module::deserialize(&engine_off, &serialized) }.is_err(),
        "Module::deserialize must reject continuations when wasm_stack_switching(false)"
    );

    // 3. Even with `ModuleVersionStrategy::None`, metadata gate in `from_loaded_so` still rejects!
    let mut cfg_on_none = Config::new();
    cfg_on_none
        .wasm_stack_switching(true)
        .module_version(ModuleVersionStrategy::None)
        .unwrap();
    let engine_on_none = Engine::new(&cfg_on_none).unwrap();
    let serialized_none = Module::new(&engine_on_none, &wasm)
        .unwrap()
        .serialize()
        .unwrap();

    let mut cfg_off_none = Config::new();
    cfg_off_none
        .wasm_stack_switching(false)
        .module_version(ModuleVersionStrategy::None)
        .unwrap();
    let engine_off_none = Engine::new(&cfg_off_none).unwrap();
    assert!(
        unsafe { Module::deserialize(&engine_off_none, &serialized_none) }.is_err(),
        "Module::deserialize with ModuleVersionStrategy::None must still reject uses_continuations"
    );

    // 4. Verify `ContType` canonical API works on `engine_on`.
    let ft = FuncType::new(&engine_on, [ValType::I32], [ValType::I32]);
    let ct1 = ContType::new(&engine_on, &ft).unwrap();
    let ct2 = ContType::new(&engine_on, &ft).unwrap();
    assert_eq!(ct1, ct2);
    assert_eq!(ct1.func_type(), ft);
    let rt = RefType::new(true, HeapType::ConcreteCont(ct1.clone()));
    assert!(rt.matches(&RefType::CONTREF));
    assert!(RefType::new(false, HeapType::NoCont).matches(&rt));
}

#[test]
fn pooling_total_stacks_enforced_and_reclaimed_on_abandoned_drop_and_snapshot_guard() {
    // Module that suspends a nested 2-fiber continuation (consuming 2 fiber stacks!) and stores it
    // in a global WITHOUT resuming it, plus an entry that tries to nest 3 deep.
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))

          (tag $pause)
          (global $saved (mut (ref null $c0)) (ref.null $c0))
          (elem declare func $leaf $mid $deep)

          (func $leaf (type $f0) (result i32)
            (suspend $pause)
            (i32.const 42)
          )

          (func $mid (type $f0) (result i32)
            (resume $c0 (cont.new $c0 (ref.func $leaf)))
          )

          (func $deep (type $f0) (result i32)
            (resume $c0 (cont.new $c0 (ref.func $mid)))
          )

          ;; Captures a 2-fiber bubbled continuation into $saved and returns without resuming it!
          (func (export "park_two_fibers") (result i32)
            (block $on_pause (result (ref $c0))
              (return
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $mid))))
            )
            (global.set $saved)
            (i32.const 1)
          )

          ;; Resumes the parked 2-fiber continuation to completion (releasing both stacks!).
          (func (export "finish_parked") (result i32)
            (local $k (ref null $c0))
            (local.set $k (global.get $saved))
            (global.set $saved (ref.null $c0))
            (resume $c0 (local.get $k))
          )

          ;; Attempts to run 3 nested continuation fibers simultaneously (exceeds total_stacks = 2!).
          (func (export "exceed_three_fibers") (result i32)
            (resume $c0 (cont.new $c0 (ref.func $deep)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(2).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .async_stack_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("pooled engine");
    let module = Module::new(&engine, &wasm).expect("compile");

    // (a) Verify exceeding `total_stacks(2)` fails cleanly with `PoolConcurrencyLimitError`
    //     and leaks 0 active stacks!
    {
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let exceed = inst
            .get_typed_func::<(), i32>(&mut store, "exceed_three_fibers")
            .unwrap();
        let err = exceed.call(&mut store, ()).unwrap_err();
        assert!(
            err.downcast_ref::<PoolConcurrencyLimitError>().is_some(),
            "expected PoolConcurrencyLimitError, got {err:?}"
        );
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
    }

    // (b) Park 2 nested fibers, verify active_stacks == 2 and snapshot capture rejects,
    //     then finish them and verify active_stacks == 0 and snapshot capture succeeds!
    {
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let park = inst
            .get_typed_func::<(), i32>(&mut store, "park_two_fibers")
            .unwrap();
        let finish = inst
            .get_typed_func::<(), i32>(&mut store, "finish_parked")
            .unwrap();
        assert_eq!(park.call(&mut store, ()).unwrap(), 1);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 2);

        // Snapshot MUST fail while live suspended continuation fibers exist.
        let snap_err = store
            .capture_snapshot::<wtime_aot_host::OwnedRooted<wtime_aot_host::EqRef>>(&[])
            .err()
            .expect("snapshot must fail while suspended continuation exists");
        assert!(
            snap_err.to_string().contains("continuation"),
            "expected explicit continuation snapshot error, got: {snap_err}"
        );

        // Finish parked continuation -> both stacks return cleanly to pool!
        assert_eq!(finish.call(&mut store, ()).unwrap(), 42);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);

        // Now snapshot succeeds!
        let _snap = store
            .capture_snapshot::<wtime_aot_host::OwnedRooted<wtime_aot_host::EqRef>>(&[])
            .expect("snapshot after continuation completion");
    }

    // (c) Park 2 nested fibers and ABANDON the Store without ever resuming them ->
    //     `Store::drop` must cooperatively unwind & return ALL stacks (`active_stacks == 0`)!
    {
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let park = inst
            .get_typed_func::<(), i32>(&mut store, "park_two_fibers")
            .unwrap();
        assert_eq!(park.call(&mut store, ()).unwrap(), 1);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 2);
        drop(store);
    }
    assert_eq!(
        engine.pooling_allocator_metrics().unwrap().stacks(),
        0,
        "abandoned suspended continuation fibers must return to 0 active stacks on Store::drop"
    );
}

// =========================================================================
// 9. `compact-import-section` (`0x7e` shared-kind + `0x7f` mixed-kind)
// =========================================================================

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn enc_str(out: &mut Vec<u8>, s: &str) {
    leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.push(id);
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

fn build_compact_import_wasm() -> Vec<u8> {
    // Type 0: (func (param i32) (result i32))
    let ty_sec = section(1, &[1, 0x60, 1, 0x7f, 1, 0x7f]);

    // Compact import section:
    //   Group 1 (`0x7e` shared-kind): module "env", funcs ("f0", "f1") of type 0
    //   Group 2 (`0x7f` mixed-kind):  module "host", func "f2" (type 0), global "g0" (i32 immut), mem "m0" (min 1)
    let mut imp = Vec::new();
    leb_u32(&mut imp, 2);
    enc_str(&mut imp, "env");
    enc_str(&mut imp, "");
    imp.push(0x7e);
    imp.extend_from_slice(&[0x00, 0x00]); // func type 0
    leb_u32(&mut imp, 2);
    enc_str(&mut imp, "f0");
    enc_str(&mut imp, "f1");

    enc_str(&mut imp, "host");
    enc_str(&mut imp, "");
    imp.push(0x7f);
    leb_u32(&mut imp, 3);
    enc_str(&mut imp, "f2");
    imp.extend_from_slice(&[0x00, 0x00]); // func type 0
    enc_str(&mut imp, "g0");
    imp.extend_from_slice(&[0x03, 0x7f, 0x00]); // global i32 immut
    enc_str(&mut imp, "m0");
    imp.extend_from_slice(&[0x02, 0x00, 0x01]); // memory min=1

    let fn_sec = section(3, &[1, 0]);
    let mut exp = Vec::new();
    leb_u32(&mut exp, 1);
    enc_str(&mut exp, "run");
    exp.push(0x00);
    leb_u32(&mut exp, 3);
    let exp_sec = section(7, &exp);

    // Body of func 3: f0(x) + f1(x) + f2(x) + g0 + i32.load(0)
    let insns: &[u8] = &[
        0x00, // 0 local decls
        0x20, 0, 0x10, 0, // call f0
        0x20, 0, 0x10, 1,    // call f1
        0x6a, // i32.add
        0x20, 0, 0x10, 2,    // call f2
        0x6a, // i32.add
        0x23, 0,    // global.get 0
        0x6a, // i32.add
        0x41, 0, 0x28, 2, 0,    // i32.load align=2 off=0
        0x6a, // i32.add
        0x0b, // end
    ];
    let mut code = Vec::new();
    leb_u32(&mut code, 1);
    leb_u32(&mut code, insns.len() as u32);
    code.extend_from_slice(insns);
    let code_sec = section(10, &code);

    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    wasm.extend_from_slice(&ty_sec);
    wasm.extend_from_slice(&section(2, &imp));
    wasm.extend_from_slice(&fn_sec);
    wasm.extend_from_slice(&exp_sec);
    wasm.extend_from_slice(&code_sec);
    wasm
}

#[test]
fn compact_import_section_compiles_and_runs_natively() {
    let wasm = build_compact_import_wasm();
    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile compact-import module");
    assert_eq!(module.imports().len(), 5);

    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "f0", |x: i32| x + 1)
        .unwrap()
        .func_wrap("env", "f1", |x: i32| x * 2)
        .unwrap()
        .func_wrap("host", "f2", |x: i32| x * 3)
        .unwrap();
    let g0 = Global::new(
        &mut store,
        GlobalType::new(ValType::I32, Mutability::Const),
        Val::I32(100),
    )
    .unwrap();
    let m0 = Memory::new(&mut store, MemoryType::new(1, None)).unwrap();
    m0.write(&mut store, 0, &50i32.to_le_bytes()).unwrap();
    linker.define(&store, "host", "g0", g0).unwrap();
    linker.define(&store, "host", "m0", m0).unwrap();

    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate compact-import module");
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    // x = 7: f0(7)=8 + f1(7)=14 + f2(7)=21 + g0=100 + mem[0]=50 = 193!
    assert_eq!(run.call(&mut store, 7).unwrap(), 193);
}

#[test]
fn suspend_skips_switch_prompt_switch_bubbles_and_switch_traps() {
    let wasm = wat::parse_str(
        r#"
        (module
          (rec
            (type $f_a (func (param i32 (ref null $c_b)) (result i32)))
            (type $c_a (cont $f_a))
            (type $f_b (func (param i32 (ref null $c_a)) (result i32)))
            (type $c_b (cont $f_b))
          )
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))

          (tag $t (result i32))
          (tag $sw (result i32))
          (elem declare func $susp_t $mid_sw_t $leaf_switch $mid_no_sw $peer_b $noop_b)

          ;; 1. `suspend $t` skips inner `(on $t switch)` prompt and reaches outer `(on $t $lbl)`!
          (func $susp_t (type $f0) (result i32)
            (suspend $t)
          )
          (func $mid_sw_t (type $f0) (result i32)
            (resume $c0 (on $t switch) (cont.new $c0 (ref.func $susp_t)))
          )
          (func (export "suspend_skips_switch") (result i32)
            (local $k (ref null $c1))
            (block $got (result (ref $c1))
              (return (resume $c0 (on $t $got) (cont.new $c0 (ref.func $mid_sw_t))))
            )
            (local.set $k)
            (resume $c1 (i32.const 77) (local.get $k))
          )

          ;; 2. `switch $c_b $sw` bubbles past inner `resume` (without `$sw`) to outer `(on $sw switch)`!
          (func $leaf_switch (type $f_a) (param $x i32) (param $peer (ref null $c_b)) (result i32)
            (local $back_peer (ref null $c_b))
            (local $v i32)
            (i32.add (local.get $x) (i32.const 10))
            (local.get $peer)
            (switch $c_b $sw)
            (local.set $back_peer)
            (local.set $v)
            (i32.add (local.get $v) (i32.const 100))
          )
          (func $mid_no_sw (type $f_a) (param $x i32) (param $peer (ref null $c_b)) (result i32)
            (resume $c_a (local.get $x) (local.get $peer) (cont.new $c_a (ref.func $leaf_switch)))
          )
          (func $peer_b (type $f_b) (param $y i32) (param $back (ref null $c_a)) (result i32)
            (local $unused (ref null $c_a))
            (local $res i32)
            ;; Receive y = x + 10, switch back with y * 2!
            (i32.mul (local.get $y) (i32.const 2))
            (local.get $back)
            (switch $c_a $sw)
            (local.set $unused)
            (local.set $res)
            (local.get $res)
          )
          (func (export "switch_bubbles") (param $x i32) (result i32)
            (resume $c_a (on $sw switch)
              (local.get $x)
              (cont.new $c_b (ref.func $peer_b))
              (cont.new $c_a (ref.func $mid_no_sw)))
          )

          ;; 3. `switch` error traps: null target, consumed target, unhandled tag.
          (func $noop_b (type $f_b) (param i32 (ref null $c_a)) (result i32) (i32.const 0))
          (func (export "switch_null") (result i32)
            (resume $c_a (on $sw switch)
              (i32.const 1)
              (ref.null $c_b)
              (cont.new $c_a (ref.func $leaf_switch)))
          )
          (func (export "switch_consumed") (result i32)
            (local $kb (ref null $c_b))
            (local.set $kb (cont.new $c_b (ref.func $noop_b)))
            (drop (resume $c_b (i32.const 0) (ref.null $c_a) (local.get $kb)))
            (resume $c_a (on $sw switch)
              (i32.const 1)
              (local.get $kb)
              (cont.new $c_a (ref.func $leaf_switch)))
          )
          (func (export "switch_unhandled") (result i32)
            (resume $c_a
              (i32.const 1)
              (cont.new $c_b (ref.func $noop_b))
              (cont.new $c_a (ref.func $leaf_switch)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("instantiate");

    let skip = inst
        .get_typed_func::<(), i32>(&mut store, "suspend_skips_switch")
        .unwrap();
    assert_eq!(skip.call(&mut store, ()).unwrap(), 77);

    let bubble = inst
        .get_typed_func::<i32, i32>(&mut store, "switch_bubbles")
        .unwrap();
    // x=5 -> leaf sends 15 to peer_b -> peer_b sends 30 back -> leaf returns 130!
    assert_eq!(bubble.call(&mut store, 5).unwrap(), 130);

    for (name, expected) in [
        ("switch_null", Trap::NullReference),
        ("switch_consumed", Trap::ContinuationAlreadyConsumed),
        ("switch_unhandled", Trap::UnhandledTag),
    ] {
        let f = inst.get_typed_func::<(), i32>(&mut store, name).unwrap();
        let err = f.call(&mut store, ()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Trap>(),
            Some(&expected),
            "case `{name}` expected {expected:?}, got {err:?}"
        );
    }
}

#[test]
fn cont_bind_on_suspended_and_host_func_in_cont_new_and_gc_throw() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (type $f_host (func (param i32 i32) (result i32)))
          (type $c_host (cont $f_host))
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f2 (func (param (ref $box) i32) (result i32)))
          (type $c2 (cont $f2))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))

          (import "env" "host_add" (func $host_add (type $f_host)))
          (import "env" "gc" (func $gc))
          (tag $ask (result (ref $box) i32))
          (tag $ex_box (param (ref $box)))
          (elem declare func $host_add $susp_two $catch_box)

          (func $susp_two (type $f0) (result i32)
            (local $b (ref $box))
            (local $n i32)
            (suspend $ask)
            (local.set $n)
            (local.set $b)
            (i32.add (struct.get $box 0 (local.get $b)) (local.get $n))
          )

          (func (export "bind_suspended") (param $a i32) (param $b i32) (result i32)
            (local $k2 (ref null $c2))
            (local $k1 (ref null $c1))
            (block $on_ask (result (ref $c2))
              (return (resume $c0 (on $ask $on_ask) (cont.new $c0 (ref.func $susp_two))))
            )
            (local.set $k2)
            ;; Bind a GC struct onto the SUSPENDED continuation, force GC, then resume with i32!
            (local.set $k1
              (cont.bind $c2 $c1 (struct.new $box (local.get $a)) (local.get $k2)))
            (call $gc)
            (resume $c1 (local.get $b) (local.get $k1))
          )

          (func (export "host_cont") (param $x i32) (param $y i32) (result i32)
            (resume $c_host
              (local.get $x)
              (local.get $y)
              (cont.new $c_host (ref.func $host_add)))
          )

          (func $catch_box (type $f0) (result i32)
            (local $b (ref $box))
            (block $caught (result (ref $box))
              (try_table (result i32) (catch $ex_box $caught)
                (drop (suspend $ask))
                (drop)
                (i32.const 0)
              )
              (return)
            )
            (local.set $b)
            (call $gc)
            (struct.get $box 0 (local.get $b))
          )

          (func (export "throw_gc_box") (param $v i32) (result i32)
            (local $k2 (ref null $c2))
            (block $on_ask (result (ref $c2))
              (return (resume $c0 (on $ask $on_ask) (cont.new $c0 (ref.func $catch_box))))
            )
            (local.set $k2)
            (resume_throw $c2 $ex_box (struct.new $box (local.get $v)) (local.get $k2))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "host_add", |a: i32, b: i32| a * 10 + b)
        .unwrap()
        .func_wrap("env", "gc", |mut caller: wtime_aot_host::Caller<'_, ()>| {
            caller.gc(None).unwrap();
        })
        .unwrap();
    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");

    let bind_suspended = inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "bind_suspended")
        .unwrap();
    assert_eq!(bind_suspended.call(&mut store, (123, 45)).unwrap(), 168);

    let host_cont = inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "host_cont")
        .unwrap();
    assert_eq!(host_cont.call(&mut store, (7, 8)).unwrap(), 78);

    let throw_gc_box = inst
        .get_typed_func::<i32, i32>(&mut store, "throw_gc_box")
        .unwrap();
    assert_eq!(throw_gc_box.call(&mut store, 999).unwrap(), 999);
}

// =========================================================================
// 9. Remediation regression tests (Findings 1, 2, 7, 8)
// =========================================================================

#[test]
fn sync_host_callback_blocks_outer_suspend_switch_and_allows_nested_delimited_resume() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))
          (type $f_peer (func (param (ref null $c0)) (result i32)))
          (type $c_peer (cont $f_peer))

          (import "env" "reenter_suspend" (func $reenter_suspend (result i32)))
          (import "env" "reenter_switch" (func $reenter_switch (result i32)))
          (import "env" "reenter_nested" (func $reenter_nested (result i32)))
          (import "env" "reenter_other_store" (func $reenter_other_store (result i32)))

          (tag $outer (param i32) (result i32))
          (tag $inner (param i32) (result i32))
          (tag $sw (result i32))

          (elem declare func $peer $inner_ok $inner_leak $w_susp $w_sw $w_nested $w_xstore)

          (func $peer (type $f_peer) (param $back (ref null $c0)) (result i32)
            (i32.add (i32.const 100) (resume $c0 (local.get $back)))
          )

          (func $inner_ok (type $f0) (result i32)
            (i32.add (i32.const 3) (suspend $inner (i32.const 20)))
          )

          (func $inner_leak (type $f0) (result i32)
            (suspend $outer (i32.const 99))
          )

          (func (export "do_suspend_outer") (result i32)
            (suspend $outer (i32.const 11))
          )

          (func (export "do_switch_outer") (result i32)
            (switch $c_peer $sw (cont.new $c_peer (ref.func $peer)))
            (i32.const 0)
          )

          (func (export "do_nested_ok") (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $on_inner (result i32 (ref $c1))
              (return
                (resume $c0 (on $inner $on_inner)
                  (cont.new $c0 (ref.func $inner_ok))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c1 (i32.add (local.get $v) (i32.const 100)) (local.get $k))
          )

          (func (export "do_nested_outer_leak") (result i32)
            (block $on_inner (result i32 (ref $c1))
              (return
                (resume $c0 (on $inner $on_inner)
                  (cont.new $c0 (ref.func $inner_leak))))
            )
            (drop)
            (drop)
            (i32.const -1)
          )

          (func $w_susp (type $f0) (result i32)
            (local $host_res i32)
            (local.set $host_res (call $reenter_suspend))
            ;; After the sync host callback returns, outer continuation context MUST be restored!
            (i32.add (local.get $host_res) (suspend $outer (i32.const 5)))
          )

          (func $w_sw (type $f0) (result i32)
            (local $host_res i32)
            (local.set $host_res (call $reenter_switch))
            ;; After the sync host callback returns, outer switch handler MUST still work!
            (switch $c_peer $sw (cont.new $c_peer (ref.func $peer)))
            (i32.add (local.get $host_res) (i32.const 7))
          )

          (func $w_nested (type $f0) (result i32)
            (local $host_res i32)
            (local.set $host_res (call $reenter_nested))
            (i32.add (local.get $host_res) (suspend $outer (i32.const 9)))
          )

          (func $w_xstore (type $f0) (result i32)
            (local $host_res i32)
            (local.set $host_res (call $reenter_other_store))
            (i32.add (local.get $host_res) (suspend $outer (i32.const 4)))
          )

          (func (export "run_suspend_across_host") (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $on_outer (result i32 (ref $c1))
              (return
                (resume $c0 (on $outer $on_outer)
                  (cont.new $c0 (ref.func $w_susp))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c1 (i32.mul (local.get $v) (i32.const 10)) (local.get $k))
          )

          (func (export "run_switch_across_host") (result i32)
            (resume $c0 (on $sw switch) (cont.new $c0 (ref.func $w_sw)))
          )

          (func (export "run_nested_in_host") (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $on_outer (result i32 (ref $c1))
              (return
                (resume $c0 (on $outer $on_outer)
                  (cont.new $c0 (ref.func $w_nested))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c1 (i32.add (local.get $v) (i32.const 1)) (local.get $k))
          )

          (func (export "run_cross_store_in_host") (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $on_outer (result i32 (ref $c1))
              (return
                (resume $c0 (on $outer $on_outer)
                  (cont.new $c0 (ref.func $w_xstore))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c1 (i32.add (local.get $v) (i32.const 2)) (local.get $k))
          )
        )
        "#,
    )
    .expect("parse wat");

    // Helper module for cross-Store re-entry with no imports.
    let other_wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f1 (func (param i32) (result i32)))
          (type $c1 (cont $f1))
          (tag $t (param i32) (result i32))
          (elem declare func $inner)
          (func $inner (type $f0) (result i32) (i32.add (i32.const 1) (suspend $t (i32.const 40))))
          (func (export "suspend_raw") (result i32) (suspend $t (i32.const 1)))
          (func (export "nested_ok") (result i32)
            (local $k (ref null $c1))
            (local $v i32)
            (block $on_t (result i32 (ref $c1))
              (return (resume $c0 (on $t $on_t) (cont.new $c0 (ref.func $inner))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c1 (i32.add (local.get $v) (i32.const 2)) (local.get $k))
          )
        )
        "#,
    )
    .expect("parse other wat");

    struct HostState {
        do_suspend_outer: Option<wtime_aot_host::Func>,
        do_switch_outer: Option<wtime_aot_host::Func>,
        do_nested_ok: Option<wtime_aot_host::Func>,
        do_nested_outer_leak: Option<wtime_aot_host::Func>,
        other: Option<(Store<()>, wtime_aot_host::Func, wtime_aot_host::Func)>,
    }

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let other_module = Module::new(&engine, &other_wasm).expect("compile other");

    let mut other_store = Store::new(&engine, ());
    let other_inst = Linker::new(&engine)
        .instantiate(&mut other_store, &other_module)
        .expect("instantiate other");
    let other_suspend = other_inst
        .get_func(&mut other_store, "suspend_raw")
        .unwrap();
    let other_nested = other_inst.get_func(&mut other_store, "nested_ok").unwrap();

    let mut store = Store::new(
        &engine,
        HostState {
            do_suspend_outer: None,
            do_switch_outer: None,
            do_nested_ok: None,
            do_nested_outer_leak: None,
            other: Some((other_store, other_suspend, other_nested)),
        },
    );

    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "env",
            "reenter_suspend",
            |mut caller: wtime_aot_host::Caller<'_, HostState>| -> i32 {
                let f = caller.data().do_suspend_outer.unwrap();
                let mut out = [Val::I32(0)];
                let err = f
                    .call(&mut caller, &[], &mut out)
                    .expect_err("suspend across synchronous host callback must trap");
                assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::UnhandledTag));
                70
            },
        )
        .unwrap()
        .func_wrap(
            "env",
            "reenter_switch",
            |mut caller: wtime_aot_host::Caller<'_, HostState>| -> i32 {
                let f = caller.data().do_switch_outer.unwrap();
                let mut out = [Val::I32(0)];
                let err = f
                    .call(&mut caller, &[], &mut out)
                    .expect_err("switch across synchronous host callback must trap");
                assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::UnhandledTag));
                30
            },
        )
        .unwrap()
        .func_wrap(
            "env",
            "reenter_nested",
            |mut caller: wtime_aot_host::Caller<'_, HostState>| -> i32 {
                let ok_fn = caller.data().do_nested_ok.unwrap();
                let leak_fn = caller.data().do_nested_outer_leak.unwrap();
                let mut out = [Val::I32(0)];
                ok_fn
                    .call(&mut caller, &[], &mut out)
                    .expect("nested delimited resume+suspend inside host callback must succeed");
                assert_eq!(out[0].unwrap_i32(), 123);

                let err = leak_fn.call(&mut caller, &[], &mut out).expect_err(
                    "nested resume must NOT bubble unhandled tag past sync host callback",
                );
                assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::UnhandledTag));
                200
            },
        )
        .unwrap()
        .func_wrap(
            "env",
            "reenter_other_store",
            |mut caller: wtime_aot_host::Caller<'_, HostState>| -> i32 {
                let (other_store, other_suspend, other_nested) =
                    caller.data_mut().other.as_mut().unwrap();
                let mut out = [Val::I32(0)];
                let err = other_suspend
                    .call(&mut *other_store, &[], &mut out)
                    .expect_err("cross-Store suspend must trap unhandled tag");
                assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::UnhandledTag));

                other_nested
                    .call(&mut *other_store, &[], &mut out)
                    .expect("cross-Store delimited resume+suspend must succeed");
                out[0].unwrap_i32()
            },
        )
        .unwrap();

    let inst = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    store.data_mut().do_suspend_outer =
        Some(inst.get_func(&mut store, "do_suspend_outer").unwrap());
    store.data_mut().do_switch_outer = Some(inst.get_func(&mut store, "do_switch_outer").unwrap());
    store.data_mut().do_nested_ok = Some(inst.get_func(&mut store, "do_nested_ok").unwrap());
    store.data_mut().do_nested_outer_leak =
        Some(inst.get_func(&mut store, "do_nested_outer_leak").unwrap());

    let run_susp = inst
        .get_typed_func::<(), i32>(&mut store, "run_suspend_across_host")
        .unwrap();
    assert_eq!(run_susp.call(&mut store, ()).unwrap(), 70 + 50);

    let run_sw = inst
        .get_typed_func::<(), i32>(&mut store, "run_switch_across_host")
        .unwrap();
    // $w_sw returns 30 + 7 = 37; $peer returns 100 + 37 = 137.
    assert_eq!(run_sw.call(&mut store, ()).unwrap(), 137);

    let run_nested = inst
        .get_typed_func::<(), i32>(&mut store, "run_nested_in_host")
        .unwrap();
    assert_eq!(run_nested.call(&mut store, ()).unwrap(), 200 + 10);

    let run_xstore = inst
        .get_typed_func::<(), i32>(&mut store, "run_cross_store_in_host")
        .unwrap();
    // other_nested returns 43; outer suspend sends 4 -> handler returns 6 -> total 49.
    assert_eq!(run_xstore.call(&mut store, ()).unwrap(), 43 + 6);
}

#[test]
fn restore_snapshot_rejects_store_with_live_continuations_without_corrupting_state() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))

          (tag $pause)
          (global $saved (mut (ref null $c0)) (ref.null $c0))
          (global $counter (mut i32) (i32.const 10))
          (elem declare func $worker)

          (func $worker (type $f0) (result i32)
            (suspend $pause)
            (i32.const 42)
          )

          (func (export "set_counter") (param i32)
            (global.set $counter (local.get 0))
          )
          (func (export "get_counter") (result i32)
            (global.get $counter)
          )
          (func (export "make_box") (param i32) (result (ref $box))
            (struct.new $box (local.get 0))
          )
          (func (export "read_box") (param (ref $box)) (result i32)
            (struct.get $box 0 (local.get 0))
          )
          (func (export "park_cont") (result i32)
            (block $on_pause (result (ref $c0))
              (return
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $worker))))
            )
            (global.set $saved)
            (i32.const 1)
          )
          (func (export "resume_cont") (result i32)
            (local $k (ref null $c0))
            (local.set $k (global.get $saved))
            (global.set $saved (ref.null $c0))
            (resume $c0 (local.get $k))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");

    // Capture a clean snapshot from `src` with counter = 999.
    let mut src = Store::new(&engine, ());
    let src_inst = Linker::new(&engine)
        .instantiate(&mut src, &module)
        .expect("instantiate src");
    src_inst
        .get_typed_func::<i32, ()>(&mut src, "set_counter")
        .unwrap()
        .call(&mut src, 999)
        .unwrap();
    let snap = src
        .capture_snapshot::<Rooted<EqRef>>(&[])
        .expect("capture clean snapshot");

    // On `dst`, create a live GC root AND park a live continuation.
    let mut dst = Store::new(&engine, ());
    let dst_inst = Linker::new(&engine)
        .instantiate(&mut dst, &module)
        .expect("instantiate dst");
    let make_box = dst_inst.get_func(&mut dst, "make_box").unwrap();
    let read_box = dst_inst.get_func(&mut dst, "read_box").unwrap();
    let park_cont = dst_inst
        .get_typed_func::<(), i32>(&mut dst, "park_cont")
        .unwrap();
    let resume_cont = dst_inst
        .get_typed_func::<(), i32>(&mut dst, "resume_cont")
        .unwrap();
    let get_counter = dst_inst
        .get_typed_func::<(), i32>(&mut dst, "get_counter")
        .unwrap();

    {
        let mut box_out = [Val::I32(0)];
        make_box
            .call(&mut dst, &[Val::I32(77)], &mut box_out)
            .unwrap();
        let boxed_val = box_out[0];
        assert_eq!(park_cont.call(&mut dst, ()).unwrap(), 1);

        // Restoring over a Store with live continuations MUST fail cleanly BEFORE mutating state or expiring roots!
        let err = dst
            .restore_snapshot(&snap)
            .expect_err("restore_snapshot must reject destination Store with live continuations");
        assert!(
            err.to_string().contains("continuation"),
            "unexpected restore error: {err}"
        );

        // Existing GC root must remain valid (not expired) and globals untouched!
        let mut read_out = [Val::I32(0)];
        read_box
            .call(&mut dst, &[boxed_val], &mut read_out)
            .expect("live Rooted handle must remain valid after rejected restore");
        assert_eq!(read_out[0].unwrap_i32(), 77);
        assert_eq!(get_counter.call(&mut dst, ()).unwrap(), 10);

        // The live continuation must still resume cleanly to completion!
        assert_eq!(resume_cont.call(&mut dst, ()).unwrap(), 42);
    }

    // Once the live continuation has completed, restoring the snapshot succeeds!
    dst.restore_snapshot(&snap)
        .expect("restore_snapshot should succeed after live continuations complete");
    assert_eq!(get_counter.call(&mut dst, ()).unwrap(), 999);
}

#[test]
fn host_contref_rejects_cross_store_and_allows_consumed_passthrough() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $holder (struct (field (mut (ref null $c0)))))

          (global $g (export "g") (mut (ref null $c0)) (ref.null $c0))
          (table $t (export "t") 2 (ref null $c0))
          (elem declare func $work)

          (func $work (type $f0) (result i32)
            (i32.const 42)
          )
          (func (export "make_cont") (result (ref $c0))
            (cont.new $c0 (ref.func $work))
          )
          (func (export "id_cont") (param (ref null $c0)) (result (ref null $c0))
            (local.get 0)
          )
          (func (export "run_cont") (param (ref null $c0)) (result i32)
            (resume $c0 (local.get 0))
          )
          (func (export "make_holder") (result (ref $holder))
            (struct.new $holder (ref.null $c0))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");

    let mut store_a = Store::new(&engine, ());
    let inst_a = Linker::new(&engine)
        .instantiate(&mut store_a, &module)
        .expect("instantiate a");
    let make_cont_a = inst_a.get_func(&mut store_a, "make_cont").unwrap();
    let id_cont_a = inst_a.get_func(&mut store_a, "id_cont").unwrap();
    let run_cont_a = inst_a.get_func(&mut store_a, "run_cont").unwrap();
    let make_holder_a = inst_a.get_func(&mut store_a, "make_holder").unwrap();
    let g_a = inst_a.get_global(&mut store_a, "g").unwrap();
    let t_a = inst_a.get_table(&mut store_a, "t").unwrap();

    let mut store_b = Store::new(&engine, ());
    let inst_b = Linker::new(&engine)
        .instantiate(&mut store_b, &module)
        .expect("instantiate b");
    let id_cont_b = inst_b.get_func(&mut store_b, "id_cont").unwrap();
    let make_holder_b = inst_b.get_func(&mut store_b, "make_holder").unwrap();
    let g_b = inst_b.get_global(&mut store_b, "g").unwrap();
    let t_b = inst_b.get_table(&mut store_b, "t").unwrap();

    // 1. Extract an opaque `ContRef` from Store A.
    let mut out = [Val::I32(0)];
    make_cont_a.call(&mut store_a, &[], &mut out).unwrap();
    let cr_a: ContRef = out[0]
        .contref()
        .expect("Val::ContRef")
        .expect("non-null ContRef");
    assert_ne!(cr_a.raw_handle(), 0);

    // 2. Store B MUST reject `cr_a` everywhere (Global::set, Table::set, Func::call, StructRef::set_field).
    assert!(
        g_b.set(&mut store_b, Val::from(cr_a)).is_err(),
        "cross-Store ContRef must be rejected by Global::set"
    );
    assert!(
        t_b.set(&mut store_b, 0, Val::from(cr_a)).is_err(),
        "cross-Store ContRef must be rejected by Table::set"
    );
    assert!(
        id_cont_b
            .call(&mut store_b, &[Val::from(cr_a)], &mut out)
            .is_err(),
        "cross-Store ContRef must be rejected by Func::call"
    );
    {
        let mut scope_b = RootScope::new(&mut store_b);
        make_holder_b.call(&mut scope_b, &[], &mut out).unwrap();
        let holder_b = out[0]
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope_b)
            .unwrap()
            .unwrap();
        assert!(
            holder_b
                .set_field(&mut scope_b, 0, Val::from(cr_a))
                .is_err(),
            "cross-Store ContRef must be rejected by StructRef::set_field"
        );
    }

    // 3. Consume `cr_a` in Store A by resuming it.
    run_cont_a
        .call(&mut store_a, &[Val::from(cr_a)], &mut out)
        .unwrap();
    assert_eq!(out[0].unwrap_i32(), 42);

    // 4. Passing an ALREADY-CONSUMED `ContRef` back into Store A as a typed value MUST succeed
    //    (Wasm semantics only trap on consuming instructions `cont.bind`/`resume`/`switch`, not on value pass-through!).
    g_a.set(&mut store_a, Val::from(cr_a))
        .expect("consumed ContRef must pass typed Global::set");
    assert_eq!(g_a.get(&mut store_a).unwrap_contref(), Some(cr_a));

    t_a.set(&mut store_a, 0, Val::from(cr_a))
        .expect("consumed ContRef must pass typed Table::set");
    assert_eq!(
        t_a.get(&mut store_a, 0).unwrap().unwrap_contref(),
        Some(cr_a)
    );

    id_cont_a
        .call(&mut store_a, &[Val::from(cr_a)], &mut out)
        .expect("consumed ContRef must pass typed Func::call");
    assert_eq!(out[0].unwrap_contref(), Some(cr_a));

    {
        let mut scope_a = RootScope::new(&mut store_a);
        make_holder_a.call(&mut scope_a, &[], &mut out).unwrap();
        let holder_a = out[0]
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope_a)
            .unwrap()
            .unwrap();
        holder_a
            .set_field(&mut scope_a, 0, Val::from(cr_a))
            .expect("consumed ContRef must pass typed StructRef::set_field");
        assert_eq!(
            holder_a.field(&mut scope_a, 0).unwrap().unwrap_contref(),
            Some(cr_a)
        );
    }

    // 5. Actually resuming the consumed `ContRef` traps with `Trap::ContinuationAlreadyConsumed`.
    let err = run_cont_a
        .call(&mut store_a, &[Val::from(cr_a)], &mut out)
        .expect_err("resuming consumed ContRef must trap");
    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::ContinuationAlreadyConsumed)
    );
}

#[test]
fn discarded_continuations_are_reclaimed_by_top_level_gc_while_reachable_ones_survive() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (type $f_take_c (func (param (ref $c0)) (result i32)))
          (type $c_take_c (cont $f_take_c))
          (type $box (struct (field (mut (ref null $c0)))))

          (tag $pause)
          (global $g_cont (mut (ref null $c0)) (ref.null $c0))
          (global $g_bound (mut (ref null $c0)) (ref.null $c0))
          (table $t_cont 2 (ref null $c0))
          (elem declare func $w101 $w202 $w303 $w404 $w_discard $outer_runner)

          (func $w_discard (type $f0) (result i32)
            (suspend $pause)
            (i32.const 999)
          )
          (func $w101 (type $f0) (result i32)
            (suspend $pause)
            (i32.const 101)
          )
          (func $w202 (type $f0) (result i32)
            (suspend $pause)
            (i32.const 202)
          )
          (func $w303 (type $f0) (result i32)
            (suspend $pause)
            (i32.const 303)
          )
          (func $w404 (type $f0) (result i32)
            (suspend $pause)
            (i32.const 404)
          )
          (func $outer_runner (type $f_take_c) (param $inner (ref $c0)) (result i32)
            (resume $c0 (local.get $inner))
          )

          ;; Suspends a continuation and discards the returned `contref` immediately!
          (func (export "park_and_discard") (result i32)
            (block $on_pause (result (ref $c0))
              (return
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $w_discard))))
            )
            (drop)
            (i32.const 1)
          )

          (func (export "park_into_global")
            (block $on_pause (result (ref $c0))
              (drop
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $w101))))
              (return)
            )
            (global.set $g_cont)
          )

          (func (export "park_into_table")
            (local $k (ref null $c0))
            (block $on_pause (result (ref $c0))
              (drop
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $w202))))
              (return)
            )
            (local.set $k)
            (table.set $t_cont (i32.const 0) (local.get $k))
          )

          (func (export "park_into_struct") (result (ref $box))
            (block $on_pause (result (ref $c0))
              (drop
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $w303))))
              (unreachable)
            )
            (struct.new $box)
          )

          (func (export "park_bound_in_cont")
            (local $inner (ref null $c0))
            (block $on_pause (result (ref $c0))
              (drop
                (resume $c0 (on $pause $on_pause)
                  (cont.new $c0 (ref.func $w404))))
              (return)
            )
            (local.set $inner)
            (global.set $g_bound
              (cont.bind $c_take_c $c0
                (ref.as_non_null (local.get $inner))
                (cont.new $c_take_c (ref.func $outer_runner))))
          )

          (func (export "resume_global") (result i32)
            (local $k (ref null $c0))
            (local.set $k (global.get $g_cont))
            (global.set $g_cont (ref.null $c0))
            (resume $c0 (local.get $k))
          )

          (func (export "resume_table") (result i32)
            (local $k (ref null $c0))
            (local.set $k (table.get $t_cont (i32.const 0)))
            (table.set $t_cont (i32.const 0) (ref.null $c0))
            (resume $c0 (local.get $k))
          )

          (func (export "resume_from_struct") (param $b (ref $box)) (result i32)
            (local $k (ref null $c0))
            (local.set $k (struct.get $box 0 (local.get $b)))
            (struct.set $box 0 (local.get $b) (ref.null $c0))
            (resume $c0 (local.get $k))
          )

          (func (export "resume_bound_outer") (result i32)
            (local $k (ref null $c0))
            (local.set $k (global.get $g_bound))
            (global.set $g_bound (ref.null $c0))
            (resume $c0 (local.get $k))
          )
        )
        "#,
    )
    .expect("parse wat");

    // Part A: With `total_stacks(2)`, repeatedly parking and discarding continuations MUST
    // reclaim fiber stacks on top-level `store.gc(None)` and allow snapshot capture afterwards!
    {
        let mut pool_cfg = PoolingAllocationConfig::new();
        pool_cfg.total_stacks(2).async_stack_keep_resident(0);
        let mut cfg = Config::new();
        cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
            .async_stack_size(256 * 1024);
        let engine = Engine::new(&cfg).expect("pooled engine");
        let module = Module::new(&engine, &wasm).expect("compile");
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");
        let park_and_discard = inst
            .get_typed_func::<(), i32>(&mut store, "park_and_discard")
            .unwrap();

        for iter in 0..8 {
            assert_eq!(
                park_and_discard.call(&mut store, ()).unwrap(),
                1,
                "discarded continuation stacks must be reclaimed by GC (iter {iter})"
            );
            store.gc(None).unwrap();
        }
        // Zero live continuations remain -> snapshot capture succeeds!
        let _snap = store
            .capture_snapshot::<Rooted<EqRef>>(&[])
            .expect("snapshot must succeed once all discarded continuations are reclaimed");
    }

    // Part B: Reachable continuations (global, table, host-rooted GC struct, and bound inside
    // another continuation) MUST all survive multiple top-level GCs while discarded ones are freed!
    {
        let mut pool_cfg = PoolingAllocationConfig::new();
        pool_cfg.total_stacks(6).async_stack_keep_resident(0);
        let mut cfg = Config::new();
        cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
            .async_stack_size(256 * 1024);
        let engine = Engine::new(&cfg).expect("pooled engine");
        let module = Module::new(&engine, &wasm).expect("compile");
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .expect("instantiate");

        let park_and_discard = inst
            .get_typed_func::<(), i32>(&mut store, "park_and_discard")
            .unwrap();
        let park_into_global = inst
            .get_typed_func::<(), ()>(&mut store, "park_into_global")
            .unwrap();
        let park_into_table = inst
            .get_typed_func::<(), ()>(&mut store, "park_into_table")
            .unwrap();
        let park_into_struct = inst.get_func(&mut store, "park_into_struct").unwrap();
        let park_bound_in_cont = inst
            .get_typed_func::<(), ()>(&mut store, "park_bound_in_cont")
            .unwrap();
        let resume_global = inst
            .get_typed_func::<(), i32>(&mut store, "resume_global")
            .unwrap();
        let resume_table = inst
            .get_typed_func::<(), i32>(&mut store, "resume_table")
            .unwrap();
        let resume_from_struct = inst.get_func(&mut store, "resume_from_struct").unwrap();
        let resume_bound_outer = inst
            .get_typed_func::<(), i32>(&mut store, "resume_bound_outer")
            .unwrap();

        let mut scope = RootScope::new(&mut store);
        // Occupy 4 stacks with reachable continuations + 2 stacks with discarded continuations = 6/6.
        park_into_global.call(&mut scope, ()).unwrap();
        park_into_table.call(&mut scope, ()).unwrap();
        let mut box_out = [Val::I32(0)];
        park_into_struct
            .call(&mut scope, &[], &mut box_out)
            .unwrap();
        let rooted_box = box_out[0];
        park_bound_in_cont.call(&mut scope, ()).unwrap();
        assert_eq!(park_and_discard.call(&mut scope, ()).unwrap(), 1);
        assert_eq!(park_and_discard.call(&mut scope, ()).unwrap(), 1);

        // Run top-level GC twice: the 2 discarded continuations MUST be reclaimed (freeing 2 stacks)
        // while the 4 reachable continuations MUST remain alive!
        scope.as_context_mut().gc(None).unwrap();
        scope.as_context_mut().gc(None).unwrap();

        // Proves at least 2 stacks were freed (total_stacks is 6 and 4 reachable are still parked).
        assert_eq!(park_and_discard.call(&mut scope, ()).unwrap(), 1);
        assert_eq!(park_and_discard.call(&mut scope, ()).unwrap(), 1);
        scope.as_context_mut().gc(None).unwrap();

        // Every reachable continuation resumes cleanly with its exact value!
        assert_eq!(resume_global.call(&mut scope, ()).unwrap(), 101);
        assert_eq!(resume_table.call(&mut scope, ()).unwrap(), 202);
        let mut s_res = [Val::I32(0)];
        resume_from_struct
            .call(&mut scope, &[rooted_box], &mut s_res)
            .unwrap();
        assert_eq!(s_res[0].unwrap_i32(), 303);
        assert_eq!(resume_bound_outer.call(&mut scope, ()).unwrap(), 404);
    }
}

// =========================================================================
// 18. Cross-module GC caller -> continuation-only callee (`uses_gc == false`)
// =========================================================================

#[test]
fn cross_module_gc_caller_into_cont_only_module_preserves_gc_roots_and_externref() {
    // Module B: `uses_continuations == true` AND `uses_gc == false`!
    // Holds an `externref` (carrying a Young GC struct from Module A!) across `cont.new`,
    // `resume`, `suspend`, and an imported `trigger_gc` callback that forces Nursery GC.
    let mod_b_wasm = wat::parse_str(
        r#"
        (module
          (import "env" "trigger_gc" (func $trigger_gc))
          (type $f_work (func (param externref) (result externref)))
          (type $c_work (cont $f_work))
          (tag $yield (param externref) (result externref))
          (elem declare func $worker)

          (func $worker (type $f_work) (param $x externref) (result externref)
            ;; Suspend to the handler passing $x (which stays live inside the fiber AND
            ;; across the suspend boundary while $trigger_gc evacuates the Nursery!).
            (suspend $yield (local.get $x))
          )

          (func (export "run_cont") (param $x externref) (result externref)
            (local $k (ref null $c_work))
            (local $saved externref)
            (block $on_yield (result externref (ref $c_work))
              (resume $c_work (on $yield $on_yield)
                (local.get $x)
                (cont.new $c_work (ref.func $worker)))
              (return)
            )
            ;; Stack: [yielded_ext, k]
            (local.set $k)
            (local.set $saved)
            ;; Force Nursery GC while:
            ;; 1. Module A's live GC struct local sits below this `uses_gc == false` frame,
            ;; 2. `$saved` (`externref` wrapping a Young GC struct) sits in THIS frame,
            ;; 3. `$x` (`externref`) sits in THIS frame, and
            ;; 4. `$k` is a suspended continuation fiber!
            (call $trigger_gc)
            (resume $c_work (local.get $saved) (local.get $k))
          )
        )
        "#,
    )
    .expect("parse mod_b");

    // Module A: `uses_gc == true`, `uses_continuations == false`.
    // Allocates TWO Young structs (`s_local` = 42, `s_ext` = 99), keeps `s_local` live in a
    // local across the cross-module call to Module B (`uses_gc == false`), passes `s_ext` as
    // `externref`, then checks BOTH relocated structs AND overwrites dead Nursery memory!
    let mod_a_wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32)) (field (mut i64))))
          (import "b" "run_cont" (func $run_cont (param externref) (result externref)))

          (func (export "entry") (param $a i32) (param $b i32) (result i32)
            (local $s_local (ref $box))
            (local $s_ext (ref $box))
            (local $out_ext externref)
            (local $out_box (ref $box))
            (local.set $s_local (struct.new $box (local.get $a) (i64.const 0x1122334455667788)))
            (local.set $s_ext   (struct.new $box (local.get $b) (i64.const 0x2233445566778899)))
            (local.set $out_ext (call $run_cont (extern.convert_any (local.get $s_ext))))
            (local.set $out_box (ref.cast (ref $box) (any.convert_extern (local.get $out_ext))))
            ;; Allocate garbage structs to clobber fresh Nursery words in case anything wasn't relocated.
            (drop (struct.new $box (i32.const -1) (i64.const -1)))
            (drop (struct.new $box (i32.const -2) (i64.const -2)))
            (i32.add
              (struct.get $box 0 (local.get $s_local))
              (struct.get $box 0 (local.get $out_box)))
          )
        )
        "#,
    )
    .expect("parse mod_a");

    for opt in [OptLevel::None, OptLevel::Speed] {
        let mut cfg = Config::new();
        cfg.opt_level(opt);
        cfg.wasm_gc(true);
        cfg.wasm_stack_switching(true);
        let engine = Engine::new(&cfg).expect("engine");
        let mod_b = Module::new(&engine, &mod_b_wasm).expect("compile mod_b");
        let mod_a = Module::new(&engine, &mod_a_wasm).expect("compile mod_a");

        let mut store = Store::new(&engine, ());
        let mut linker = Linker::new(&engine);
        linker
            .func_wrap(
                "env",
                "trigger_gc",
                |mut caller: wtime_aot_host::Caller<'_, ()>| {
                    // Force both Minor GC (Nursery -> Old evacuation) AND Major GC!
                    caller
                        .as_context_mut()
                        .gc(None)
                        .expect("gc inside cont-only callee");
                },
            )
            .unwrap();
        let inst_b = linker.instantiate(&mut store, &mod_b).expect("inst_b");
        let run_cont = inst_b.get_func(&mut store, "run_cont").expect("run_cont");
        linker.define(&store, "b", "run_cont", run_cont).unwrap();
        let inst_a = linker.instantiate(&mut store, &mod_a).expect("inst_a");
        let entry = inst_a
            .get_typed_func::<(i32, i32), i32>(&mut store, "entry")
            .expect("entry");

        for i in 0..16 {
            let res = entry
                .call(&mut store, (42 + i, 99 + i))
                .expect("entry call");
            assert_eq!(
                res,
                (42 + i) + (99 + i),
                "cross-module GC caller -> cont-only callee must relocate both caller GC roots and callee externref (opt={opt:?}, iter={i})"
            );
        }
    }
}

// =========================================================================
// 19. StoreSnapshot serialization of unstarted continuations & contref refs
// =========================================================================

#[test]
fn snapshot_preserves_unstarted_continuations_with_bound_refs_and_cross_engine_wire() {
    use wtime_aot_host::{ExternRef, StoreSnapshot};

    let wasm = wat::parse_str(
        r#"
        (module
          (import "env" "read_ext" (func $read_ext (param externref) (result i32)))

          (type $box (struct (field (mut i32))))
          (type $f_helper (func (param i32) (result i32)))
          (type $f_inner (func (param i32) (result i32)))
          (type $c_inner (cont $f_inner))
          (type $f_full (func (param i32 i64 v128 (ref $box) (ref $f_helper) externref (ref $c_inner) i32) (result i32)))
          (type $c_full (cont $f_full))
          (type $f_bound (func (param i32) (result i32)))
          (type $c_bound (cont $f_bound))
          (type $holder (struct (field (mut (ref null $c_bound)))))
          (type $cont_arr (array (mut (ref null $c_bound))))
          (type $f_gen (func (result i32)))
          (type $c_gen (cont $f_gen))
          (type $f_gen_res (func (param i32) (result i32)))
          (type $c_gen_res (cont $f_gen_res))

          (tag $yield (param i32) (result i32))

          (global $g_gen (mut (ref null $c_gen)) (ref.null $c_gen))
          (global $g_bound (mut (ref null $c_bound)) (ref.null $c_bound))
          (global $g_consumed (mut (ref null $c_gen)) (ref.null $c_gen))
          (global $g_suspended (mut (ref null $c_gen_res)) (ref.null $c_gen_res))
          (global $g_holder (mut (ref null $holder)) (ref.null $holder))
          (global $g_arr (mut (ref null $cont_arr)) (ref.null $cont_arr))
          (global $g_box (mut (ref null $box)) (ref.null $box))
          (table $t_cont 2 (ref null $c_bound))

          (elem declare func $helper $inner_fn $full_fn $gen_fn)

          (func $helper (type $f_helper) (param $x i32) (result i32)
            (i32.mul (local.get $x) (i32.const 3))
          )

          (func $inner_fn (type $f_inner) (param $x i32) (result i32)
            (i32.add (local.get $x) (i32.const 7))
          )

          (func $full_fn (type $f_full)
            (param $a i32)
            (param $b i64)
            (param $v v128)
            (param $bx (ref $box))
            (param $fn (ref $f_helper))
            (param $ext externref)
            (param $inner (ref $c_inner))
            (param $tail i32)
            (result i32)
            (local $acc i32)
            (local.set $acc (local.get $a))
            (local.set $acc (i32.add (local.get $acc) (i32.wrap_i64 (local.get $b))))
            (local.set $acc (i32.add (local.get $acc) (i32x4.extract_lane 0 (local.get $v))))
            (local.set $acc (i32.add (local.get $acc) (i32x4.extract_lane 3 (local.get $v))))
            (local.set $acc (i32.add (local.get $acc) (struct.get $box 0 (local.get $bx))))
            (local.set $acc (i32.add (local.get $acc) (call_ref $f_helper (i32.const 5) (local.get $fn))))
            (local.set $acc (i32.add (local.get $acc) (call $read_ext (local.get $ext))))
            (local.set $acc (i32.add (local.get $acc) (resume $c_inner (local.get $tail) (local.get $inner))))
            (local.get $acc)
          )

          (func $gen_fn (type $f_gen) (result i32)
            (local $r i32)
            (local.set $r (suspend $yield (i32.const 11)))
            (i32.add (local.get $r) (i32.const 100))
          )

          (func $make_bound (param $tag i32) (param $ext externref) (result (ref $c_bound))
            (local $bx (ref $box))
            (local $inner (ref $c_inner))
            (local.set $bx (struct.new $box (local.get $tag)))
            (local.set $inner (cont.new $c_inner (ref.func $inner_fn)))
            (cont.bind $c_full $c_bound
              (i32.const 10)
              (i64.const 20)
              (v128.const i32x4 3 0 0 4)
              (local.get $bx)
              (ref.func $helper)
              (local.get $ext)
              (local.get $inner)
              (cont.new $c_full (ref.func $full_fn)))
          )

          (func (export "setup") (param $ext externref)
            (local $k_tmp (ref $c_gen))
            (local $k_res (ref $c_gen_res))
            ;; 1. Unstarted cont.new in global
            (global.set $g_gen (cont.new $c_gen (ref.func $gen_fn)))
            ;; 2. Bound continuations in global, table, GC struct, GC array
            (global.set $g_bound (call $make_bound (i32.const 100) (local.get $ext)))
            (table.set $t_cont (i32.const 1) (call $make_bound (i32.const 200) (local.get $ext)))
            (global.set $g_holder (struct.new $holder (call $make_bound (i32.const 300) (local.get $ext))))
            (global.set $g_arr (array.new $cont_arr (call $make_bound (i32.const 400) (local.get $ext)) (i32.const 1)))
            ;; 3. Create & consume a continuation cleanly, leaving the consumed handle in $g_consumed
            (local.set $k_tmp (cont.new $c_gen (ref.func $gen_fn)))
            (global.set $g_consumed (local.get $k_tmp))
            (block $done
              (block $on_y (result i32 (ref $c_gen_res))
                (drop (resume $c_gen (on $yield $on_y) (local.get $k_tmp)))
                (br $done)
              )
              (local.set $k_res)
              (drop)
              (drop (resume $c_gen_res (i32.const 0) (local.get $k_res)))
            )
            ;; 4. Create an unreachable unstarted continuation (swept during capture)
            (drop (cont.new $c_gen (ref.func $gen_fn)))
            ;; 5. Mutable GC box for per-Store isolation verification
            (global.set $g_box (struct.new $box (i32.const 1)))
          )

          (func (export "bump_box") (param i32) (result i32)
            (local $bx (ref null $box))
            (local.set $bx (global.get $g_box))
            (struct.set $box 0 (local.get $bx)
              (i32.add (struct.get $box 0 (local.get $bx)) (local.get 0)))
            (struct.get $box 0 (local.get $bx))
          )

          (func (export "run_all") (param $tail i32) (result i32)
            (local $sum i32)
            (local $k_gen (ref null $c_gen))
            (local $k_res (ref null $c_gen_res))
            (local $k_bound (ref null $c_bound))
            (local $yielded i32)
            ;; Resume $g_gen (suspends 11, resumed with 22 -> returns 122)
            (local.set $k_gen (global.get $g_gen))
            (global.set $g_gen (ref.null $c_gen))
            (block $after_gen
              (block $on_y (result i32 (ref $c_gen_res))
                (local.set $sum (resume $c_gen (on $yield $on_y) (local.get $k_gen)))
                (br $after_gen)
              )
              (local.set $k_res)
              (local.set $yielded)
              (local.set $sum (resume $c_gen_res (i32.mul (local.get $yielded) (i32.const 2)) (local.get $k_res)))
            )

            ;; Resume global bound cont
            (local.set $k_bound (global.get $g_bound))
            (global.set $g_bound (ref.null $c_bound))
            (local.set $sum (i32.add (local.get $sum) (resume $c_bound (local.get $tail) (local.get $k_bound))))

            ;; Resume table bound cont
            (local.set $k_bound (table.get $t_cont (i32.const 1)))
            (table.set $t_cont (i32.const 1) (ref.null $c_bound))
            (local.set $sum (i32.add (local.get $sum) (resume $c_bound (local.get $tail) (local.get $k_bound))))

            ;; Resume GC struct bound cont
            (local.set $k_bound (struct.get $holder 0 (global.get $g_holder)))
            (struct.set $holder 0 (global.get $g_holder) (ref.null $c_bound))
            (local.set $sum (i32.add (local.get $sum) (resume $c_bound (local.get $tail) (local.get $k_bound))))

            ;; Resume GC array bound cont
            (local.set $k_bound (array.get $cont_arr (global.get $g_arr) (i32.const 0)))
            (array.set $cont_arr (global.get $g_arr) (i32.const 0) (ref.null $c_bound))
            (local.set $sum (i32.add (local.get $sum) (resume $c_bound (local.get $tail) (local.get $k_bound))))

            (local.get $sum)
          )

          (func (export "resume_consumed") (result i32)
            (resume $c_gen (global.get $g_consumed))
          )

          (func (export "park_suspended") (result i32)
            (block $on_y (result i32 (ref $c_gen_res))
              (return (resume $c_gen (on $yield $on_y) (cont.new $c_gen (ref.func $gen_fn))))
            )
            (global.set $g_suspended)
            (drop)
            (i32.const 1)
          )
        )
        "#,
    )
    .expect("parse clean wat");

    let build_linker = |engine: &Engine| {
        let mut linker = Linker::new(engine);
        linker
            .func_wrap(
                "env",
                "read_ext",
                |caller: wtime_aot_host::Caller<'_, ()>, ext: Option<Rooted<ExternRef>>| -> i32 {
                    let r = ext.expect("non-null externref");
                    *r.data(&caller)
                        .expect("valid externref")
                        .expect("host payload")
                        .downcast_ref::<i32>()
                        .expect("i32 payload")
                },
            )
            .unwrap();
        linker
    };

    let encode_ext = |any: &dyn std::any::Any| -> wtime_aot_host::Result<Vec<u8>> {
        let v = any
            .downcast_ref::<i32>()
            .ok_or_else(|| wtime_aot_host::Error::msg("expected i32"))?;
        Ok(v.to_le_bytes().to_vec())
    };
    let decode_ext = |_ctx: &wtime_aot_host::SnapshotRestoreContext,
                      bytes: &[u8]|
     -> wtime_aot_host::Result<Box<dyn std::any::Any + Send + Sync>> {
        let arr: [u8; 4] = bytes
            .try_into()
            .map_err(|_| wtime_aot_host::Error::msg("bad i32 bytes"))?;
        Ok(Box::new(i32::from_le_bytes(arr)))
    };

    // Expected sum for `run_all(tail)`:
    // gen_fn: 11 * 2 + 100 = 122
    // Each make_bound(tag, ext=50): 10 + 20 + 3 + 4 + tag + (5*3=15) + 50 + (tail+7) = 109 + tag + tail
    // Tags: 100 + 200 + 300 + 400 = 1000
    // Total: 122 + 4 * 109 + 1000 + 4 * tail = 1558 + 4 * tail
    let expected = |tail: i32| 1558 + 4 * tail;

    let engine1 = default_engine(OptLevel::Speed);
    let mod1 = Module::new(&engine1, &wasm).expect("compile engine1");
    let linker1 = build_linker(&engine1);

    let mut src = Store::new(&engine1, ());
    let src_inst = linker1.instantiate(&mut src, &mod1).expect("inst src");
    {
        let mut scope = RootScope::new(&mut src);
        let ext = ExternRef::new(&mut scope, 50i32).unwrap();
        let setup = src_inst.get_func(&mut scope, "setup").unwrap();
        setup
            .call(&mut scope, &[Val::ExternRef(Some(ext))], &mut [])
            .unwrap();
    }

    // Capture snapshot with unstarted continuations (must succeed!).
    let snap = src
        .capture_snapshot_with_externs::<Rooted<EqRef>, _>(&[], encode_ext)
        .expect("capture_snapshot must succeed with unstarted ContBody::Start continuations");

    // 1. Restore into TWO independent Stores on the same Engine & verify isolation + re-restore!
    let mut dst_a = Store::new(&engine1, ());
    let inst_a = linker1.instantiate(&mut dst_a, &mod1).unwrap();
    dst_a
        .restore_snapshot_with_externs(&snap, decode_ext)
        .expect("restore dst_a");

    let mut dst_b = Store::new(&engine1, ());
    let inst_b = linker1.instantiate(&mut dst_b, &mod1).unwrap();
    dst_b
        .restore_snapshot_with_externs(&snap, decode_ext)
        .expect("restore dst_b");

    assert_eq!(
        inst_a
            .get_typed_func::<i32, i32>(&mut dst_a, "bump_box")
            .unwrap()
            .call(&mut dst_a, 9)
            .unwrap(),
        10
    );
    assert_eq!(
        inst_b
            .get_typed_func::<i32, i32>(&mut dst_b, "bump_box")
            .unwrap()
            .call(&mut dst_b, 1)
            .unwrap(),
        2
    );

    // Trigger GC before resuming in `dst_a` to confirm restored bound GC/extern/cont indices trace!
    dst_a.gc(None).unwrap();
    assert_eq!(
        inst_a
            .get_typed_func::<i32, i32>(&mut dst_a, "run_all")
            .unwrap()
            .call(&mut dst_a, 10)
            .unwrap(),
        expected(10)
    );
    assert_eq!(
        inst_b
            .get_typed_func::<i32, i32>(&mut dst_b, "run_all")
            .unwrap()
            .call(&mut dst_b, 20)
            .unwrap(),
        expected(20)
    );

    // Consumed continuation handle preserved across snapshot still traps ContinuationAlreadyConsumed.
    let consumed_err = inst_a
        .get_typed_func::<(), i32>(&mut dst_a, "resume_consumed")
        .unwrap()
        .call(&mut dst_a, ())
        .unwrap_err();
    assert_eq!(
        consumed_err.downcast_ref::<Trap>(),
        Some(&Trap::ContinuationAlreadyConsumed)
    );

    // Re-restoring over a Store that STILL holds unstarted continuations (zero suspended fibers)
    // succeeds cleanly!
    dst_a
        .restore_snapshot_with_externs(&snap, decode_ext)
        .expect("restore over unstarted conts (1)");
    dst_a
        .restore_snapshot_with_externs(&snap, decode_ext)
        .expect("restore over unstarted conts (2)");
    assert_eq!(
        inst_a
            .get_typed_func::<i32, i32>(&mut dst_a, "run_all")
            .unwrap()
            .call(&mut dst_a, 30)
            .unwrap(),
        expected(30)
    );

    // 2. Wire round-trip (`to_bytes` -> `from_bytes`) into a BRAND-NEW Engine with shifted canonical
    //    type IDs (`cid_remap` active + full `SnapshotValidator::check_conts`!).
    let wire = snap.to_bytes();
    let wire_snap = StoreSnapshot::from_bytes(&wire).expect("decode v2 snapshot wire bytes");

    let engine2 = default_engine(OptLevel::Speed);
    // Register extra unrelated types on `engine2` FIRST so every canonical type ID differs from `engine1`!
    let _shift_ty1 = wtime_aot_host::FuncType::new(&engine2, [wtime_aot_host::ValType::I64], []);
    let _shift_ty2 = wtime_aot_host::FuncType::new(
        &engine2,
        [wtime_aot_host::ValType::F64],
        [wtime_aot_host::ValType::I32],
    );
    let mod2 = Module::new(&engine2, &wasm).expect("compile engine2");
    let linker2 = build_linker(&engine2);
    let mut dst_wire = Store::new(&engine2, ());
    let inst_wire = linker2.instantiate(&mut dst_wire, &mod2).unwrap();
    dst_wire
        .restore_snapshot_with_externs(&wire_snap, decode_ext)
        .expect("cross-Engine wire restore with cid_remap and unstarted continuations");

    dst_wire.gc(None).unwrap();
    assert_eq!(
        inst_wire
            .get_typed_func::<i32, i32>(&mut dst_wire, "run_all")
            .unwrap()
            .call(&mut dst_wire, 5)
            .unwrap(),
        expected(5)
    );
    let wire_consumed_err = inst_wire
        .get_typed_func::<(), i32>(&mut dst_wire, "resume_consumed")
        .unwrap()
        .call(&mut dst_wire, ())
        .unwrap_err();
    assert_eq!(
        wire_consumed_err.downcast_ref::<Trap>(),
        Some(&Trap::ContinuationAlreadyConsumed)
    );

    // 3. Suspended mid-execution fiber MUST STILL be rejected by both capture_snapshot and restore_snapshot.
    assert_eq!(
        inst_wire
            .get_typed_func::<(), i32>(&mut dst_wire, "park_suspended")
            .unwrap()
            .call(&mut dst_wire, ())
            .unwrap(),
        1
    );
    assert!(
        dst_wire
            .capture_snapshot_with_externs::<Rooted<EqRef>, _>(&[], encode_ext)
            .is_err(),
        "capture_snapshot must still reject live suspended fibers"
    );
    assert!(
        dst_wire
            .restore_snapshot_with_externs(&wire_snap, decode_ext)
            .is_err(),
        "restore_snapshot must still reject destination Store with live suspended fibers"
    );
}

// =========================================================================
// 20. Inline buffer heap-spill (>16 words, >8 handlers) & compact cont stack
// =========================================================================

#[test]
fn cont_inline_buf_overflow_large_signature_and_many_handlers() {
    // 20 i64 parameters (> 16 inline words!), 18 i64 results (> 16 inline words!),
    // and 10 suspend handlers (> 8 inline handlers!).
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_big (func
            (param i64 i64 i64 i64 i64 i64 i64 i64 i64 i64
                   i64 i64 i64 i64 i64 i64 i64 i64 i64 i64)
            (result i64 i64 i64 i64 i64 i64 i64 i64 i64
                    i64 i64 i64 i64 i64 i64 i64 i64 i64)))
          (type $c_big (cont $f_big))
          (type $f_tail (func (param i64 i64)
            (result i64 i64 i64 i64 i64 i64 i64 i64 i64
                    i64 i64 i64 i64 i64 i64 i64 i64 i64)))
          (type $c_tail (cont $f_tail))
          (type $f_res (func
            (param i64 i64 i64 i64 i64 i64 i64 i64 i64 i64
                   i64 i64 i64 i64 i64 i64 i64 i64)
            (result i64 i64 i64 i64 i64 i64 i64 i64 i64
                    i64 i64 i64 i64 i64 i64 i64 i64 i64)))
          (type $c_res (cont $f_res))

          (tag $t0 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t1 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t2 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t3 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t4 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t5 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t6 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t7 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t8 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))
          (tag $t9 (param i64) (result i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64 i64))

          (elem declare func $worker)

          (func $worker (type $f_big)
            (param $p0 i64) (param $p1 i64) (param $p2 i64) (param $p3 i64) (param $p4 i64)
            (param $p5 i64) (param $p6 i64) (param $p7 i64) (param $p8 i64) (param $p9 i64)
            (param $p10 i64) (param $p11 i64) (param $p12 i64) (param $p13 i64) (param $p14 i64)
            (param $p15 i64) (param $p16 i64) (param $p17 i64) (param $p18 i64) (param $p19 i64)
            (result i64 i64 i64 i64 i64 i64 i64 i64 i64
                    i64 i64 i64 i64 i64 i64 i64 i64 i64)
            (local $sum i64)
            (local.set $sum
              (i64.add (local.get $p0)
              (i64.add (local.get $p1)
              (i64.add (local.get $p2)
              (i64.add (local.get $p3)
              (i64.add (local.get $p4)
              (i64.add (local.get $p5)
              (i64.add (local.get $p6)
              (i64.add (local.get $p7)
              (i64.add (local.get $p8)
              (i64.add (local.get $p9)
              (i64.add (local.get $p10)
              (i64.add (local.get $p11)
              (i64.add (local.get $p12)
              (i64.add (local.get $p13)
              (i64.add (local.get $p14)
              (i64.add (local.get $p15)
              (i64.add (local.get $p16)
              (i64.add (local.get $p17)
              (i64.add (local.get $p18) (local.get $p19)))))))))))))))))))))
            ;; Suspend on the 10th handler tag ($t9), receiving 18 i64 values (> 16 inline words)
            ;; and returning them directly as the 18 i64 results (> 16 inline words)!
            (suspend $t9 (local.get $sum))
          )

          (func (export "run_big") (result i64)
            (local $k (ref $c_tail))
            (local $k_res (ref $c_res))
            (local $y i64)
            (local $r0 i64) (local $r1 i64) (local $r2 i64) (local $r3 i64) (local $r4 i64) (local $r5 i64)
            (local $r6 i64) (local $r7 i64) (local $r8 i64) (local $r9 i64) (local $r10 i64) (local $r11 i64)
            (local $r12 i64) (local $r13 i64) (local $r14 i64) (local $r15 i64) (local $r16 i64) (local $r17 i64)
            ;; Bind 18 i64 args (> 16 inline words!) with cont.bind
            (local.set $k
              (cont.bind $c_big $c_tail
                (i64.const 1) (i64.const 2) (i64.const 3) (i64.const 4) (i64.const 5)
                (i64.const 6) (i64.const 7) (i64.const 8) (i64.const 9) (i64.const 10)
                (i64.const 11) (i64.const 12) (i64.const 13) (i64.const 14) (i64.const 15)
                (i64.const 16) (i64.const 17) (i64.const 18)
                (cont.new $c_big (ref.func $worker))))
            (block $h9 (result i64 (ref $c_res))
              (block $h8 (result i64 (ref $c_res))
                (block $h7 (result i64 (ref $c_res))
                  (block $h6 (result i64 (ref $c_res))
                    (block $h5 (result i64 (ref $c_res))
                      (block $h4 (result i64 (ref $c_res))
                        (block $h3 (result i64 (ref $c_res))
                          (block $h2 (result i64 (ref $c_res))
                            (block $h1 (result i64 (ref $c_res))
                              (block $h0 (result i64 (ref $c_res))
                                (resume $c_tail
                                  (on $t0 $h0) (on $t1 $h1) (on $t2 $h2) (on $t3 $h3) (on $t4 $h4)
                                  (on $t5 $h5) (on $t6 $h6) (on $t7 $h7) (on $t8 $h8) (on $t9 $h9)
                                  (i64.const 19) (i64.const 20)
                                  (local.get $k))
                                (unreachable)
                              )
                              (unreachable)
                            )
                            (unreachable)
                          )
                          (unreachable)
                        )
                        (unreachable)
                      )
                      (unreachable)
                    )
                    (unreachable)
                  )
                  (unreachable)
                )
                (unreachable)
              )
              (unreachable)
            )
            ;; Caught $t9: stack = [sum(1..=20)=210, k_res]
            (local.set $k_res)
            (local.set $y)
            ;; Resume with 18 distinct i64 values (> 16 inline words)
            (resume $c_res
              (local.get $y) (i64.const 1) (i64.const 2) (i64.const 3) (i64.const 4) (i64.const 5)
              (i64.const 6) (i64.const 7) (i64.const 8) (i64.const 9) (i64.const 10) (i64.const 11)
              (i64.const 12) (i64.const 13) (i64.const 14) (i64.const 15) (i64.const 16) (i64.const 17)
              (local.get $k_res))
            (local.set $r17) (local.set $r16) (local.set $r15) (local.set $r14) (local.set $r13) (local.set $r12)
            (local.set $r11) (local.set $r10) (local.set $r9) (local.set $r8) (local.set $r7) (local.set $r6)
            (local.set $r5) (local.set $r4) (local.set $r3) (local.set $r2) (local.set $r1) (local.set $r0)
            (i64.add (local.get $r0)
            (i64.add (local.get $r1)
            (i64.add (local.get $r2)
            (i64.add (local.get $r3)
            (i64.add (local.get $r4)
            (i64.add (local.get $r5)
            (i64.add (local.get $r6)
            (i64.add (local.get $r7)
            (i64.add (local.get $r8)
            (i64.add (local.get $r9)
            (i64.add (local.get $r10)
            (i64.add (local.get $r11)
            (i64.add (local.get $r12)
            (i64.add (local.get $r13)
            (i64.add (local.get $r14)
            (i64.add (local.get $r15)
            (i64.add (local.get $r16) (local.get $r17))))))))))))))))))
          )
        )
        "#,
    )
    .expect("parse big wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile big");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let run_big = inst
        .get_typed_func::<(), i64>(&mut store, "run_big")
        .unwrap();
    // sum(1..=20) = 210, plus sum(1..=17) = 153 => 363
    assert_eq!(run_big.call(&mut store, ()).unwrap(), 210 + 153);
}

#[test]
fn cont_stack_size_high_frequency_yield_loop_reuses_compact_pooled_stack() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_gen (func (param i32) (result i32)))
          (type $c_gen (cont $f_gen))
          (tag $yield (param i32) (result i32))
          (elem declare func $gen)

          (func $gen (type $f_gen) (param $n i32) (result i32)
            (local $i i32)
            (local $acc i32)
            (loop $lp
              (if (i32.lt_s (local.get $i) (local.get $n))
                (then
                  (local.set $acc (i32.add (local.get $acc) (suspend $yield (local.get $i))))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $lp)
                )
              )
            )
            (local.get $acc)
          )

          (func (export "drive") (param $n i32) (result i32)
            (local $k (ref null $c_gen))
            (local $v i32)
            (local $send i32)
            (local.set $k (cont.new $c_gen (ref.func $gen)))
            (local.set $send (local.get $n))
            (loop $lp
              (block $on_y (result i32 (ref $c_gen))
                (return (resume $c_gen (on $yield $on_y) (local.get $send) (local.get $k)))
              )
              (local.set $k)
              (local.set $v)
              (local.set $send (i32.add (local.get $v) (i32.const 1)))
              (br $lp)
            )
            (unreachable)
          )
        )
        "#,
    )
    .expect("parse yield loop wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg
        .total_stacks(4)
        .max_unused_warm_slots(4)
        .async_stack_keep_resident(64 * 1024);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .async_stack_size(16 << 20)
        .cont_stack_size(64 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    assert_eq!(engine.get_async_stack_size(), 16 << 20);
    assert_eq!(engine.get_cont_stack_size(), 64 * 1024);

    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let drive = inst
        .get_typed_func::<i32, i32>(&mut store, "drive")
        .unwrap();

    // 1,000 yield/resume round-trips exercising the zero-alloc inline fast path & cached suspend cid!
    let n = 1000;
    let expected = n * (n + 1) / 2;
    assert_eq!(drive.call(&mut store, n).unwrap(), expected);
    assert_eq!(drive.call(&mut store, n).unwrap(), expected);
    let metrics = engine.pooling_allocator_metrics().unwrap();
    assert_eq!(metrics.stacks(), 0);
    assert_eq!(metrics.warm_stack_slots(), 1);
}

#[test]
fn snapshot_wire_rejects_forged_future_generation_or_mismatched_contref() {
    use sha2::{Digest, Sha256};
    use wtime_aot_host::StoreSnapshot;

    let wasm = wat::parse_str(
        r#"
        (module
          (type $fa (func (result i32)))
          (type $ca (cont $fa))
          (type $fb (func (param i64) (result i64)))
          (type $cb (cont $fb))
          (global $ga (mut (ref null $ca)) (ref.null $ca))
          (global $gb (mut (ref null $cb)) (ref.null $cb))
          (elem declare func $fn_a $fn_b)
          (func $fn_a (type $fa) (result i32) (i32.const 1))
          (func $fn_b (type $fb) (param i64) (result i64) (local.get 0))
          (func (export "init")
            (global.set $ga (cont.new $ca (ref.func $fn_a)))
            (global.set $gb (cont.new $cb (ref.func $fn_b)))
          )
        )
        "#,
    )
    .expect("parse wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut src = Store::new(&engine, ());
    let src_inst = Linker::new(&engine).instantiate(&mut src, &module).unwrap();
    src_inst
        .get_typed_func::<(), ()>(&mut src, "init")
        .unwrap()
        .call(&mut src, ())
        .unwrap();

    let valid_wire = src
        .capture_snapshot::<Rooted<EqRef>>(&[])
        .unwrap()
        .to_bytes();
    let handle_a = ((1u64 << 32) | 1u64).to_le_bytes();
    let handle_b = ((1u64 << 32) | 2u64).to_le_bytes();
    let future_a = ((2u64 << 32) | 1u64).to_le_bytes();

    // Locate `$ga`'s `handle_a` inside the serialized payload (unique 8-byte pattern).
    let pos = valid_wire
        .windows(8)
        .position(|w| w == handle_a)
        .expect("locate handle_a in wire snapshot");

    let resign = |buf: &mut [u8]| {
        let payload_len = buf.len() - 32;
        let digest = Sha256::digest(&buf[..payload_len]);
        buf[payload_len..].copy_from_slice(&digest);
    };

    let mut dst = Store::new(&engine, ());
    let _dst_inst = Linker::new(&engine).instantiate(&mut dst, &module).unwrap();

    // 1. Tamper `$ga` (expects `$ca`) to hold live handle for `$cb` -> must fail type check!
    let mut mismatched = valid_wire.clone();
    mismatched[pos..pos + 8].copy_from_slice(&handle_b);
    resign(&mut mismatched);
    let snap_mismatched = StoreSnapshot::from_bytes(&mismatched).unwrap();
    let err = dst
        .restore_snapshot(&snap_mismatched)
        .expect_err("mismatched live ContRef type must be rejected");
    assert!(
        err.to_string().contains("mismatch"),
        "expected type mismatch error, got: {err}"
    );

    // 2. Tamper `$ga` to hold a future generation (`gen = 2 > entry.generation = 1`) -> must fail!
    let mut future = valid_wire;
    future[pos..pos + 8].copy_from_slice(&future_a);
    resign(&mut future);
    let snap_future = StoreSnapshot::from_bytes(&future).unwrap();
    let err = dst
        .restore_snapshot(&snap_future)
        .expect_err("forged future-generation ContRef handle must be rejected");
    assert!(
        err.to_string().contains("outside arena"),
        "expected outside-arena error, got: {err}"
    );
}

#[test]
#[ignore = "opt-in release microbenchmark; run with --release -- --ignored --nocapture"]
fn bench_cont_switch_and_pooled_fanout() {
    use std::time::Instant;

    let yield_wasm = wat::parse_str(
        r#"
        (module
          (type $f_gen (func (param i32) (result i32)))
          (type $c_gen (cont $f_gen))
          (tag $yield (param i32) (result i32))
          (elem declare func $gen)

          (func $gen (type $f_gen) (param $n i32) (result i32)
            (local $i i32)
            (local $acc i32)
            (loop $lp
              (if (i32.lt_s (local.get $i) (local.get $n))
                (then
                  (local.set $acc (i32.add (local.get $acc) (suspend $yield (local.get $i))))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $lp)
                )
              )
            )
            (local.get $acc)
          )

          (func (export "drive") (param $n i32) (result i32)
            (local $k (ref null $c_gen))
            (local $v i32)
            (local $send i32)
            (local.set $k (cont.new $c_gen (ref.func $gen)))
            (local.set $send (local.get $n))
            (loop $lp
              (block $on_y (result i32 (ref $c_gen))
                (return (resume $c_gen (on $yield $on_y) (local.get $send) (local.get $k)))
              )
              (local.set $k)
              (local.set $v)
              (local.set $send (i32.add (local.get $v) (i32.const 1)))
              (br $lp)
            )
            (unreachable)
          )
        )
        "#,
    )
    .expect("parse yield wat");

    let fanout_wasm = wat::parse_str(
        r#"
        (module
          (type $f0 (func (result i32)))
          (type $c0 (cont $f0))
          (tag $pause)
          (table $parked 5000 (ref null $c0))
          (elem declare func $worker)

          (func $worker (type $f0) (result i32)
            (suspend $pause)
            (i32.const 1)
          )

          (func (export "fanout") (param $n i32) (result i32)
            (local $i i32)
            (local $sum i32)
            (local $k (ref null $c0))
            ;; Park N simultaneous suspended continuations
            (loop $park_lp
              (if (i32.lt_s (local.get $i) (local.get $n))
                (then
                  (block $on_p (result (ref $c0))
                    (drop (resume $c0 (on $pause $on_p) (cont.new $c0 (ref.func $worker))))
                    (unreachable)
                  )
                  (local.set $k)
                  (table.set $parked (local.get $i) (local.get $k))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $park_lp)
                )
              )
            )
            ;; Resume all N to completion (releasing N stacks; N-100 overflow warm pool!)
            (local.set $i (i32.const 0))
            (loop $res_lp
              (if (i32.lt_s (local.get $i) (local.get $n))
                (then
                  (local.set $k (table.get $parked (local.get $i)))
                  (table.set $parked (local.get $i) (ref.null $c0))
                  (local.set $sum (i32.add (local.get $sum) (resume $c0 (local.get $k))))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $res_lp)
                )
              )
            )
            (local.get $sum)
          )
        )
        "#,
    )
    .expect("parse fanout wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg
        .total_stacks(5000)
        .max_unused_warm_slots(100)
        .async_stack_keep_resident(64 * 1024);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .cont_stack_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    // 1. Measure steady-state resume/suspend round-trip latency (200,000 yields).
    {
        let module = Module::new(&engine, &yield_wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let drive = inst
            .get_typed_func::<i32, i32>(&mut store, "drive")
            .unwrap();
        assert_eq!(drive.call(&mut store, 1_000).unwrap(), 500_500);

        let n = 200_000i32;
        let t0 = Instant::now();
        let got = drive.call(&mut store, n).unwrap();
        let dt = t0.elapsed();
        let expected = (i64::from(n) * (i64::from(n) + 1) / 2) as i32;
        assert_eq!(got, expected);
        let ns_per_rt = dt.as_nanos() as f64 / f64::from(n);
        eprintln!(
            "[bench] resume+suspend round-trip ({n} yields): {:.2} ms ({:.1} ns/round-trip)",
            dt.as_secs_f64() * 1e3,
            ns_per_rt
        );
    }

    // 2. Measure N = 5,000 simultaneous pooled fan-out with keep_resident = 64 KiB,
    //    max_unused_warm_slots = 100 (4,900 overflow stacks must skip scrub_for_reuse!).
    {
        let module = Module::new(&engine, &fanout_wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let fanout = inst
            .get_typed_func::<i32, i32>(&mut store, "fanout")
            .unwrap();
        // Warm up the 100 warm slots first.
        assert_eq!(fanout.call(&mut store, 100).unwrap(), 100);
        let t0 = Instant::now();
        assert_eq!(fanout.call(&mut store, 5_000).unwrap(), 5_000);
        let dt_w1 = t0.elapsed();
        let t1 = Instant::now();
        assert_eq!(fanout.call(&mut store, 5_000).unwrap(), 5_000);
        let dt_w2 = t1.elapsed();
        eprintln!(
            "[bench] N=5000 pooled cont fan-out (64 KiB cont_stack, keep_resident=64 KiB, warm=100): wave1={:.2} ms, wave2={:.2} ms",
            dt_w1.as_secs_f64() * 1e3,
            dt_w2.as_secs_f64() * 1e3
        );
        let metrics = engine.pooling_allocator_metrics().unwrap();
        assert_eq!(metrics.stacks(), 0);
        assert_eq!(metrics.warm_stack_slots(), 100);
    }

    // 3. Measure steady-state peer-to-peer `switch` ping-pong latency (200,000 hops).
    {
        let switch_wasm = wat::parse_str(
            r#"
            (module
              (rec
                (type $f_ping (func (param i32 (ref null $c_pong)) (result i32)))
                (type $c_ping (cont $f_ping))
                (type $f_pong (func (param i32 (ref null $c_ping)) (result i32)))
                (type $c_pong (cont $f_pong))
              )
              (tag $sw (result i32))
              (elem declare func $ping $pong)

              (func $ping (type $f_ping) (param $n i32) (param $peer (ref null $c_pong)) (result i32)
                (loop $lp
                  (if (i32.le_s (local.get $n) (i32.const 0))
                    (then (return (local.get $n)))
                  )
                  (i32.sub (local.get $n) (i32.const 1))
                  (local.get $peer)
                  (switch $c_pong $sw)
                  (local.set $peer)
                  (local.set $n)
                  (br $lp)
                )
                (unreachable)
              )

              (func $pong (type $f_pong) (param $n i32) (param $peer (ref null $c_ping)) (result i32)
                (loop $lp
                  (if (i32.le_s (local.get $n) (i32.const 0))
                    (then (return (local.get $n)))
                  )
                  (i32.sub (local.get $n) (i32.const 1))
                  (local.get $peer)
                  (switch $c_ping $sw)
                  (local.set $peer)
                  (local.set $n)
                  (br $lp)
                )
                (unreachable)
              )

              (func (export "ping_pong") (param $hops i32) (result i32)
                (local $kp (ref $c_ping))
                (local $kq (ref $c_pong))
                (local.set $kp (cont.new $c_ping (ref.func $ping)))
                (local.set $kq (cont.new $c_pong (ref.func $pong)))
                (resume $c_ping (on $sw switch)
                  (local.get $hops)
                  (local.get $kq)
                  (local.get $kp))
              )
            )
            "#,
        )
        .expect("parse switch ping-pong wat");
        let module = Module::new(&engine, &switch_wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let ping_pong = inst
            .get_typed_func::<i32, i32>(&mut store, "ping_pong")
            .unwrap();
        assert_eq!(ping_pong.call(&mut store, 1_000).unwrap(), 0);
        // Clean up the abandoned peer continuation from warmup before timing.
        store.gc(None).unwrap();

        let hops = 200_000i32;
        let t0 = Instant::now();
        assert_eq!(ping_pong.call(&mut store, hops).unwrap(), 0);
        let dt = t0.elapsed();
        let ns_per_hop = dt.as_nanos() as f64 / f64::from(hops);
        eprintln!(
            "[bench] switch ping-pong ({hops} hops): {:.2} ms ({:.1} ns/hop)",
            dt.as_secs_f64() * 1e3,
            ns_per_hop
        );
        store.gc(None).unwrap();
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
    }
}

// =========================================================================
// 13. Cooperative Async (`call_async` / `func_wrap_async` / `fuel_async_yield_interval`)
//     Bridged Directly Through Active Wasm Continuation Fibers
// =========================================================================

fn test_noop_waker() -> std::task::Waker {
    use std::task::{RawWaker, RawWakerVTable, Waker};
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

struct YieldN<T> {
    remaining: usize,
    value: Option<T>,
}

impl<T: Unpin> std::future::Future for YieldN<T> {
    type Output = T;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if self.remaining > 0 {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(self.value.take().expect("YieldN polled after Ready"))
        }
    }
}

fn poll_until_ready_checking_tls<F: std::future::Future>(fut: F) -> (F::Output, usize) {
    let mut fut = std::pin::pin!(fut);
    let waker = test_noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    let mut pending_count = 0usize;
    loop {
        assert!(
            !wtime_aot_host::signal::has_active_wasm_frame(),
            "TLS ACTIVE_FRAME must be detached before every CallAsync::poll"
        );
        match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(out) => {
                assert!(
                    !wtime_aot_host::signal::has_active_wasm_frame(),
                    "TLS ACTIVE_FRAME must be detached after CallAsync completion"
                );
                return (out, pending_count);
            }
            std::task::Poll::Pending => {
                assert!(
                    !wtime_aot_host::signal::has_active_wasm_frame(),
                    "TLS ACTIVE_FRAME must be detached on Poll::Pending"
                );
                pending_count += 1;
            }
        }
    }
}

#[test]
fn call_async_func_wrap_async_inside_nested_continuations_with_gc_and_tls_frame_detach() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (type $f_c2 (func (param i32) (result i32)))
          (type $c2   (cont $f_c2))
          (type $f_c2_res (func (param i32) (result i32)))
          (type $c2_res   (cont $f_c2_res))
          (type $f_c1 (func (param i32) (result i32)))
          (type $c1   (cont $f_c1))

          (import "env" "async_add" (func $async_add (param i32) (result i32)))
          (import "env" "async_gc_add" (func $async_gc_add (param i32) (result i32)))

          (tag $yield (param i32) (result i32))

          (elem declare func $inner_worker $mid_worker)

          (func $inner_worker (type $f_c2) (param $x i32) (result i32)
            (local $b (ref $box))
            (local $a i32)
            (local $r i32)
            ;; Live GC struct on C2 stack across async host import + copying GC + Wasm suspend
            (local.set $b (struct.new $box (local.get $x)))
            (local.set $a (call $async_gc_add (struct.get $box 0 (local.get $b))))
            (local.set $r (suspend $yield (local.get $a)))
            (i32.add
              (call $async_add (i32.add (local.get $r) (struct.get $box 0 (local.get $b))))
              (i32.const 1))
          )

          (func $mid_worker (type $f_c1) (param $x i32) (result i32)
            (local $b (ref $box))
            (local $k (ref null $c2_res))
            (local $yielded i32)
            (local $host_reply i32)
            (local.set $b (struct.new $box (i32.mul (local.get $x) (i32.const 10))))
            (block $on_yield (result i32 (ref $c2_res))
              (return
                (resume $c2 (on $yield $on_yield)
                  (local.get $x)
                  (cont.new $c2 (ref.func $inner_worker))))
            )
            (local.set $k)
            (local.set $yielded)
            ;; Call another async host import directly from C1 while C2 is suspended!
            (local.set $host_reply (call $async_gc_add (local.get $yielded)))
            (i32.add
              (struct.get $box 0 (local.get $b))
              (resume $c2_res (local.get $host_reply) (local.get $k)))
          )

          (func (export "run") (param $x i32) (result i32)
            (local $b (ref $box))
            (local.set $b (struct.new $box (i32.mul (local.get $x) (i32.const 100))))
            (i32.add
              (struct.get $box 0 (local.get $b))
              (resume $c1 (local.get $x) (cont.new $c1 (ref.func $mid_worker))))
          )
        )
        "#,
    )
    .expect("parse nested async cont wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(8).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .collector(wtime_aot_host::Collector::Copying)
        .gc_heap_initial_size(64 * 1024)
        .cont_stack_size(128 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();

    let mut linker = Linker::<()>::new(&engine);
    linker
        .func_wrap_async("env", "async_add", |_caller, v: i32| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(Ok(v + 7)),
            })
        })
        .unwrap();
    linker
        .func_wrap_async("env", "async_gc_add", |mut caller, v: i32| {
            Box::new(async move {
                // Trigger moving GC both before AND after awaiting to verify live GC root
                // relocation across C2 -> C1 -> F0 stacks.
                caller.gc(None)?;
                let mid = YieldN {
                    remaining: 2,
                    value: Some(v + 3),
                }
                .await;
                caller.gc(None)?;
                Ok(mid)
            })
        })
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();

    // Trace for x = 5:
    //  F0 box = 500
    //  C1 box = 50
    //  C2 box = 5
    //  a = async_gc_add(5) = 8 -> suspend $yield(8)
    //  C1 receives 8 -> host_reply = async_gc_add(8) = 11 -> resume C2 with 11
    //  C2: async_add(11 + 5) + 1 = (16 + 7) + 1 = 24
    //  C1: 50 + 24 = 74
    //  F0: 500 + 74 = 574
    let (res, yields) = poll_until_ready_checking_tls(run.call_async(&mut store, 5));
    assert_eq!(res.unwrap(), 574);
    assert_eq!(yields, 6, "expected 2 yields per async import x 3 calls");

    let metrics = engine.pooling_allocator_metrics().unwrap();
    assert_eq!(
        metrics.stacks(),
        0,
        "all async and cont stacks must be reclaimed"
    );
}

#[test]
fn call_async_continuation_persists_across_call_async_invocations_and_host_func_in_cont_new() {
    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_w (func (param i32) (result i32)))
          (type $c_w (cont $f_w))
          (type $f_host (func (param i32) (result i32)))
          (type $c_host (cont $f_host))

          (import "env" "async_step" (func $async_step (param i32) (result i32)))
          (tag $pause (param i32) (result i32))

          (global $parked (mut (ref null $c_w)) (ref.null $c_w))
          (elem declare func $worker $async_step)

          (func $worker (type $f_w) (param $x i32) (result i32)
            (local $s1 i32)
            (local $in2 i32)
            (local $s2 i32)
            ;; Async import inside CallAsync #1
            (local.set $s1 (call $async_step (local.get $x)))
            ;; Park across CallAsync #1 -> CallAsync #2 boundary
            (local.set $in2 (suspend $pause (local.get $s1)))
            ;; Async import inside CallAsync #2 (different outer CallAsync fiber!)
            (local.set $s2 (call $async_step (i32.add (local.get $s1) (local.get $in2))))
            (local.get $s2)
          )

          (func (export "phase1") (param $x i32) (result i32)
            (local $k (ref null $c_w))
            (local $v i32)
            (block $on_pause (result i32 (ref $c_w))
              (return
                (resume $c_w (on $pause $on_pause)
                  (local.get $x)
                  (cont.new $c_w (ref.func $worker))))
            )
            (local.set $k)
            (local.set $v)
            (global.set $parked (local.get $k))
            (local.get $v)
          )

          (func (export "phase2") (param $y i32) (result i32)
            (local $k (ref null $c_w))
            (local.set $k (global.get $parked))
            (global.set $parked (ref.null $c_w))
            (resume $c_w (local.get $y) (local.get $k))
          )

          ;; Wrap an async host import directly in `cont.new` and resume it under `call_async`.
          (func (export "host_in_cont") (param $x i32) (result i32)
            (resume $c_host (local.get $x) (cont.new $c_host (ref.func $async_step)))
          )
        )
        "#,
    )
    .expect("parse cross-call-async wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(4).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .cont_stack_size(128 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();

    let mut linker = Linker::<()>::new(&engine);
    linker
        .func_wrap_async("env", "async_step", |_caller, v: i32| {
            Box::new(YieldN {
                remaining: 2,
                value: Some(Ok(v * 2 + 1)),
            })
        })
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let phase1 = inst
        .get_typed_func::<i32, i32>(&mut store, "phase1")
        .unwrap();
    let phase2 = inst
        .get_typed_func::<i32, i32>(&mut store, "phase2")
        .unwrap();
    let host_in_cont = inst
        .get_typed_func::<i32, i32>(&mut store, "host_in_cont")
        .unwrap();

    // CallAsync #1 starts the continuation, awaits async_step(10) = 21, and parks the cont.
    let (r1, y1) = poll_until_ready_checking_tls(phase1.call_async(&mut store, 10));
    assert_eq!(r1.unwrap(), 21);
    assert_eq!(y1, 2);
    // 1 parked continuation stack remains active in global $parked.
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 1);

    // CallAsync #2 resumes the parked continuation on a completely different CallAsync fiber,
    // which awaits async_step(21 + 4) = 51 and completes!
    let (r2, y2) = poll_until_ready_checking_tls(phase2.call_async(&mut store, 4));
    assert_eq!(r2.unwrap(), 51);
    assert_eq!(y2, 2);
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);

    // Direct `cont.new` wrapping an async host import!
    let (r3, y3) = poll_until_ready_checking_tls(host_in_cont.call_async(&mut store, 15));
    assert_eq!(r3.unwrap(), 31);
    assert_eq!(y3, 2);
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
}

#[test]
fn call_async_fuel_async_yield_interval_inside_continuation_and_cancellation_drop() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (type $f_spin (func (param i32) (result i32)))
          (type $c_spin (cont $f_spin))
          (type $f_wait (func (result i32)))
          (type $c_wait (cont $f_wait))

          (import "env" "wait_forever" (func $wait_forever (result i32)))
          (elem declare func $spin_worker $inner_wait $outer_wait)

          (func $spin_worker (type $f_spin) (param $n i32) (result i32)
            (local $i i32)
            (local $b (ref $box))
            (local.set $b (struct.new $box (i32.const 0)))
            (loop $lp
              (if (i32.lt_s (local.get $i) (local.get $n))
                (then
                  (struct.set $box 0 (local.get $b)
                    (i32.add (struct.get $box 0 (local.get $b)) (i32.const 1)))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $lp)
                )
              )
            )
            (struct.get $box 0 (local.get $b))
          )

          (func (export "run_spin") (param $n i32) (result i32)
            (resume $c_spin (local.get $n) (cont.new $c_spin (ref.func $spin_worker)))
          )

          (func $inner_wait (type $f_wait) (result i32)
            (call $wait_forever)
          )

          (func $outer_wait (type $f_wait) (result i32)
            (resume $c_wait (cont.new $c_wait (ref.func $inner_wait)))
          )

          (func (export "nested_wait") (result i32)
            (resume $c_wait (cont.new $c_wait (ref.func $outer_wait)))
          )
        )
        "#,
    )
    .expect("parse fuel + cancel wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(4).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .consume_fuel(true)
        .cont_stack_size(128 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    struct PendingWithDrop(Option<DropFlag>);
    impl std::future::Future for PendingWithDrop {
        type Output = wtime_aot_host::Result<i32>;
        fn poll(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let _ = &self.0;
            std::task::Poll::Pending
        }
    }

    let dropped_flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&dropped_flag);
    let mut linker = Linker::<()>::new(&engine);
    linker
        .func_wrap_async("env", "wait_forever", move |_caller, ()| {
            let flag = Arc::clone(&flag_clone);
            Box::new(PendingWithDrop(Some(DropFlag(flag))))
        })
        .unwrap();

    let mut store = Store::new(&engine, ());
    store.set_fuel(1_000_000).unwrap();
    store.fuel_async_yield_interval(Some(200)).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let run_spin = inst
        .get_typed_func::<i32, i32>(&mut store, "run_spin")
        .unwrap();
    let nested_wait = inst
        .get_typed_func::<(), i32>(&mut store, "nested_wait")
        .unwrap();

    // 1. Fuel async yield slices directly inside a Wasm continuation fiber.
    let (res, yields) = poll_until_ready_checking_tls(run_spin.call_async(&mut store, 2_000));
    assert_eq!(res.unwrap(), 2_000);
    assert!(
        yields >= 5,
        "expected cooperative fuel yields inside ContFiber, got {yields}"
    );
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);

    // 2. Dropping a CallAsync while paused inside 2 nested ContFibers at an async import
    //    must cooperatively unwind C2 -> C1 -> F0, drop the inner Rust future, and reclaim all 3 stacks.
    {
        let mut fut = std::pin::pin!(nested_wait.call_async(&mut store, ()));
        let waker = test_noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        assert!(!wtime_aot_host::signal::has_active_wasm_frame());
        assert!(!dropped_flag.load(Ordering::SeqCst));
        // F0 + C1 + C2 = 3 active stacks while suspended!
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 3);
    }
    assert!(
        dropped_flag.load(Ordering::SeqCst),
        "dropping CallAsync must drop the suspended async future inside nested ContFibers"
    );
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());
    assert_eq!(
        engine.pooling_allocator_metrics().unwrap().stacks(),
        0,
        "all 3 stacks (F0 + C1 + C2) must be reclaimed on CallAsync::drop"
    );

    // 3. Dropping a CallAsync while paused mid-loop on a fuel_async_yield_interval inside a ContFiber.
    store.set_fuel(1_000_000).unwrap();
    {
        let mut fut = std::pin::pin!(run_spin.call_async(&mut store, 100_000));
        let waker = test_noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));
        assert!(!wtime_aot_host::signal::has_active_wasm_frame());
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 2);
    }
    assert!(!wtime_aot_host::signal::has_active_wasm_frame());
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);

    // 4. Store remains healthy after both cancellations.
    store.set_fuel(1_000_000).unwrap();
    let (res_after, _) = poll_until_ready_checking_tls(run_spin.call_async(&mut store, 500));
    assert_eq!(res_after.unwrap(), 500);
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
}

#[test]
fn call_async_switch_with_async_imports_and_sync_callback_boundary_guard() {
    let wasm = wat::parse_str(
        r#"
        (module
          (rec
            (type $f_ping (func (param i32 (ref null $c_pong)) (result i32)))
            (type $c_ping (cont $f_ping))
            (type $f_pong (func (param i32 (ref null $c_ping)) (result i32)))
            (type $c_pong (cont $f_pong))
          )
          (type $f_peer (func (param i32) (result i32)))
          (type $c_peer (cont $f_peer))

          (import "env" "async_inc" (func $async_inc (param i32) (result i32)))
          (import "env" "sync_reenter" (func $sync_reenter (param i32) (result i32)))

          (tag $sw (result i32))
          (elem declare func $ping $pong $call_async_worker $call_sync_then_cont)

          (func $ping (type $f_ping) (param $v i32) (param $other (ref null $c_pong)) (result i32)
            (local $x i32)
            (local.set $x (call $async_inc (local.get $v)))
            ;; Switch to $pong, passing $x + 10 and receiving $pong's switched-back reply
            (i32.add (local.get $x) (i32.const 10))
            (local.get $other)
            (switch $c_pong $sw)
            (local.set $other)
            (local.set $x)
            (call $async_inc (local.get $x))
          )

          (func $pong (type $f_pong) (param $v i32) (param $other (ref null $c_ping)) (result i32)
            (local $x i32)
            (local.set $x (call $async_inc (local.get $v)))
            ;; Switch back to $ping with $x * 2
            (i32.mul (local.get $x) (i32.const 2))
            (local.get $other)
            (switch $c_ping $sw)
            (drop)
            (drop)
            (unreachable)
          )

          (func (export "run_switch") (param $start i32) (result i32)
            (local $kp (ref $c_ping))
            (local $kq (ref $c_pong))
            (local.set $kp (cont.new $c_ping (ref.func $ping)))
            (local.set $kq (cont.new $c_pong (ref.func $pong)))
            (resume $c_ping (on $sw switch) (local.get $start) (local.get $kq) (local.get $kp))
          )

          (func $call_async_worker (type $f_peer) (param $v i32) (result i32)
            (call $async_inc (local.get $v))
          )

          (func (export "call_async_in_cont") (param $v i32) (result i32)
            (resume $c_peer (local.get $v) (cont.new $c_peer (ref.func $call_async_worker)))
          )

          (func $call_sync_then_cont (type $f_peer) (param $v i32) (result i32)
            (call $sync_reenter (local.get $v))
          )

          (func (export "cont_sync_cont_async") (param $v i32) (result i32)
            (resume $c_peer (local.get $v) (cont.new $c_peer (ref.func $call_sync_then_cont)))
          )
        )
        "#,
    )
    .expect("parse switch + sync guard wat");

    let engine = default_engine(OptLevel::Speed);
    let module = Module::new(&engine, &wasm).unwrap();

    #[derive(Default)]
    struct State {
        call_async_in_cont: Option<wtime_aot_host::Func>,
    }

    let mut linker = Linker::<State>::new(&engine);
    linker
        .func_wrap_async("env", "async_inc", |_caller, v: i32| {
            Box::new(YieldN {
                remaining: 1,
                value: Some(Ok(v + 1)),
            })
        })
        .unwrap();
    linker
        .func_wrap(
            "env",
            "sync_reenter",
            |mut caller: wtime_aot_host::Caller<'_, State>, v: i32| {
                let f = caller
                    .data()
                    .call_async_in_cont
                    .unwrap()
                    .typed::<i32, i32>(&caller)?;
                f.call(&mut caller, v)
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, State::default());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let call_async_in_cont_dyn = inst.get_func(&mut store, "call_async_in_cont").unwrap();
    store.data_mut().call_async_in_cont = Some(call_async_in_cont_dyn);

    let run_switch = inst
        .get_typed_func::<i32, i32>(&mut store, "run_switch")
        .unwrap();
    let call_async_in_cont = inst
        .get_typed_func::<i32, i32>(&mut store, "call_async_in_cont")
        .unwrap();
    let cont_sync_cont_async = inst
        .get_typed_func::<i32, i32>(&mut store, "cont_sync_cont_async")
        .unwrap();

    // 1. Cooperative ping-pong `switch` between peer continuations both calling `func_wrap_async`:
    //    ping(5): async_inc(5)=6 -> switch to pong(16) -> pong: async_inc(16)=17 -> switch back
    //    to ping(34) -> ping: async_inc(34)=35 (3 async yields total across both continuations!).
    let (res, yields) = poll_until_ready_checking_tls(run_switch.call_async(&mut store, 5));
    assert_eq!(res.unwrap(), 35);
    assert_eq!(yields, 3);

    // 2. Calling `func_wrap_async` inside a ContFiber from synchronous `.call()` MUST fail cleanly.
    let err_sync = call_async_in_cont
        .call(&mut store, 1)
        .expect_err("sync call into async import inside ContFiber must fail");
    assert!(
        err_sync
            .to_string()
            .contains("cannot be invoked synchronously"),
        "unexpected error: {err_sync:#}"
    );

    // 3. Calling `func_wrap_async` inside a nested ContFiber launched beneath a synchronous host
    //    callback (`F0 -> Cont C1 -> sync_reenter -> Cont C2 -> async_inc`) MUST fail cleanly.
    let (res_guard, _) =
        poll_until_ready_checking_tls(cont_sync_cont_async.call_async(&mut store, 1));
    let err_guard = res_guard.expect_err("async import beneath sync host callback must fail");
    assert!(
        err_guard
            .to_string()
            .contains("beneath a synchronous host callback"),
        "unexpected error: {err_guard:#}"
    );

    // 4. Cross-Store isolation: a synchronous `.call()` on Store B inside Store A's async callback
    //    MUST NOT hijack Store A's active async fiber.
    let mut store_b = Store::new(&engine, State::default());
    let inst_b = linker.instantiate(&mut store_b, &module).unwrap();
    let fn_b = inst_b
        .get_typed_func::<i32, i32>(&mut store_b, "call_async_in_cont")
        .unwrap();

    let mut linker_a =
        Linker::<Option<(Store<State>, wtime_aot_host::TypedFunc<i32, i32>)>>::new(&engine);
    linker_a
        .func_wrap_async("env", "async_inc", |mut caller, v: i32| {
            Box::new(async move {
                let (sb, fb) = caller.data_mut().as_mut().unwrap();
                let err = fb
                    .call(sb, v)
                    .expect_err("Store B sync call must not hijack Store A's async fiber");
                assert!(
                    err.to_string().contains("cannot be invoked synchronously"),
                    "unexpected cross-store error: {err:#}"
                );
                Ok(v + 100)
            })
        })
        .unwrap();
    linker_a
        .func_wrap("env", "sync_reenter", |v: i32| v)
        .unwrap();

    let mut store_a = Store::new(&engine, Some((store_b, fn_b)));
    let inst_a = linker_a.instantiate(&mut store_a, &module).unwrap();
    let fn_a = inst_a
        .get_typed_func::<i32, i32>(&mut store_a, "call_async_in_cont")
        .unwrap();
    let (res_a, _) = poll_until_ready_checking_tls(fn_a.call_async(&mut store_a, 7));
    assert_eq!(res_a.unwrap(), 107);
}

// =========================================================================
// 14. Host-Captured `suspend` / `resume` API (`RunOutcome` & `HostSuspension`)
// =========================================================================

#[test]
fn host_resumable_call_multi_yield_gc_relocation_and_fuel() {
    use wtime_aot_host::{Collector, RunOutcome};

    let wasm = wat::parse_str(
        r#"
        (module
          (type $box (struct (field (mut i32))))
          (tag $ask (export "ask") (param i32 (ref $box)) (result i32))

          (func (export "driver") (param $seed i32) (result i32)
            (local $b (ref $box))
            (local $r1 i32)
            (local $r2 i32)
            (local.set $b (struct.new $box (local.get $seed)))
            (local.set $r1 (suspend $ask (local.get $seed) (local.get $b)))
            (struct.set $box 0 (local.get $b)
              (i32.add (struct.get $box 0 (local.get $b)) (local.get $r1)))
            (local.set $r2 (suspend $ask (struct.get $box 0 (local.get $b)) (local.get $b)))
            (i32.add (struct.get $box 0 (local.get $b)) (local.get $r2))
          )
        )
        "#,
    )
    .expect("parse host resumable wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(4).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
        .collector(Collector::Copying)
        .gc_heap_initial_size(64 * 1024)
        .consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();

    let mut store = Store::new(&engine, ());
    store.set_fuel(10_000).unwrap();
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let ask_tag = inst.get_tag(&mut store, "ask").unwrap();
    let driver = inst
        .get_typed_func::<i32, i32>(&mut store, "driver")
        .unwrap();

    // Yield 1: receives (10, $box(10))
    let s1 = driver
        .call_resumable(&mut store, 10)
        .unwrap()
        .into_suspended()
        .expect("first suspend");
    assert_eq!(s1.tag(), ask_tag);
    assert_eq!(s1.payload().len(), 2);
    assert_eq!(s1.payload()[0].i32(), Some(10));
    let fuel_after_s1 = store.get_fuel().unwrap();
    assert!(
        fuel_after_s1 < 10_000,
        "fuel must be synced on host suspend"
    );

    // Force copying GC while HostSuspension is alive: MUST NOT reclaim the suspended fiber AND
    // MUST relocate both the stack-held `$box` and the payload `$box`!
    store.gc(None).unwrap();
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 1);
    let box1 = s1.payload()[1]
        .anyref()
        .flatten()
        .unwrap()
        .as_struct(&store)
        .unwrap()
        .unwrap();
    assert_eq!(box1.field(&mut store, 0).unwrap().i32(), Some(10));

    // Yield 2: resume with 5 -> $box becomes 15, suspends with (15, $box(15))
    let s2 = s1
        .resume(&mut store, &[Val::I32(5)])
        .unwrap()
        .into_suspended()
        .expect("second suspend");
    assert_eq!(s2.tag(), ask_tag);
    assert_eq!(s2.payload()[0].i32(), Some(15));
    store.gc(None).unwrap();

    // Final resume with 27 -> returns 15 + 27 = 42
    let out = s2.resume(&mut store, &[Val::I32(27)]).unwrap();
    assert!(matches!(out, RunOutcome::Returned(42)));
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
}

#[test]
fn host_resumable_concurrent_tasks_bubbling_tags_throw_and_into_cont_ref() {
    use wtime_aot_host::RunOutcome;

    let wasm = wat::parse_str(
        r#"
        (module
          (type $f_inner (func (param i32) (result i32)))
          (type $c_inner (cont $f_inner))
          (type $f_res (func (param i32) (result i32)))
          (type $c_res (cont $f_res))

          (tag $host_io (export "host_io") (param i32) (result i32))
          (tag $inner_only (export "inner_only") (param i32) (result i32))
          (tag $err_tag (export "err_tag") (param i32))

          (elem declare func $leaf)

          (func $leaf (type $f_inner) (param $x i32) (result i32)
            (local $a i32)
            (local $b i32)
            (block $caught (result i32)
              (try_table (result i32) (catch $err_tag $caught)
                ;; Inner suspend handled by Wasm wrapper
                (local.set $a (suspend $inner_only (local.get $x)))
                ;; Outer suspend bubbles through Wasm `resume` straight to the Rust host!
                (local.set $b (suspend $host_io (local.get $a)))
                (i32.add (local.get $a) (local.get $b))
              )
              (return)
            )
            (i32.mul (i32.const 1000))
          )

          (func (export "task") (param $x i32) (result i32)
            (local $k (ref null $c_res))
            (local $v i32)
            (block $on_inner (result i32 (ref $c_res))
              (return
                (resume $c_inner (on $inner_only $on_inner)
                  (local.get $x)
                  (cont.new $c_inner (ref.func $leaf))))
            )
            (local.set $k)
            (local.set $v)
            (resume $c_res (i32.add (local.get $v) (i32.const 1)) (local.get $k))
          )

          (func (export "raw_suspend_inner") (param $x i32) (result i32)
            (suspend $inner_only (local.get $x))
          )

          (func (export "resume_from_wasm") (param $k (ref $c_res)) (param $v i32) (result i32)
            (resume $c_res (local.get $v) (local.get $k))
          )
        )
        "#,
    )
    .expect("parse host resumable advanced wat");

    let mut pool_cfg = PoolingAllocationConfig::new();
    pool_cfg.total_stacks(8).async_stack_keep_resident(0);
    let mut cfg = Config::new();
    cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg));
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();

    let mut store = Store::new(&engine, ());
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let host_io = inst.get_tag(&mut store, "host_io").unwrap();
    let err_tag = inst.get_tag(&mut store, "err_tag").unwrap();
    let task_fn = inst.get_typed_func::<i32, i32>(&mut store, "task").unwrap();
    let raw_inner = inst
        .get_typed_func::<i32, i32>(&mut store, "raw_suspend_inner")
        .unwrap();
    let resume_from_wasm = inst.get_func(&mut store, "resume_from_wasm").unwrap();

    // 1. Tag-filtered `call_resumable_tags`: only `$host_io` suspends to host; `$inner_only`
    //    without a Wasm handler traps with `Trap::UnhandledTag`!
    let err_unhandled = raw_inner
        .call_resumable_tags(&mut store, 7, &[host_io])
        .expect_err("non-listed tag must trap");
    assert_eq!(
        err_unhandled.downcast_ref::<Trap>().copied(),
        Some(Trap::UnhandledTag)
    );

    // 2. Multiplex TWO concurrent host-suspended tasks on the same Store (both bubbling through
    //    inner Wasm `resume` prompts!):
    let t1 = task_fn
        .call_resumable_tags(&mut store, 10, &[host_io])
        .unwrap()
        .into_suspended()
        .expect("task 1 suspended");
    let t2 = task_fn
        .call_resumable_tags(&mut store, 20, &[host_io])
        .unwrap()
        .into_suspended()
        .expect("task 2 suspended");
    assert_eq!(t1.payload()[0].i32(), Some(11));
    assert_eq!(t2.payload()[0].i32(), Some(21));

    // Interleave: resume t2 via `resume_throw` (caught by `$leaf`'s `try_table` -> 9 * 1000 = 9000)
    let r2 = t2
        .resume_throw(&mut store, &err_tag, &[Val::I32(9)])
        .unwrap();
    assert!(matches!(r2, RunOutcome::Returned(9000)));

    // Resume t1 normally -> 11 + 31 = 42
    let r1 = t1.resume(&mut store, &[Val::I32(31)]).unwrap();
    assert!(matches!(r1, RunOutcome::Returned(42)));

    // 3. Hand a host-captured suspension back to Wasm via `into_cont_ref` and resume in Wasm!
    let t3 = task_fn
        .call_resumable(&mut store, 5)
        .unwrap()
        .into_suspended()
        .expect("task 3 suspended");
    assert_eq!(t3.payload()[0].i32(), Some(6));
    let cont_ref = t3.into_cont_ref(&mut store).unwrap();
    let mut wasm_out = [Val::I32(0)];
    resume_from_wasm
        .call(
            &mut store,
            &[Val::ContRef(Some(cont_ref)), Val::I32(100)],
            &mut wasm_out,
        )
        .unwrap();
    assert_eq!(wasm_out[0].i32(), Some(106));

    // 4. `abort()` and dropped `HostSuspension` cleanly unblock `StoreSnapshot` & reclaim stacks!
    let t4 = task_fn
        .call_resumable(&mut store, 1)
        .unwrap()
        .into_suspended()
        .expect("task 4 suspended");
    assert!(
        store.capture_snapshot(&[] as &[Rooted<EqRef>]).is_err(),
        "snapshot must fail while HostSuspension is alive"
    );
    t4.abort(&mut store).unwrap();
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
    assert!(store.capture_snapshot(&[] as &[Rooted<EqRef>]).is_ok());

    let t5 = task_fn
        .call_resumable(&mut store, 2)
        .unwrap()
        .into_suspended()
        .expect("task 5 suspended");
    drop(t5);
    // Dropping without calling abort() enqueues unpin; `capture_snapshot` drains & reclaims it!
    assert!(store.capture_snapshot(&[] as &[Rooted<EqRef>]).is_ok());
    assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
}

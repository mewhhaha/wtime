//! Comprehensive end-to-end integration tests for `wtime-aot-host` on native x86-64 `StoreCdylib`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wtime_aot_host::{
    AnyRef, ArrayRef, ArrayRefPre, ArrayType, Caller, CiSiteProfile, Collector, Config,
    CrossModuleInline, Engine, EqRef, ExnRef, ExnRefPre, ExnType, Extern, ExternRef, FieldType,
    GcEphemeron, GcEphemeronUpdate, GcHeapOutOfMemory, I31, Instance, Linker, Memory, MemoryType,
    Module, Mutability, PgoProfile, RootScope, Rooted, SharedMemory, StorageType, Store,
    StoreContextRestore, StoreLimits, StoreLimitsBuilder, StructRef, StructRefPre, StructType, Tag,
    Trap, Val, ValType, WeakAnyRef, pgo_module_hash_lo,
};
#[cfg(target_arch = "x86_64")]
use wtime_aot_host::{Cache, CacheConfig};

fn parse_wat(src: &str) -> Vec<u8> {
    wat::parse_str(src).expect("valid WAT test module")
}

fn default_engine() -> Engine {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_reference_types(true)
        .wasm_exceptions(true)
        .wasm_threads(true)
        .shared_memory(true)
        .wasm_multi_memory(true)
        .wasm_tail_call(true);
    Engine::new(&cfg).expect("engine")
}

#[cfg(target_arch = "x86_64")]
#[test]
fn memory_copy_uses_resolved_ranges_and_checks_bounds_before_skipping() {
    let mut cfg = Config::new();
    cfg.wasm_memory64(true).wasm_multi_memory(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(
        &engine,
        parse_wat(
            r#"(module
              (memory $a (export "a") i64 1 1)
              (memory $b (export "b") i64 1 1)
              (func (export "aa") (param i64 i64 i64)
                (memory.copy $a $a (local.get 0) (local.get 1) (local.get 2)))
              (func (export "bb") (param i64 i64 i64)
                (memory.copy $b $b (local.get 0) (local.get 1) (local.get 2)))
              (func (export "ab") (param i64 i64 i64)
                (memory.copy $b $a (local.get 0) (local.get 1) (local.get 2))))"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let initial: [u8; 128] = std::array::from_fn(|i| i as u8);
    let mut actual = [0; 128];
    for (name, memory) in [("aa", "a"), ("bb", "b")] {
        let copy = instance
            .get_typed_func::<(i64, i64, i64), ()>(&mut store, name)
            .unwrap();
        let mem = instance.get_memory(&mut store, memory).unwrap();
        for (dst, src, len) in [(0, 7, 65), (7, 0, 65), (32, 0, 32), (65, 0, 63), (4, 4, 60)] {
            mem.write(&mut store, 0, &initial).unwrap();
            let mut expected = initial;
            expected.copy_within(src..src + len, dst);
            copy.call(&mut store, (dst as i64, src as i64, len as i64))
                .unwrap();
            mem.read(&store, 0, &mut actual).unwrap();
            assert_eq!(actual, expected, "{name} {dst} <- {src} ({len})");
        }
        copy.call(&mut store, (65536, 65536, 0)).unwrap();
        for args in [
            (65536, 65536, 1),
            (65537, 65537, 0),
            (0, 65535, 2),
            (-1, 0, 1),
        ] {
            let err = copy.call(&mut store, args).unwrap_err();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
        }
    }
    // Equal offsets in different memories still require a copy.
    let b = instance.get_memory(&mut store, "b").unwrap();
    b.write(&mut store, 0, &[0; 128]).unwrap();
    let copy = instance
        .get_typed_func::<(i64, i64, i64), ()>(&mut store, "ab")
        .unwrap();
    copy.call(&mut store, (0, 0, 128)).unwrap();
    b.read(&store, 0, &mut actual).unwrap();
    assert_eq!(actual, initial);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn precompile_layout_preserves_function_identity_and_calls() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"(module
          (import "env" "inc" (func $inc (param i32) (result i32)))
          (global $scale (mut i32) (i32.const 3))
          (func $mul (export "mul") (param i32) (result i32)
            (i32.mul (local.get 0) (global.get $scale)))
          (func $add (export "add") (param i32) (result i32)
            (i32.add (call $inc (local.get 0)) (global.get $scale)))
          (func (export "run") (param i32) (result i32)
            (call $add (call $mul (local.get 0)))))"#,
    );
    let compile = |policy, order: &[u32]| {
        Module::new_with_store_context_restore_and_layout(&engine, &wasm, policy, order)
    };
    for policy in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
        let stock = Module::new_with_store_context_restore(&engine, &wasm, policy).unwrap();
        assert_eq!(
            compile(policy, &[]).unwrap().serialize().unwrap(),
            stock.serialize().unwrap()
        );
    }
    let shared = StoreContextRestore::Shared;
    assert!(compile(shared, &[3]).is_err());
    assert!(compile(shared, &[2, 2]).is_err());
    let module = compile(shared, &[2]).unwrap();
    let definitions: Vec<_> = module.functions().collect();
    assert_eq!(
        definitions
            .iter()
            .map(|f| f.index.as_u32())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        definitions[2].offset + definitions[2].len,
        definitions[0].offset
    );
    assert_eq!(
        definitions[0].offset + definitions[0].len,
        definitions[1].offset
    );
    assert!(definitions.iter().all(|f| f.len > 0));

    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);
    linker.func_wrap("env", "inc", |x: i32| x + 1).unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let run = instance
        .get_typed_func::<i32, i32>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, 7).unwrap(), 25);
}

#[test]
fn tail_argument_area_can_grow_on_each_trip_through_a_cycle() {
    let engine = default_engine();
    // The wider signature spills both integer and vector-class arguments on x64 and AArch64.
    let wasm = parse_wat(
        r#"(module
      (type $box (struct (field i32)))
      (func $narrow (export "run") (param i32) (result i32)
        (return_call $wide (local.get 0)
          (i32.const 2) (i32.const 3) (i32.const 4) (i32.const 5)
          (i32.const 6) (i32.const 7) (i32.const 8) (i32.const 9)
          (f64.const 0) (f64.const 0) (f64.const 0) (f64.const 0)
          (f64.const 0) (f64.const 0) (f64.const 0) (f64.const 0)
          (f64.const 42) (struct.new $box (i32.const 11))))
      (func $wide (param i32 i32 i32 i32 i32 i32 i32 i32 i32
                         f64 f64 f64 f64 f64 f64 f64 f64 f64 (ref $box)) (result i32)
        (if (i32.eqz (local.get 0))
          (then (return (i32.add (i32.add (local.get 8) (i32.trunc_f64_s (local.get 17)))
                                (struct.get $box 0 (local.get 18))))))
        (return_call $narrow (i32.sub (local.get 0) (i32.const 1)))))"#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    assert_eq!(run.call(&mut store, 100_000).unwrap(), 62);
}

#[test]
fn cross_instance_tail_calls_preserve_the_suspended_callers_context() {
    for policy in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
        check_suspended_caller(policy);
    }
}

fn check_suspended_caller(policy: StoreContextRestore) {
    let engine = default_engine();
    let r = parse_wat(
        r#"(module
        (type $sig (func (param i32) (result i32)))
        (table (export "next") 1 funcref)
        (memory 1 4)
        (global $owner (mut i32) (i32.const 200))
        (func (export "hop") (type $sig)
          (if (i32.eqz (local.get 0)) (then (return (global.get $owner))))
          (return_call_indirect (type $sig) (i32.sub (local.get 0) (i32.const 1)) (i32.const 0))))"#,
    );
    let p = parse_wat(
        r#"(module
        (type $sig (func (param i32) (result i32)))
        (import "r" "hop" (func $foreign (type $sig)))
        (import "r" "next" (table 1 funcref))
        (memory 2 4)
        (data (i32.const 0) "*")
        (global $owner (mut i32) (i32.const 11))
        (elem (i32.const 0) func $local)
        (func $local (type $sig)
          (if (i32.eqz (local.get 0)) (then (return (global.get $owner))))
          (return_call $foreign (i32.sub (local.get 0) (i32.const 1))))
        (func $through (type $sig) (return_call $local (local.get 0)))
        (func (export "run") (type $sig)
          (i32.add
            (i32.add (call $through (local.get 0)) (global.get $owner))
            (i32.add (i32.load8_u (i32.const 0)) (memory.size)))))"#,
    );
    let r = Module::new(&engine, &r).unwrap();
    let p = Module::new_with_store_context_restore(&engine, &p, policy).unwrap();
    let mut store = Store::new(&engine, ());
    let r = Instance::new(&mut store, &r, &[]).unwrap();
    let mut linker = Linker::new(&engine);
    for name in ["hop", "next"] {
        let export = r.get_export(&mut store, name).unwrap();
        linker.define(&store, "r", name, export).unwrap();
    }
    let p = linker.instantiate(&mut store, &p).unwrap();
    let run = p.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
    assert_eq!(run.call(&mut store, 100_000).unwrap(), 22 + 42 + 2);
    assert_eq!(run.call(&mut store, 100_001).unwrap(), 211 + 42 + 2);
}

#[test]
fn local_indirect_tail_calls_reuse_frames_and_stack_arguments() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"(module
          (type $sig (func (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
          (table 1 funcref)
          (elem (i32.const 0) func $via_ref)
          (elem declare func $via_table)
          (func $via_ref (type $sig)
            (if (i32.eqz (local.get 0)) (then (return (local.get 8))))
            (return_call_ref $sig (i32.sub (local.get 0) (i32.const 1))
              (local.get 1) (local.get 2) (local.get 3) (local.get 4)
              (local.get 5) (local.get 6) (local.get 7)
              (i32.add (local.get 8) (i32.const 1)) (ref.func $via_table)))
          (func $via_table (type $sig)
            (if (i32.eqz (local.get 0)) (then (return (local.get 8))))
            (return_call_indirect (type $sig) (i32.sub (local.get 0) (i32.const 1))
              (local.get 1) (local.get 2) (local.get 3) (local.get 4)
              (local.get 5) (local.get 6) (local.get 7)
              (i32.add (local.get 8) (i32.const 1)) (i32.const 0)))
          (func (export "run") (param i32) (result i32)
            (call $via_ref (local.get 0) (i32.const 1) (i32.const 2) (i32.const 3)
              (i32.const 4) (i32.const 5) (i32.const 6) (i32.const 7) (i32.const 8))))"#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).unwrap();
    let run = instance
        .get_typed_func::<i32, i32>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, 100_000).unwrap(), 100_008);
}

#[test]
fn multi_module_r_and_p_linking_globals_tables_memory_and_multivalue() {
    let engine = default_engine();

    // Module R: defines GC struct `$box`, mutable GC global `$root`, private memory,
    // funcref table, helper functions, and a 5-return function matching Scriptw's completion ABI.
    let r_wasm = parse_wat(
        r#"
        (module
          (type $box (struct (field (mut i32)) (field (mut i64))))
          (type $binop (func (param i32 i32) (result i32)))
          (memory (export "mem") 1 4)
          (global $g_box (export "g_box") (mut (ref null $box)) (ref.null $box))
          (table $tbl (export "tbl") 4 funcref)
          (elem (i32.const 0) func $add_mul)

          (func $add_mul (export "add_mul") (type $binop)
            (i32.add (i32.mul (local.get 0) (i32.const 3)) (local.get 1)))

          (func $make_box (export "make_box") (param i32 i64) (result (ref $box))
            (struct.new $box (local.get 0) (local.get 1)))

          (func $complete5 (export "complete5") (param i32 i64 (ref null eq))
                (result i32 i64 (ref null eq) i32 i32)
            (local.get 0)
            (i64.add (local.get 1) (i64.const 100))
            (local.get 2)
            (i32.const 1)
            (i32.const 7))
        )
        "#,
    );

    // Module P: imports R's memory, global, table, and functions, plus a host callback.
    let p_wasm = parse_wat(
        r#"
        (module
          (type $box (struct (field (mut i32)) (field (mut i64))))
          (type $binop (func (param i32 i32) (result i32)))
          (import "host" "bump" (func $host_bump (param i32) (result i32)))
          (import "rt" "mem" (memory $m 1 4))
          (import "rt" "g_box" (global $g (mut (ref null $box))))
          (import "rt" "tbl" (table $t 4 funcref))
          (import "rt" "make_box" (func $r_make_box (param i32 i64) (result (ref $box))))
          (import "rt" "complete5" (func $r_complete5
            (param i32 i64 (ref null eq)) (result i32 i64 (ref null eq) i32 i32)))

          (func (export "run") (param i32) (result i32 i64 (ref null eq) i32 i32)
            (local $b (ref $box))
            (local $v i32)
            ;; Call host import
            (local.set $v (call $host_bump (local.get 0)))
            ;; Write into R's private memory
            (i32.store (i32.const 64) (local.get $v))
            ;; Cross-module call_indirect via R's table
            (local.set $v (call_indirect $t (type $binop) (local.get $v) (i32.const 5) (i32.const 0)))
            ;; Cross-module GC struct allocation & shared mutable global update
            (local.set $b (call $r_make_box (local.get $v) (i64.const 777)))
            (global.set $g (local.get $b))
            ;; Cross-module tail call returning 5 values!
            (return_call $r_complete5 (local.get $v) (i64.const 23) (local.get $b)))
        )
        "#,
    );

    // Also test Module::serialize -> Module::deserialize round-trip on R!
    let r_mod_orig = Module::new(&engine, &r_wasm).expect("compile R");
    let serialized = r_mod_orig.serialize().expect("serialize R");
    let r_mod = unsafe { Module::deserialize(&engine, &serialized) }.expect("deserialize R");
    let p_mod = Module::new(&engine, &p_wasm).expect("compile P");

    let mut store = Store::new(&engine, 10i32);
    let r_inst = Instance::new(&mut store, &r_mod, &[]).expect("instantiate R");

    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("host", "bump", |mut caller: Caller<'_, i32>, x: i32| {
            *caller.data_mut() += 1;
            x + *caller.data()
        })
        .unwrap();
    for name in ["mem", "g_box", "tbl", "make_box", "complete5"] {
        let exp = r_inst.get_export(&mut store, name).expect("R export");
        linker.define(&store, "rt", name, exp).unwrap();
    }

    let p_inst = linker
        .instantiate(&mut store, &p_mod)
        .expect("instantiate P");
    let run = p_inst
        .get_typed_func::<i32, (i32, i64, Option<Rooted<EqRef>>, i32, i32)>(&mut store, "run")
        .expect("typed run");

    let (tag, scalar, eq_ref, kind, target) = run.call(&mut store, 4).expect("call run");
    // host_bump(4) = 4 + 11 = 15; add_mul(15, 5) = 15*3 + 5 = 50; complete5 -> (50, 123, b, 1, 7)
    assert_eq!(tag, 50);
    assert_eq!(scalar, 123);
    assert_eq!(kind, 1);
    assert_eq!(target, 7);

    // Check R's memory was mutated by P.
    let mem = r_inst.get_memory(&mut store, "mem").unwrap();
    let mut buf = [0u8; 4];
    mem.read(&store, 64, &mut buf).unwrap();
    assert_eq!(i32::from_le_bytes(buf), 15);

    // Check returned GC struct AND R's exported global point to the exact same GC struct!
    let eq_ref = eq_ref.expect("non-null box");
    let st = eq_ref.as_struct(&store).unwrap().expect("is struct");
    assert_eq!(st.field(&mut store, 0).unwrap().unwrap_i32(), 50);
    assert_eq!(st.field(&mut store, 1).unwrap().unwrap_i64(), 777);

    let g_box = r_inst.get_global(&mut store, "g_box").unwrap();
    let g_val = g_box.get(&mut store).unwrap_anyref().expect("global box");
    assert!(Rooted::ref_eq(&store, &g_val, &eq_ref.to_anyref()).unwrap());
}

#[test]
fn reentrant_host_wasm_gc_stack_walking_and_cycles() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    // Module R holds a live struct across a host callback that re-enters P and triggers GC!
    let r_wasm = parse_wat(
        r#"
        (module
          (type $node (struct (field (mut (ref null $node))) (field i32)))
          (import "host" "reenter_and_gc" (func $reenter (param i32) (result i32)))

          (func (export "alloc_chain_and_reenter") (param $depth i32) (result (ref $node) i32)
            (local $a (ref $node))
            (local $b (ref $node))
            (local $sum i32)
            (local.set $a (struct.new $node (ref.null $node) (i32.const 111)))
            (local.set $b (struct.new $node (local.get $a) (i32.const 222)))
            ;; Both `$a` and `$b` are live across this host call which will run Cheney GC
            ;; multiple times AND recursively invoke Wasm again!
            (local.set $sum (call $reenter (local.get $depth)))
            ;; Verify both moved structs survived intact after nested GCs!
            (local.set $sum
              (i32.add (local.get $sum)
                (i32.add (struct.get $node 1 (local.get $a))
                         (struct.get $node 1 (local.get $b)))))
            (local.get $b)
            (local.get $sum))

          ;; Allocates garbage cycles to force automatic in-Wasm Cheney GC!
          (func (export "churn") (param $iters i32) (result i32)
            (local $i i32)
            (local $x (ref null $node))
            (local $y (ref null $node))
            (loop $l
              (local.set $x (struct.new $node (ref.null $node) (local.get $i)))
              (local.set $y (struct.new $node (local.get $x) (local.get $i)))
              (struct.set $node 0 (local.get $x) (local.get $y))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br_if $l (i32.lt_u (local.get $i) (local.get $iters))))
            (local.get $i))
        )
        "#,
    );

    let r_mod = Module::new(&engine, &r_wasm).unwrap();

    #[derive(Default)]
    struct State {
        limits: StoreLimits,
        reenter_fn: Option<wtime_aot_host::TypedFunc<i32, (Rooted<AnyRef>, i32)>>,
        churn_fn: Option<wtime_aot_host::TypedFunc<i32, i32>>,
    }

    let mut store = Store::new(
        &engine,
        State {
            limits: StoreLimitsBuilder::new().memory_size(64 * 1024).build(),
            ..Default::default()
        },
    );
    store.limiter(|s| &mut s.limits);

    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "host",
            "reenter_and_gc",
            |mut caller: Caller<'_, State>, depth: i32| -> wtime_aot_host::Result<i32> {
                // Force a GC while outer Wasm frames are live on the stack chain!
                caller.gc(None)?;
                let churn = caller.data().churn_fn.unwrap();
                // Churn 6,000 cycles (> 192 KiB > 3x the 64 KiB heap cap!) inside nested Wasm!
                churn.call(&mut caller, 6_000)?;
                if depth > 0 {
                    let f = caller.data().reenter_fn.unwrap();
                    let (node, sub_sum) = f.call(&mut caller, depth - 1)?;
                    caller.gc(None)?;
                    let st = node.as_struct(&caller)?.expect("struct");
                    let v = st.field(&mut caller, 1)?.unwrap_i32();
                    assert_eq!(v, 222);
                    Ok(sub_sum + 1)
                } else {
                    Ok(10)
                }
            },
        )
        .unwrap();

    let inst = linker.instantiate(&mut store, &r_mod).unwrap();
    let f = inst
        .get_typed_func::<i32, (Rooted<AnyRef>, i32)>(&mut store, "alloc_chain_and_reenter")
        .unwrap();
    let churn = inst
        .get_typed_func::<i32, i32>(&mut store, "churn")
        .unwrap();
    store.data_mut().reenter_fn = Some(f);
    store.data_mut().churn_fn = Some(churn);

    let (top_node, total) = f.call(&mut store, 3).unwrap();
    // Depth 0: 10 + 333 = 343; Depth 1: 344 + 333 = 677; Depth 2: 678 + 333 = 1011; Depth 3: 1012 + 333 = 1345
    assert_eq!(total, 1345);
    assert!(store.gc_heap_capacity() <= 64 * 1024);
    let top_st = top_node.as_struct(&store).unwrap().unwrap();
    assert_eq!(top_st.field(&mut store, 1).unwrap().unwrap_i32(), 222);
    let inner = top_st
        .field(&mut store, 0)
        .unwrap()
        .unwrap_anyref()
        .unwrap()
        .as_struct(&store)
        .unwrap()
        .unwrap();
    assert_eq!(inner.field(&mut store, 1).unwrap().unwrap_i32(), 111);
}

#[test]
fn weak_anyref_ephemeron_chains_weakmap_table_and_externref_finalization() {
    let engine = default_engine();
    let struct_ty = StructType::new(
        &engine,
        [
            FieldType::new(Mutability::Var, StorageType::ValType(ValType::EQREF)),
            FieldType::new(Mutability::Const, StorageType::ValType(ValType::I32)),
        ],
    )
    .unwrap();
    let arr_ty = ArrayType::new(
        &engine,
        FieldType::new(Mutability::Var, StorageType::ValType(ValType::EQREF)),
    );

    let mut store = Store::new(&engine, ());
    let pre = StructRefPre::new(&store, struct_ty);
    let arr_pre = ArrayRefPre::new(&store, arr_ty);

    let make_obj = |s: &mut Store<()>, m: i32| -> Rooted<AnyRef> {
        StructRef::new(s, &pre, &[Val::AnyRef(None), Val::I32(m)])
            .unwrap()
            .to_anyref()
    };

    // 1. WeakAnyRef: dead target cleared; surviving target moves across 6 GCs; stale slot rejected.
    let owner = make_obj(&mut store, 1);
    let dead_weak = {
        let mut scope = RootScope::new(&mut store);
        let t = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(42)])
            .unwrap()
            .to_anyref();
        WeakAnyRef::new(&mut scope, &owner, &t).unwrap()
    };
    store.gc(None).unwrap();
    assert!(dead_weak.upgrade(&mut store).unwrap().is_none());

    let (live_weak, owned_target) = {
        let mut scope = RootScope::new(&mut store);
        let t = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(99)])
            .unwrap()
            .to_anyref();
        let w = WeakAnyRef::new(&mut scope, &owner, &t).unwrap();
        (w, t.to_owned_rooted(&mut scope).unwrap())
    };
    for _ in 0..6 {
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        let up = live_weak.upgrade(&mut scope).unwrap().unwrap();
        assert!(Rooted::ref_eq(&scope, &owned_target, &up).unwrap());
        assert_eq!(
            up.as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 1)
                .unwrap()
                .unwrap_i32(),
            99
        );
    }
    drop(owned_target);
    store.gc(None).unwrap();
    assert!(live_weak.upgrade(&mut store).unwrap().is_none());

    // 2. Reverse-order GcEphemeron chain A -> B -> C + value->key cycle reclamation.
    let (a_owned, e1, e2, weak_c, cycle_e, cycle_wk) = {
        let mut scope = RootScope::new(&mut store);
        let a = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(10)])
            .unwrap()
            .to_anyref();
        let b = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(20)])
            .unwrap()
            .to_anyref();
        let c = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(30)])
            .unwrap()
            .to_anyref();
        // Register in reverse order so fixed-point iteration is required!
        let e2 = GcEphemeron::new(&mut scope, &owner, &b, Some(&c)).unwrap();
        let e1 = GcEphemeron::new(&mut scope, &owner, &a, Some(&b)).unwrap();
        let weak_c = WeakAnyRef::new(&mut scope, &owner, &c).unwrap();

        // Value -> key cycle without external root for key MUST be collected!
        let ck = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(55)])
            .unwrap()
            .to_anyref();
        let cv = StructRef::new(&mut scope, &pre, &[Val::AnyRef(Some(ck)), Val::I32(66)])
            .unwrap()
            .to_anyref();
        let cycle_e = GcEphemeron::new(&mut scope, &owner, &ck, Some(&cv)).unwrap();
        let cycle_wk = WeakAnyRef::new(&mut scope, &owner, &ck).unwrap();

        (
            a.to_owned_rooted(&mut scope).unwrap(),
            e1,
            e2,
            weak_c,
            cycle_e,
            cycle_wk,
        )
    };
    store.gc(None).unwrap();
    assert!(!cycle_e.is_live(&store).unwrap());
    assert!(cycle_wk.upgrade(&mut store).unwrap().is_none());
    assert!(e1.is_live(&store).unwrap());
    assert!(e2.is_live(&store).unwrap());
    {
        let mut scope = RootScope::new(&mut store);
        let c_up = weak_c.upgrade(&mut scope).unwrap().unwrap();
        assert_eq!(
            c_up.as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 1)
                .unwrap()
                .unwrap_i32(),
            30
        );
    }
    drop(a_owned);
    store.gc(None).unwrap();
    assert!(!e1.is_live(&store).unwrap());
    assert!(!e2.is_live(&store).unwrap());
    assert!(weak_c.upgrade(&mut store).unwrap().is_none());

    // 3. Ephemeron marking precedes ExternRef host-data sweeping!
    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let drops = Arc::new(AtomicUsize::new(0));
    let (ext_key, ext_eph) = {
        let mut scope = RootScope::new(&mut store);
        let k = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(7)])
            .unwrap()
            .to_anyref();
        let native = ExternRef::new(&mut scope, DropCounter(Arc::clone(&drops))).unwrap();
        let boxed = AnyRef::convert_extern(&mut scope, native).unwrap();
        let e = GcEphemeron::new(&mut scope, &owner, &k, Some(&boxed)).unwrap();
        (k.to_owned_rooted(&mut scope).unwrap(), e)
    };
    store.gc(None).unwrap();
    assert!(ext_eph.is_live(&store).unwrap());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(ext_key);
    store.gc(None).unwrap();
    assert!(!ext_eph.is_live(&store).unwrap());
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    // 4. Registered WeakMap table array (`register_table_raw`): live pair moves; dead pair clears!
    let table = ArrayRef::new(&mut store, &arr_pre, &Val::AnyRef(None), 4).unwrap();
    let table_raw = table.to_raw(&mut store).unwrap();
    unsafe { GcEphemeron::register_table_raw(&mut store, table_raw) }.unwrap();
    let (live_key, weak_live_val, weak_dead_val) = {
        let mut scope = RootScope::new(&mut store);
        let k1 = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(101)])
            .unwrap()
            .to_anyref();
        let v1 = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(202)])
            .unwrap()
            .to_anyref();
        let k2 = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(303)])
            .unwrap()
            .to_anyref();
        let v2 = StructRef::new(&mut scope, &pre, &[Val::AnyRef(None), Val::I32(404)])
            .unwrap()
            .to_anyref();
        table.set(&mut scope, 0, Val::AnyRef(Some(k1))).unwrap();
        table.set(&mut scope, 1, Val::AnyRef(Some(v1))).unwrap();
        table.set(&mut scope, 2, Val::AnyRef(Some(k2))).unwrap();
        table.set(&mut scope, 3, Val::AnyRef(Some(v2))).unwrap();
        (
            k1.to_owned_rooted(&mut scope).unwrap(),
            WeakAnyRef::new(&mut scope, &owner, &v1).unwrap(),
            WeakAnyRef::new(&mut scope, &owner, &v2).unwrap(),
        )
    };
    for _ in 0..3 {
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        // Pair 0 (live_key) survived and moved; pair 1 (k2) died and was cleared to null!
        assert!(table.get(&mut scope, 0).unwrap().unwrap_anyref().is_some());
        let v1_got = table.get(&mut scope, 1).unwrap().unwrap_anyref().unwrap();
        assert_eq!(
            v1_got
                .as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 1)
                .unwrap()
                .unwrap_i32(),
            202
        );
        assert!(weak_live_val.upgrade(&mut scope).unwrap().is_some());
        assert!(table.get(&mut scope, 2).unwrap().unwrap_anyref().is_none());
        assert!(table.get(&mut scope, 3).unwrap().unwrap_anyref().is_none());
        assert!(weak_dead_val.upgrade(&mut scope).unwrap().is_none());
    }
    drop(live_key);
    store.gc(None).unwrap();
    assert!(table.get(&mut store, 0).unwrap().unwrap_anyref().is_none());
    assert!(table.get(&mut store, 1).unwrap().unwrap_anyref().is_none());
    assert!(weak_live_val.upgrade(&mut store).unwrap().is_none());

    // 5. Raw access API + i31/null validation + foreign store rejection.
    let i31 = AnyRef::from_i31(&mut store, I31::wrapping_i32(7));
    assert!(WeakAnyRef::new(&mut store, &owner, &i31).is_err());
    let k = make_obj(&mut store, 88);
    let (o_raw, k_raw) = (
        owner.to_raw(&mut store).unwrap(),
        k.to_raw(&mut store).unwrap(),
    );
    let e_raw = GcEphemeron::with_raw_access(&mut store, |_, raw| {
        let e = unsafe { raw.insert_raw(o_raw, k_raw, 0)? };
        assert!(raw.is_live(e)?);
        let upd = unsafe {
            raw.set_value_if_matches_raw(
                e,
                o_raw,
                k_raw,
                i31.to_raw(&mut Store::new(&engine, ())).unwrap_or(15),
            )?
        };
        assert_eq!(upd, GcEphemeronUpdate::Updated);
        Ok(e)
    })
    .unwrap();
    let foreign = Store::new(&engine, ());
    assert!(e_raw.matches_raw(&foreign, o_raw, k_raw).is_err());
}

#[test]
fn recoverable_gc_oom_and_bulk_i8_array_copy() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();

    let wasm = parse_wat(
        r#"
        (module
          (type $bytes (array (mut i8)))
          (func (export "xor_bytes") (param $arr (ref $bytes)) (param $mask i32)
            (local $i i32)
            (local $n i32)
            (local.set $n (array.len (local.get $arr)))
            (loop $l
              (if (i32.lt_u (local.get $i) (local.get $n))
                (then
                  (array.set $bytes (local.get $arr) (local.get $i)
                    (i32.xor (array.get_u $bytes (local.get $arr) (local.get $i)) (local.get $mask)))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $l)))))
        )
        "#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new().memory_size(64 * 1024).build(),
    );
    store.limiter(|l| l);
    let inst = Instance::new(&mut store, &module, &[]).unwrap();

    let byte_arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&store, byte_arr_ty);

    // Requesting 1 MiB under a 64 KiB cap MUST return recoverable `GcHeapOutOfMemory<()>`!
    let err = ArrayRef::new(&mut store, &pre, &Val::I32(0), 1 << 20).unwrap_err();
    assert!(
        err.is::<GcHeapOutOfMemory<()>>(),
        "expected GcHeapOutOfMemory, got {err}"
    );

    // Store stays completely usable after recoverable OOM!
    let input = b"hello wtime-aot-host bulk i8 array copy!";
    let arr = ArrayRef::new_from_i8_slice(&mut store, &pre, input).unwrap();
    let xor_fn = inst.get_func(&mut store, "xor_bytes").unwrap();
    xor_fn
        .call(
            &mut store,
            &[Val::AnyRef(Some(arr.to_anyref())), Val::I32(0x5a)],
            &mut [],
        )
        .unwrap();
    let mut out = vec![0u8; input.len()];
    arr.copy_to_i8_slice(&mut store, &mut out).unwrap();
    let expected: Vec<u8> = input.iter().map(|&b| b ^ 0x5a).collect();
    assert_eq!(out, expected);
}

#[test]
fn packed_i16_array_borrow_preserves_units_and_checks_store_and_storage() {
    let engine = default_engine();
    let units_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I16));
    let bytes_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let mut store = Store::new(&engine, ());
    let mut other = Store::new(&engine, ());
    let units_pre = ArrayRefPre::new(&store, units_ty);
    let bytes_pre = ArrayRefPre::new(&store, bytes_ty);
    let input = [0, 0xde00, 0xffff];
    let units = ArrayRef::new_from_i16_slice(&mut store, &units_pre, &input).unwrap();
    let empty = ArrayRef::new_from_i16_slice(&mut store, &units_pre, &[]).unwrap();
    let bytes = ArrayRef::new_from_i8_slice(&mut store, &bytes_pre, b"abc").unwrap();

    assert!(
        units
            .with_i16_slice(&mut store, |data| data == input)
            .unwrap()
    );
    assert!(
        empty
            .with_i16_slice(&mut store, |data| data.is_empty())
            .unwrap()
    );
    assert!(bytes.with_i16_slice(&mut store, |_| ()).is_err());
    assert!(units.with_i16_slice(&mut other, |_| ()).is_err());

    store.gc(None).unwrap();
    units.set(&mut store, 1, Val::I32(0x00ff)).unwrap();
    let mut copied = [0; 3];
    units.copy_to_i16_slice(&mut store, &mut copied).unwrap();
    assert_eq!(copied, [0, 0x00ff, 0xffff]);
}

#[test]
fn packed_i8_array_has_zeroed_padding_after_collection() {
    let engine = default_engine();
    let ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let mut store = Store::new(&engine, ());
    let pre = ArrayRefPre::new(&store, ty);
    for len in [0, 1, 7, 8, 9] {
        {
            let mut garbage = RootScope::new(&mut store);
            let _ = ArrayRef::new_from_i8_slice(&mut garbage, &pre, &[0xff; 16]).unwrap();
        }
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        let array =
            ArrayRef::new_from_i8_slice_padded(&mut scope, &pre, &[0xa5; 16][..len]).unwrap();
        let mut bytes = vec![0xff; len.next_multiple_of(8)];
        array.copy_to_i8_slice(&mut scope, &mut bytes).unwrap();
        assert!(bytes[..len].iter().all(|&byte| byte == 0xa5));
        assert!(bytes[len..].iter().all(|&byte| byte == 0));
    }
}

#[test]
fn cross_module_exceptions_wasm_and_host_thrown() {
    for policy in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
        check_cross_module_exceptions(policy);
    }
}

fn check_cross_module_exceptions(policy: StoreContextRestore) {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"
        (module
          (type $box (struct (field i32)))
          (import "host" "err_tag" (tag $err (param i32 (ref null $box))))
          (import "host" "throw_from_host" (func $host_throw (param i32)))

          (func (export "catch_host_throw") (param i32) (result i32)
            (block $caught (result i32 (ref null $box))
              (try_table (catch $err $caught)
                (call $host_throw (local.get 0)))
              (return (i32.const -1)))
            ;; Stack now has: [i32 code, (ref null $box)]
            (i32.add (struct.get $box 0) ))

          (func $guest_throw (export "throw_to_host") (param i32)
            (throw $err (local.get 0) (struct.new $box (i32.mul (local.get 0) (i32.const 10)))))

          (func (export "catch_guest_throw") (param i32) (result i32)
            (block $caught (result i32 (ref null $box))
              (try_table (catch $err $caught) (call $guest_throw (local.get 0)))
              (return (i32.const -1)))
            (i32.add (struct.get $box 0)))
        )
        "#,
    );
    let module = Module::new_with_store_context_restore(&engine, &wasm, policy).unwrap();
    let err_tag_ty = match module
        .imports()
        .find(|i| i.name() == "err_tag")
        .unwrap()
        .ty()
    {
        wtime_aot_host::ExternType::Tag(t) => t,
        _ => panic!("expected tag import"),
    };
    let box_struct_ty = err_tag_ty
        .params()
        .nth(1)
        .unwrap()
        .as_ref()
        .unwrap()
        .heap_type()
        .as_concrete_struct()
        .unwrap()
        .clone();

    let mut store = Store::new(&engine, ());
    let tag = Tag::new(&mut store, &err_tag_ty).unwrap();
    let box_pre = StructRefPre::new(&store, box_struct_ty);
    let exn_pre = ExnRefPre::new(&store, ExnType::from_tag_type(&err_tag_ty).unwrap());

    let mut linker = Linker::new(&engine);
    linker.define(&store, "host", "err_tag", tag).unwrap();
    linker
        .func_wrap(
            "host",
            "throw_from_host",
            move |mut caller: Caller<'_, ()>, code: i32| -> wtime_aot_host::Result<()> {
                let s = StructRef::new(&mut caller, &box_pre, &[Val::I32(code * 100)])?;
                // Trigger GC before throwing to ensure `s` survives!
                caller.gc(None)?;
                let exn = ExnRef::new(
                    &mut caller,
                    &exn_pre,
                    &tag,
                    &[Val::I32(code), Val::AnyRef(Some(s.to_anyref()))],
                )?;
                caller.throw(exn)
            },
        )
        .unwrap();

    let inst = linker.instantiate(&mut store, &module).unwrap();
    let catch_fn = inst
        .get_typed_func::<i32, i32>(&mut store, "catch_host_throw")
        .unwrap();
    assert_eq!(catch_fn.call(&mut store, 7).unwrap(), 7 + 700);

    let catch_guest = inst
        .get_typed_func::<i32, i32>(&mut store, "catch_guest_throw")
        .unwrap();
    assert_eq!(catch_guest.call(&mut store, 8).unwrap(), 8 + 80);

    // Wasm throws uncaught exception -> host inspects payload!
    let throw_fn = inst
        .get_typed_func::<i32, ()>(&mut store, "throw_to_host")
        .unwrap();
    assert!(throw_fn.call(&mut store, 9).is_err());
    let exn = store
        .take_pending_exception()
        .expect("pending uncaught Wasm exception");
    assert!(Tag::eq(&exn.tag(&store).unwrap(), &tag, &store));
    assert_eq!(exn.field(&mut store, 0).unwrap().unwrap_i32(), 9);
    let payload_box = exn
        .field(&mut store, 1)
        .unwrap()
        .unwrap_anyref()
        .unwrap()
        .as_struct(&store)
        .unwrap()
        .unwrap();
    assert_eq!(payload_box.field(&mut store, 0).unwrap().unwrap_i32(), 90);
}

#[cfg(target_os = "linux")]
#[test]
fn shared_page_views_alias_only_the_reserved_pages_and_restore_the_arena() {
    use std::sync::atomic::AtomicU8;
    const PAGE: usize = 65536;
    let engine = default_engine();
    let guest = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();
    let arena = SharedMemory::new(&engine, MemoryType::shared(4, 4)).unwrap();
    let cell = |m: &SharedMemory, offset: usize, value: u8| {
        // All accesses here are atomic and the fixed mapping outlives each operation.
        unsafe { AtomicU8::from_ptr(m.data()[offset].get()) }.swap(value, Ordering::SeqCst)
    };
    cell(&arena, PAGE - 1, 9);
    cell(&arena, PAGE, 23);
    cell(&arena, 2 * PAGE, 17);
    cell(&guest, 0, 42);
    // Only this test owns these arena pages and the calls are single-threaded.
    let view = unsafe { guest.map_fixed_view(&arena, PAGE, PAGE) }.unwrap();
    assert_eq!(cell(&arena, PAGE, 18), 42);
    assert_eq!(cell(&guest, 0, 27), 18);
    let generation = guest.growth_generation();
    assert!(guest.grow(2).is_err());
    assert_eq!(guest.growth_generation(), generation);
    guest.grow(0).unwrap();
    guest.grow(1).unwrap();
    assert_eq!(guest.growth_generation(), generation + 2);
    assert_eq!(cell(&arena, PAGE, 33), 27);
    assert_eq!(cell(&arena, 2 * PAGE, 0), 17);
    view.restore().unwrap();
    assert_eq!(cell(&arena, PAGE, 0), 23);
    assert_eq!(cell(&arena, PAGE - 1, 0), 9);
    assert_eq!(cell(&guest, 0, 0), 33);
}

#[cfg(target_os = "linux")]
#[test]
fn private_views_alias_the_store_and_detach_only_on_successful_growth() {
    use std::sync::atomic::AtomicU8;
    const PAGE: usize = 65536;
    let mut cfg = Config::new();
    cfg.wasm_memory_views(true);
    let engine = Engine::new(&cfg).unwrap();
    let mut store = Store::new(&engine, ());
    let memory = Memory::new(&mut store, MemoryType::new(1, Some(2))).unwrap();
    let arena = SharedMemory::new(&engine, MemoryType::shared(2, 2)).unwrap();
    let fixed = unsafe { memory.private_buffer_view(&mut store) }.unwrap();
    let alias = unsafe { fixed.map_into(&arena, PAGE) }.unwrap();
    memory.write(&mut store, 0, &[7]).unwrap();
    assert_eq!(
        unsafe { AtomicU8::from_ptr(arena.data()[PAGE].get()) }.swap(9, Ordering::SeqCst),
        7
    );
    let mut result = [0; 1];
    memory.read(&store, 0, &mut result).unwrap();
    assert_eq!(result, [9]);
    assert!(memory.grow(&mut store, 2).is_err());
    assert_eq!(fixed.byte_length(), Some(PAGE));
    assert_eq!(memory.grow(&mut store, 0).unwrap(), 1);
    assert_eq!(fixed.byte_length(), None);
    alias.restore().unwrap();
    assert_eq!(
        unsafe { AtomicU8::from_ptr(arena.data()[PAGE].get()) }.load(Ordering::SeqCst),
        0
    );
    assert_eq!(memory.grow(&mut store, 1).unwrap(), 1);
    let new_view = unsafe { memory.private_buffer_view(&mut store) }.unwrap();
    assert_eq!(new_view.byte_length(), Some(2 * PAGE));
    drop(store);
    assert_eq!(new_view.byte_length(), Some(2 * PAGE));
}

#[test]
fn host_and_guest_notifications_share_one_wait_queue() {
    let engine = default_engine();
    let memory = SharedMemory::new(&engine, MemoryType::shared(1, 1)).unwrap();
    let module = Module::new(
        &engine,
        parse_wat(
            r#"(module
        (import "env" "mem" (memory 1 1 shared))
        (func (export "wake") (result i32) i32.const 0 i32.const 1 memory.atomic.notify))"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[Extern::SharedMemory(memory.clone())]).unwrap();
    let wake = inst.get_typed_func::<(), i32>(&mut store, "wake").unwrap();
    assert!(memory.subscribe_wait32(0, 1, || true).unwrap().is_none());
    let delivered = Arc::new(AtomicBool::new(false));
    let check = Arc::clone(&delivered);
    let nested = memory.clone();
    let subscription = memory
        .subscribe_wait64(0, 0, move || {
            check.store(true, Ordering::Release);
            assert_eq!(nested.atomic_notify(8, 1).unwrap(), 0);
            true
        })
        .unwrap()
        .unwrap();
    assert_eq!(wake.call(&mut store, ()).unwrap(), 1);
    assert!(delivered.load(Ordering::Acquire));
    drop(subscription);
    assert_eq!(wake.call(&mut store, ()).unwrap(), 0);
}

#[test]
fn shared_memory_multithreaded_atomics_wait_notify_and_grow() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"
        (module
          (import "env" "mem" (memory 1 4 shared))
          (func (export "wait_until_changed") (param i32) (result i32)
            (memory.atomic.wait32 (i32.const 0) (local.get 0) (i64.const -1)))
          (func (export "store_and_wake") (param i32) (result i32)
            (i32.atomic.store (i32.const 0) (local.get 0))
            (memory.atomic.notify (i32.const 0) (i32.const 1)))
          (func (export "grow_mem") (param i32) (result i32)
            (memory.grow (local.get 0)))
          (func (export "mem_pages") (result i32)
            (memory.size))
          (func (export "load_val") (result i32)
            (i32.atomic.load (i32.const 0)))
        )
        "#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let shared = SharedMemory::new(&engine, MemoryType::shared(1, 4)).unwrap();

    let ready = Arc::new(AtomicBool::new(false));
    let ready2 = Arc::clone(&ready);
    let eng2 = engine.clone();
    let mod2 = module.clone();
    let sh2 = shared.clone();

    let waiter = std::thread::spawn(move || {
        let mut store = Store::new(&eng2, ());
        let inst = Instance::new(&mut store, &mod2, &[Extern::SharedMemory(sh2)]).unwrap();
        let wait_fn = inst
            .get_typed_func::<i32, i32>(&mut store, "wait_until_changed")
            .unwrap();
        let pages_fn = inst
            .get_typed_func::<(), i32>(&mut store, "mem_pages")
            .unwrap();
        let load_fn = inst
            .get_typed_func::<(), i32>(&mut store, "load_val")
            .unwrap();
        ready2.store(true, Ordering::Release);
        let rc = wait_fn.call(&mut store, 0).unwrap();
        (
            rc,
            load_fn.call(&mut store, ()).unwrap(),
            pages_fn.call(&mut store, ()).unwrap(),
        )
    });

    while !ready.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(15));

    let mut store1 = Store::new(&engine, ());
    let inst1 = Instance::new(&mut store1, &module, &[Extern::SharedMemory(shared)]).unwrap();
    let grow_fn = inst1
        .get_typed_func::<i32, i32>(&mut store1, "grow_mem")
        .unwrap();
    let wake_fn = inst1
        .get_typed_func::<i32, i32>(&mut store1, "store_and_wake")
        .unwrap();
    assert_eq!(grow_fn.call(&mut store1, 1).unwrap(), 1);
    let woken = wake_fn.call(&mut store1, 12345).unwrap();
    assert!(woken <= 1);

    let (wait_rc, loaded, pages) = waiter.join().unwrap();
    // Wait returned either 0 (notified) or 1 (not-equal if store happened before wait entered).
    assert!(wait_rc == 0 || wait_rc == 1, "unexpected wait rc {wait_rc}");
    assert_eq!(loaded, 12345);
    assert_eq!(pages, 2);
}

#[test]
fn interrupt_finite_compute_and_reuse_store() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"(module
        (import "host" "started" (func $started))
        (func (export "checksum") (param $count i32) (result i32)
            (local $hash i32)
            call $started
            (loop $next
                local.get $hash i32.const 1664525 i32.mul i32.const 1013904223 i32.add local.set $hash
                local.get $count i32.const 1 i32.sub local.tee $count br_if $next)
            local.get $hash))"#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let (started, notification) = std::sync::mpsc::channel();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("host", "started", move || {
            let _ = started.send(());
        })
        .unwrap();
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let checksum = inst
        .get_typed_func::<i32, i32>(&mut store, "checksum")
        .unwrap();
    let handle = store.interrupt_handle();
    let timer = std::thread::spawn(move || {
        notification.recv_timeout(Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let start = Instant::now();
        handle.interrupt();
        (handle, start)
    });
    let result = checksum.call(&mut store, 250_000_000);
    let finished = Instant::now();
    let (handle, requested) = timer.join().unwrap();
    assert_eq!(
        result.unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::Interrupt)
    );
    assert!(finished.saturating_duration_since(requested) < Duration::from_secs(1));
    handle.cancel();
    assert_eq!(checksum.call(&mut store, 1).unwrap(), 1013904223);
}

#[test]
fn interrupt_handle_preempts_infinite_wasm_loop_and_recovers() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"
        (module
          (import "env" "mem" (memory 1 2))
          (func (export "spin") (result i32)
            (local $i i32)
            (loop $l
              (i32.store (i32.const 0) (local.get $i))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br $l))
            (local.get $i))
          (func (export "ping") (result i32)
            (i32.store (i32.const 4) (i32.const 42))
            (i32.load (i32.const 4)))
        )
        "#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let mem = Memory::new(&mut store, MemoryType::new(1, Some(2))).unwrap();
    let inst = Instance::new(&mut store, &module, &[Extern::Memory(mem)]).unwrap();

    let handle = store.interrupt_handle();
    let handle2 = handle.clone();
    let done = Arc::new(AtomicBool::new(false));
    let done2 = Arc::clone(&done);
    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        while !done2.load(Ordering::Acquire) {
            handle2.interrupt();
            std::thread::sleep(Duration::from_millis(1));
        }
    });

    let spin = inst.get_typed_func::<(), i32>(&mut store, "spin").unwrap();
    let t0 = Instant::now();
    let err = spin.call(&mut store, ()).unwrap_err();
    done.store(true, Ordering::Release);
    killer.join().unwrap();
    handle.cancel();

    assert_eq!(
        err.downcast_ref::<Trap>(),
        Some(&Trap::Interrupt),
        "expected Trap::Interrupt, got {err}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "interrupt took too long: {:?}",
        t0.elapsed()
    );

    // Store is cleanly recoverable after `cancel()`!
    let ping = inst.get_typed_func::<(), i32>(&mut store, "ping").unwrap();
    assert_eq!(ping.call(&mut store, ()).unwrap(), 42);
}

#[test]
fn real_scriptw_r_and_p_load_into_shared_engine() {
    let dir = std::path::Path::new(
        "/home/mewhhaha/.gemini/antigravity-cli/brain/9263a17a-e037-4d2f-8e79-4415cd4c465c/scratch/scriptw_smoke",
    );
    let p_path = dir.join("smoke.wasm");
    let r_path = dir.join("smoke.wasm.runtime.wasm");
    if !p_path.exists() || !r_path.exists() {
        return;
    }
    let engine = default_engine();
    let r_mod = Module::new(&engine, std::fs::read(&r_path).unwrap()).expect("load Scriptw R");
    let p_mod = Module::new(&engine, std::fs::read(&p_path).unwrap()).expect("load Scriptw P");

    assert!(r_mod.exports().len() > 1000);
    assert!(p_mod.get_export("main").is_some());
    assert!(p_mod.get_export_index("main").is_some());
    assert!(r_mod.get_export("memory").is_some());
}

#[test]
fn host_import_preserves_callee_saved_xmm8_13_across_c_abi() {
    let engine = default_engine();
    let wasm = parse_wat(
        r#"
        (module
          (import "env" "clobber" (func $clobber (param f64) (result f64)))
          (func (export "loop_and_sum") (param $a f64) (param $b f64) (param $c f64)
                                         (param $d f64) (param $e f64) (param $f f64)
                                         (result f64)
            (local $i f64)
            (local $acc f64)
            (local.set $i (f64.const 0.0))
            (local.set $acc (f64.const 0.0))
            (block $done
              (loop $lp
                (br_if $done (f64.ge (local.get $i) (f64.const 10.0)))
                (local.set $acc (f64.add (local.get $acc) (call $clobber (local.get $i))))
                (local.set $i (f64.add (local.get $i) (f64.const 1.0)))
                (br $lp)
              )
            )
            (f64.add
              (local.get $acc)
              (f64.add (local.get $a)
                (f64.add (local.get $b)
                  (f64.add (local.get $c)
                    (f64.add (local.get $d)
                      (f64.add (local.get $e) (local.get $f)))))))
          )
        )
        "#,
    );
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, 0usize);
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "env",
            "clobber",
            |mut caller: Caller<'_, usize>, x: f64| -> f64 {
                *caller.data_mut() += 1;
                #[cfg(target_arch = "x86_64")]
                unsafe {
                    // Explicitly zero Xmm8..Xmm13 (valid in SysV C ABI, callee-saved in wtime Wasm ABI).
                    core::arch::asm!(
                        "pxor xmm8, xmm8",
                        "pxor xmm9, xmm9",
                        "pxor xmm10, xmm10",
                        "pxor xmm11, xmm11",
                        "pxor xmm12, xmm12",
                        "pxor xmm13, xmm13",
                        out("xmm8") _,
                        out("xmm9") _,
                        out("xmm10") _,
                        out("xmm11") _,
                        out("xmm12") _,
                        out("xmm13") _,
                        options(nomem, nostack, preserves_flags),
                    );
                }
                x * 2.0
            },
        )
        .unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let f = inst
        .get_typed_func::<(f64, f64, f64, f64, f64, f64), f64>(&mut store, "loop_and_sum")
        .unwrap();
    let res = f.call(&mut store, (1.5, 2.5, 3.5, 4.5, 5.5, 6.5)).unwrap();
    assert_eq!(*store.data(), 10, "loop must run exactly 10 times");
    // sum_{i=0..9} (2*i) = 90.0; 1.5+2.5+3.5+4.5+5.5+6.5 = 24.0; total = 114.0
    assert_eq!(res, 114.0);
}

#[test]
fn large_byte_array_2gib_plus_16_survives_gc() {
    use wtime_aot_host::{ArrayRef, ArrayRefPre, ArrayType, FieldType, Mutability, StorageType};

    let engine = Engine::default();
    let mut store = Store::new(&engine, ());
    let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&mut store, arr_ty);

    let len: u32 = (1u32 << 31) + 16; // 2_147_483_664 bytes (> 2 GiB)
    assert_eq!(len, 2_147_483_664);

    let arr = ArrayRef::new(&mut store, &pre, &Val::I32(0), len)
        .expect("2 GiB + 16 byte ArrayRef allocation must succeed in 3.0 GiB semi-space");
    assert_eq!(arr.len(&store).unwrap(), len);

    let raw_before = arr.to_anyref().to_raw(&mut store).unwrap();
    assert_ne!(raw_before, 0, "live GC object raw handle must be nonzero");
    assert_eq!(
        raw_before & 1,
        0,
        "live GC object raw handle must have bit 0 == 0"
    );

    arr.set(&mut store, 16, Val::I32(0x5A)).unwrap();
    arr.set(&mut store, len - 1, Val::I32(0xA5)).unwrap();

    assert_eq!(arr.get(&mut store, 16).unwrap().i32(), Some(0x5A));
    assert_eq!(arr.get(&mut store, len - 1).unwrap().i32(), Some(0xA5));
    assert_eq!(arr.get(&mut store, 0).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 15).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 17).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 1u32 << 30).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, len - 2).unwrap().i32(), Some(0));

    // Also allocate a small nursery array alongside the 2 GiB+ direct-to-old array to verify
    // 32-bit shift-by-1 raw handles across bit 31 (OLD_A < 3 GiB => raw < 1.5 GiB, NURSERY >= 6 GiB => raw >= 3 GiB).
    let small = ArrayRef::new(&mut store, &pre, &Val::I32(0x33), 64).expect("small nursery array");
    let small_raw_before = small.to_anyref().to_raw(&mut store).unwrap();

    // Trigger in-place Mark-Sweep Major GC: the 2 GiB+ direct-to-old array stays pinned in place
    // without copying 2 GiB, while the nursery array promotes across bit 31.
    store.gc(None).unwrap();

    let raw_after = arr.to_anyref().to_raw(&mut store).unwrap();
    let small_raw_after = small.to_anyref().to_raw(&mut store).unwrap();
    assert_ne!(raw_after, 0);
    assert_eq!(raw_after & 1, 0);
    assert_eq!(
        raw_after, raw_before,
        "direct-to-old 2 GiB+ array must remain pinned in place across mark-sweep major GC"
    );
    assert_ne!(
        small_raw_before & (1u32 << 31),
        small_raw_after & (1u32 << 31),
        "nursery promotion from 6..8 GiB into OLD_A must flip bit 31"
    );
    assert_eq!(small.get(&mut store, 63).unwrap().i32(), Some(0x33));

    assert_eq!(arr.len(&store).unwrap(), len);
    assert_eq!(arr.get(&mut store, 16).unwrap().i32(), Some(0x5A));
    assert_eq!(arr.get(&mut store, len - 1).unwrap().i32(), Some(0xA5));
    assert_eq!(arr.get(&mut store, 0).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 15).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 17).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, 1u32 << 30).unwrap().i32(), Some(0));
    assert_eq!(arr.get(&mut store, len - 2).unwrap().i32(), Some(0));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn store_cdylib_incremental_cache_bit_exact_and_reuses_unchanged() {
    let dir = std::env::temp_dir().join(format!("wtime_store_inc_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let make_wat = |delta: i32| {
        parse_wat(&format!(
            r#"
            (module
              (import "env" "bump" (func $bump (param i32) (result i32)))
              (memory (export "memory") 1 4)
              (global $g (mut i32) (i32.const 10))
              (table 2 funcref)
              (elem (i32.const 0) $f0 $f1)
              (func $f0 (param $x i32) (result i32)
                (i32.add (local.get $x) (global.get $g))
              )
              (func $f1 (param $x i32) (result i32)
                (i32.add (call $bump (local.get $x)) (i32.const {delta}))
              )
              (func $f2 (param $x i32) (result i32)
                (i32.mul (local.get $x) (i32.const 3))
              )
              (func (export "run") (param $x i32) (result i32)
                (local $a i32)
                (local.set $a (call_indirect (param i32) (result i32) (local.get $x) (i32.const 0)))
                (i32.add
                  (local.get $a)
                  (i32.add
                    (call_indirect (param i32) (result i32) (local.get $x) (i32.const 1))
                    (call $f2 (local.get $x))))
              )
            )
            "#
        ))
    };

    let wasm_v1 = make_wat(7);
    let wasm_v2 = make_wat(42);

    // Uncached engine (cold ground truth for v2)
    let cold_engine = Engine::new(&Config::new()).unwrap();
    let cold_v2 = Module::new(&cold_engine, &wasm_v2).unwrap();
    let cold_v2_bytes = cold_v2.serialize().unwrap();

    // Cached engine (populate on v1, incremental compile on v2)
    let mut ccfg = CacheConfig::new();
    ccfg.with_directory(&dir);
    let mut cfg = Config::new();
    cfg.cache(Some(Cache::new(ccfg).unwrap()));
    let inc_engine = Engine::new(&cfg).unwrap();

    let inc_v1 = Module::new(&inc_engine, &wasm_v1).unwrap();
    let inc_dir = dir.join("x64-inc");
    assert!(
        inc_dir.is_dir(),
        "expected x64-inc directory to be populated on cold StoreCdylib compile"
    );
    let has_bin = std::fs::read_dir(&inc_dir)
        .unwrap()
        .flatten()
        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("bin"));
    assert!(has_bin, "expected .bin cache file in x64-inc");

    let inc_v2 = Module::new(&inc_engine, &wasm_v2).unwrap();
    let inc_v2_bytes = inc_v2.serialize().unwrap();
    assert_eq!(
        inc_v2_bytes, cold_v2_bytes,
        "incremental StoreCdylib .so image must be bit-for-bit identical to cold compile"
    );

    // Execute both v1 and incremental v2 and verify host imports + indirect calls + globals.
    let eval = |m: &Module| -> i32 {
        let mut store = Store::new(&inc_engine, ());
        let mut linker = Linker::new(&inc_engine);
        linker
            .func_wrap("env", "bump", |x: i32| -> i32 { x + 100 })
            .unwrap();
        let inst = linker.instantiate(&mut store, m).unwrap();
        let f = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        f.call(&mut store, 5).unwrap()
    };
    // v1: f0(5)=15 + f1(5)=(105+7)=112 + f2(5)=15 = 142
    assert_eq!(eval(&inc_v1), 142);
    // v2: f0(5)=15 + f1(5)=(105+42)=147 + f2(5)=15 = 177
    assert_eq!(eval(&inc_v2), 177);

    // Changing the restore policy with the same Wasm, engine and cache directory
    // must select that policy's native call sites, including after switching back.
    let shared = |engine| {
        Module::new_with_store_context_restore(engine, &wasm_v2, StoreContextRestore::Shared)
            .unwrap()
    };
    let cold_shared = shared(&cold_engine);
    let shared_bytes = cold_shared.serialize().unwrap();
    assert_ne!(cold_v2.fingerprint(), cold_shared.fingerprint());
    for _ in 0..2 {
        let cached_shared = shared(&inc_engine);
        assert_eq!(cached_shared.serialize().unwrap(), shared_bytes);
        assert_eq!(eval(&cached_shared), 177);
        let cached_inline = Module::new_with_store_context_restore(
            &inc_engine,
            &wasm_v2,
            StoreContextRestore::Inline,
        )
        .unwrap();
        assert_eq!(cached_inline.serialize().unwrap(), cold_v2_bytes);
        assert_eq!(eval(&cached_inline), 177);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serialized_wtms0002_starts_with_elf_and_zero_copy_file_range_roundtrips() {
    use std::io::Write;

    let engine = default_engine();
    let wasm = parse_wat(
        r#"
        (module
          (func (export "add") (param i32 i32) (result i32)
            (i32.add (local.get 0) (local.get 1)))
        )
        "#,
    );
    let orig = Module::new(&engine, &wasm).expect("compile");
    let serialized = orig.serialize().expect("serialize");
    assert_eq!(
        &serialized[..4],
        b"\x7fELF",
        "WTMS0003 must place raw ELF64 .so at offset 0 for zero-copy page-aligned mmap"
    );
    assert_eq!(&serialized[serialized.len() - 8..], b"WTMS0003");

    // Write serialized module at a 64 KiB-aligned file offset with non-zero prefix/suffix.
    let dir = std::env::temp_dir().join(format!(
        "wtime-wtms0002-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bundle.bin");
    let offset = 64 * 1024u64;
    {
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&vec![0xAAu8; offset as usize]).unwrap();
        f.write_all(&serialized).unwrap();
        f.write_all(&[0x55u8; 4099]).unwrap();
    }

    let f = std::fs::File::open(&path).unwrap();
    let loaded =
        unsafe { Module::deserialize_open_file_range(&engine, f, offset, serialized.len()) }
            .expect("deserialize_open_file_range");
    // Unlink file immediately: kernel keeps the open backing fd valid for both mapping & re-serialize.
    let _ = std::fs::remove_dir_all(&dir);

    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &loaded, &[]).expect("instantiate");
    let add = inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "add")
        .expect("add export");
    assert_eq!(add.call(&mut store, (19, 23)).unwrap(), 42);

    // Re-serializing a zero-copy file-backed Module must produce byte-identical output.
    let reserialized = loaded.serialize().expect("re-serialize file-backed module");
    assert_eq!(reserialized, serialized);

    // Verify backwards compatibility with legacy WTMS0001 leading-header format.
    let tail = &serialized[serialized.len() - 24..];
    let ver_len = u32::from_le_bytes(tail[4..8].try_into().unwrap()) as usize;
    let so_len = u64::from_le_bytes(tail[8..16].try_into().unwrap()) as usize;
    let ver = &serialized[so_len..so_len + ver_len];
    let so = &serialized[..so_len];
    let mut v1 = Vec::with_capacity(serialized.len());
    v1.extend_from_slice(b"WTMS0001");
    v1.extend_from_slice(&(ver_len as u32).to_le_bytes());
    v1.extend_from_slice(ver);
    v1.extend_from_slice(&(so_len as u64).to_le_bytes());
    v1.extend_from_slice(so);
    // Subrange ownership outlives the caller and strips either envelope on reserialization.
    for (is_v3, artifact) in [(true, &serialized), (false, &v1)] {
        let mut bundle = vec![0x44; 13];
        bundle.extend_from_slice(artifact);
        bundle.push(0x55);
        let bytes = Arc::new(bundle);
        let retained = Arc::downgrade(&bytes);
        let shared = unsafe { Module::deserialize_shared(&engine, bytes, 13..13 + artifact.len()) }
            .expect("owned subrange");
        assert!(retained.upgrade().is_some());
        let re = shared.serialize().unwrap();
        if is_v3 {
            assert_eq!(re, serialized);
        } else {
            assert_eq!(&re[..so_len + ver_len], &serialized[..so_len + ver_len]);
            assert_eq!(&re[re.len() - 8..], b"WTMS0003");
        }
        assert_eq!(shared.fingerprint(), orig.fingerprint());
        drop(shared);
        assert!(retained.upgrade().is_none());
    }
    let legacy = unsafe { Module::deserialize(&engine, &v1) }.expect("deserialize legacy WTMS0001");
    let legacy_inst = Instance::new(&mut store, &legacy, &[]).expect("instantiate legacy");
    let legacy_add = legacy_inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "add")
        .expect("legacy add");
    assert_eq!(legacy_add.call(&mut store, (100, 23)).unwrap(), 123);
}

#[test]
fn gc_semispace_stays_bounded_under_garbage_and_shrinks_after_burst() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let mut store = Store::new(&engine, ());
    store.limiter(|_| {
        Box::leak(Box::new(
            StoreLimitsBuilder::new()
                .memory_size(16 * 1024 * 1024)
                .build(),
        ))
    });
    let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&mut store, arr_ty);

    // Steady-state garbage allocation: 200 * 32 KiB = 6.4 MiB with 0 live objects.
    // Because the semi-space must not double on pre-GC garbage, GC triggers regularly and
    // stays near `init_cap` (256 KiB) instead of growing to 16 MiB.
    for _ in 0..200 {
        let mut scope = RootScope::new(&mut store);
        let arr = ArrayRef::new(&mut scope, &pre, &Val::I32(7), 32 * 1024).expect("alloc 32KiB");
        assert_eq!(arr.len(&scope).unwrap(), 32 * 1024);
    }
    assert!(
        store.gc_count() >= 10,
        "expected >= 10 collections at bounded 256 KiB semi-space, got {}",
        store.gc_count()
    );

    // Transient 4 MiB burst grows the semi-space, then drops and shrinks cleanly on subsequent GCs.
    {
        let mut scope = RootScope::new(&mut store);
        let big = ArrayRef::new(&mut scope, &pre, &Val::I32(9), 4 * 1024 * 1024).expect("burst");
        assert_eq!(
            big.get(&mut scope, 4 * 1024 * 1024 - 1).unwrap().i32(),
            Some(9)
        );
    }
    store.gc(None).unwrap();
    store.gc(None).unwrap();
    let gc_before = store.gc_count();
    for _ in 0..40 {
        let mut scope = RootScope::new(&mut store);
        let _ = ArrayRef::new(&mut scope, &pre, &Val::I32(1), 32 * 1024).expect("post-burst alloc");
    }
    assert!(
        store.gc_count() > gc_before,
        "semi-space must shrink after burst so 40*32KiB triggers GC again (before={gc_before}, after={})",
        store.gc_count()
    );
}

#[test]
fn warm_semispace_reuse_zero_initializes_large_arrays() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(2 * 1024 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let mut store = Store::new(&engine, ());
    let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&mut store, arr_ty);

    // Dirty both warm semi-spaces with non-zero bytes across several automatic bump-alloc GCs.
    for _ in 0..40 {
        let mut scope = RootScope::new(&mut store);
        let arr = ArrayRef::new(&mut scope, &pre, &Val::I32(0x5A), 256 * 1024).expect("dirty");
        assert_eq!(arr.get(&mut scope, 123_456).unwrap().i32(), Some(0x5A));
    }
    assert!(store.gc_count() >= 3);

    // Now allocate > 1 MiB zero-initialized arrays inside the reused warm semi-space AND
    // spanning past the warm watermark; every byte must read back as 0.
    for &len in &[1_500_000u32, 3_000_000u32] {
        let mut scope = RootScope::new(&mut store);
        let z = ArrayRef::new(&mut scope, &pre, &Val::I32(0), len).expect("zero alloc");
        let mut buf = vec![0xFFu8; len as usize];
        z.copy_to_i8_slice(&mut scope, &mut buf).unwrap();
        assert!(
            buf.iter().all(|&b| b == 0),
            "warm semi-space reuse leaked non-zero bytes into {len}-byte zero array"
        );
    }
}

#[test]
fn precompiled_module_deserializes_across_opt_levels_and_reports_image_range() {
    let wasm = wat::parse_str(
        r#"(module
            (func (export "mul") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.mul)
        )"#,
    )
    .expect("wat");

    let mut compile_cfg = Config::new();
    compile_cfg.cranelift_opt_level(wtime_aot_host::OptLevel::SpeedAndSize);
    let compile_engine = Engine::new(&compile_cfg).expect("compile engine");
    let bytes = compile_engine.precompile_module(&wasm).expect("precompile");

    // Deserializing with a different OptLevel and compiler disabled must succeed.
    let mut load_cfg = Config::new();
    load_cfg
        .cranelift_opt_level(wtime_aot_host::OptLevel::Speed)
        .enable_compiler(false);
    let load_engine = Engine::new(&load_cfg).expect("load engine");
    let mem_mod = unsafe { Module::deserialize(&load_engine, &bytes) }.expect("deserialize mem");
    let mem_range = mem_mod.image_range();
    assert_eq!(
        mem_range.end as usize - mem_range.start as usize,
        bytes.len()
    );

    let tmp_path = std::env::temp_dir().join(format!(
        "wtime-aot-host-image-range-{}.wtmn",
        std::process::id()
    ));
    std::fs::write(&tmp_path, &bytes).expect("write wtmn");
    let file = std::fs::File::open(&tmp_path).expect("open wtmn");
    let file_mod =
        unsafe { Module::deserialize_open_file(&load_engine, file) }.expect("deserialize file");
    let _ = std::fs::remove_file(&tmp_path);
    let file_range = file_mod.image_range();
    assert_eq!(
        file_range.end as usize - file_range.start as usize,
        bytes.len()
    );

    let mut store = Store::new(&load_engine, ());
    let inst = Instance::new(&mut store, &file_mod, &[]).expect("instantiate");
    let mul = inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "mul")
        .expect("mul");
    assert_eq!(mul.call(&mut store, (6, 7)).unwrap(), 42);
}

#[test]
fn reclaim_inactive_gc_space_preserves_live_objects_and_subsequent_gcs() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(2 * 1024 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let mut store = Store::new(&engine, ());
    let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let pre = ArrayRefPre::new(&mut store, arr_ty);

    // Dirty both semi-spaces so `inactive` is populated.
    let mut scope = RootScope::new(&mut store);
    let kept = ArrayRef::new(&mut scope, &pre, &Val::I32(0x3C), 4096).expect("kept");
    for _ in 0..16 {
        let mut inner = RootScope::new(&mut scope);
        let _ = ArrayRef::new(&mut inner, &pre, &Val::I32(0x77), 256 * 1024).expect("garbage");
    }
    drop(scope);
    // Keep a rooted object across reclaim + another GC cycle via a Store global.
    let mut scope = RootScope::new(&mut store);
    let survivor = ArrayRef::new(&mut scope, &pre, &Val::I32(0x55), 8192).expect("survivor");
    let rooted = survivor.to_anyref().to_owned_rooted(&mut scope).unwrap();
    drop(scope);

    store.gc(None).unwrap();
    store.reclaim_inactive_gc_space();
    // Second call is a safe no-op.
    store.reclaim_inactive_gc_space();

    // Allocate again and trigger another GC flip after reclaiming inactive space.
    for _ in 0..20 {
        let mut inner = RootScope::new(&mut store);
        let _ = ArrayRef::new(&mut inner, &pre, &Val::I32(0x11), 256 * 1024).expect("post-reclaim");
    }
    store.gc(None).unwrap();

    let mut scope = RootScope::new(&mut store);
    let arr = rooted
        .to_rooted(&mut scope)
        .as_array(&scope)
        .unwrap()
        .expect("survivor array");
    assert_eq!(arr.len(&scope).unwrap(), 8192);
    assert_eq!(arr.get(&mut scope, 0).unwrap().i32(), Some(0x55));
    assert_eq!(arr.get(&mut scope, 8191).unwrap().i32(), Some(0x55));
    let _ = kept;
}

#[test]
fn generational_minor_gc_write_barriers_preserve_old_to_young_edges() {
    let wasm = wat::parse_str(
        r#"(module
            (type $node (struct (field (mut (ref null $node))) (field (mut i32))))
            (type $arr (array (mut (ref null $node))))

            (func (export "mk_node") (param i32) (result anyref)
                (struct.new $node (ref.null $node) (local.get 0)))

            (func (export "mk_arr") (param i32) (result anyref)
                (array.new_default $arr (local.get 0)))

            (func (export "set_child") (param anyref anyref)
                (struct.set $node 0
                    (ref.cast (ref $node) (local.get 0))
                    (ref.cast (ref null $node) (local.get 1))))

            (func (export "get_child_val") (param anyref) (result i32)
                (struct.get $node 1
                    (ref.as_non_null
                        (struct.get $node 0
                            (ref.cast (ref $node) (local.get 0))))))

            (func (export "arr_set") (param anyref i32 anyref)
                (array.set $arr
                    (ref.cast (ref $arr) (local.get 0))
                    (local.get 1)
                    (ref.cast (ref null $node) (local.get 2))))

            (func (export "arr_fill") (param anyref i32 anyref i32)
                (array.fill $arr
                    (ref.cast (ref $arr) (local.get 0))
                    (local.get 1)
                    (ref.cast (ref null $node) (local.get 2))
                    (local.get 3)))

            (func (export "arr_copy") (param anyref i32 anyref i32 i32)
                (array.copy $arr $arr
                    (ref.cast (ref $arr) (local.get 0))
                    (local.get 1)
                    (ref.cast (ref $arr) (local.get 2))
                    (local.get 3)
                    (local.get 4)))

            (func (export "arr_get_val") (param anyref i32) (result i32)
                (struct.get $node 1
                    (ref.as_non_null
                        (array.get $arr
                            (ref.cast (ref $arr) (local.get 0))
                            (local.get 1)))))

            (global $churn_sink (mut (ref null $node)) (ref.null $node))
            ;; Allocates escaping short-lived garbage to trigger multiple Minor GCs even under SRA.
            (func (export "churn") (param $n i32) (result i32)
                (local $i i32)
                (local $sum i32)
                (local $tmp (ref $node))
                (loop $lp
                    (local.set $tmp (struct.new $node (ref.null $node) (local.get $i)))
                    (global.set $churn_sink (local.get $tmp))
                    (local.set $sum
                        (i32.add (local.get $sum) (struct.get $node 1 (local.get $tmp))))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (local.get $n))))
                (global.set $churn_sink (ref.null $node))
                (local.get $sum))

            ;; Keeps 8 live GC refs in registers across allocation safepoints (Hill 10 + Hill 11).
            (func (export "live_regs_across_gc") (param $iters i32) (result i32)
                (local $a (ref $node))
                (local $b (ref $node))
                (local $c (ref $node))
                (local $d (ref $node))
                (local $e (ref $node))
                (local $f (ref $node))
                (local $g (ref $node))
                (local $h (ref $node))
                (local $i i32)
                (local.set $a (struct.new $node (ref.null $node) (i32.const 10)))
                (local.set $b (struct.new $node (ref.null $node) (i32.const 20)))
                (local.set $c (struct.new $node (ref.null $node) (i32.const 30)))
                (local.set $d (struct.new $node (ref.null $node) (i32.const 40)))
                (local.set $e (struct.new $node (ref.null $node) (i32.const 50)))
                (local.set $f (struct.new $node (ref.null $node) (i32.const 60)))
                (local.set $g (struct.new $node (ref.null $node) (i32.const 70)))
                (local.set $h (struct.new $node (ref.null $node) (i32.const 80)))
                (loop $lp
                    ;; Escape each transient node to `$churn_sink` so GC SROA/dead-alloc elimination
                    ;; cannot fold the Minor GC pressure loop away, and link `$a..$h` so live GC
                    ;; register roots stay allocated across safepoints.
                    (global.set $churn_sink (struct.new $node (local.get $a) (local.get $i)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (local.get $iters))))
                (global.set $churn_sink (ref.null $node))
                (i32.add
                    (i32.add
                        (i32.add (struct.get $node 1 (local.get $a)) (struct.get $node 1 (local.get $b)))
                        (i32.add (struct.get $node 1 (local.get $c)) (struct.get $node 1 (local.get $d))))
                    (i32.add
                        (i32.add (struct.get $node 1 (local.get $e)) (struct.get $node 1 (local.get $f)))
                        (i32.add (struct.get $node 1 (local.get $g)) (struct.get $node 1 (local.get $h))))))
        )"#,
    )
    .expect("wat");

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let module = Module::new(&engine, &wasm).expect("module");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("inst");

    let mk_node = inst
        .get_typed_func::<i32, Option<Rooted<AnyRef>>>(&mut store, "mk_node")
        .unwrap();
    let mk_arr = inst
        .get_typed_func::<i32, Option<Rooted<AnyRef>>>(&mut store, "mk_arr")
        .unwrap();
    let set_child = inst
        .get_typed_func::<(Option<Rooted<AnyRef>>, Option<Rooted<AnyRef>>), ()>(
            &mut store,
            "set_child",
        )
        .unwrap();
    let get_child_val = inst
        .get_typed_func::<Option<Rooted<AnyRef>>, i32>(&mut store, "get_child_val")
        .unwrap();
    let arr_set = inst
        .get_typed_func::<(Option<Rooted<AnyRef>>, i32, Option<Rooted<AnyRef>>), ()>(
            &mut store, "arr_set",
        )
        .unwrap();
    let arr_fill = inst
        .get_typed_func::<(Option<Rooted<AnyRef>>, i32, Option<Rooted<AnyRef>>, i32), ()>(
            &mut store, "arr_fill",
        )
        .unwrap();
    let arr_copy = inst
        .get_typed_func::<(
            Option<Rooted<AnyRef>>,
            i32,
            Option<Rooted<AnyRef>>,
            i32,
            i32,
        ), ()>(&mut store, "arr_copy")
        .unwrap();
    let arr_get_val = inst
        .get_typed_func::<(Option<Rooted<AnyRef>>, i32), i32>(&mut store, "arr_get_val")
        .unwrap();
    let churn = inst
        .get_typed_func::<i32, i32>(&mut store, "churn")
        .unwrap();
    let live_regs = inst
        .get_typed_func::<i32, i32>(&mut store, "live_regs_across_gc")
        .unwrap();

    // Allocate parents and promote them into Old Space via Minor GC.
    let old_parent = mk_node
        .call(&mut store, 1)
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap();
    let old_host_parent = mk_node
        .call(&mut store, 2)
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap();
    let old_arr = mk_arr
        .call(&mut store, 512)
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap(); // 4 KiB > 8 cards
    let old_fill_arr = mk_arr
        .call(&mut store, 64)
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap();
    let old_copy_dst = mk_arr
        .call(&mut store, 64)
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap();
    let nursery_parent_raw = old_parent.to_raw(&mut store).unwrap();
    let minor_before = store.gc_minor_count();
    let major_before = store.gc_major_count();
    churn.call(&mut store, 16_000).unwrap();
    assert!(store.gc_minor_count() > minor_before);
    assert_eq!(store.gc_major_count(), major_before);
    assert_ne!(old_parent.to_raw(&mut store).unwrap(), nursery_parent_raw);
    let old_parent_raw = old_parent.to_raw(&mut store).unwrap();
    let old_arr_raw = old_arr.to_raw(&mut store).unwrap();

    // Mutate Old objects to point to fresh Young Nursery objects across 2 full rounds!
    for round in 0..2i32 {
        let base = round * 1000;
        {
            let mut scope = RootScope::new(&mut store);
            let y1 = mk_node.call(&mut scope, base + 111).unwrap().unwrap();
            let y2 = mk_node.call(&mut scope, base + 222).unwrap().unwrap();
            let y3 = mk_node.call(&mut scope, base + 333).unwrap().unwrap();
            let y4 = mk_node.call(&mut scope, base + 444).unwrap().unwrap();
            let y5 = mk_node.call(&mut scope, base + 555).unwrap().unwrap();
            let y_src = mk_arr.call(&mut scope, 8).unwrap().unwrap();

            let p = old_parent.to_rooted(&mut scope);
            let hp = old_host_parent.to_rooted(&mut scope);
            let a = old_arr.to_rooted(&mut scope);
            let fa = old_fill_arr.to_rooted(&mut scope);
            let ca = old_copy_dst.to_rooted(&mut scope);

            // Wasm struct.set, array.set (index 400 is > 3 KiB from array header!), array.fill, array.copy
            set_child.call(&mut scope, (Some(p), Some(y1))).unwrap();
            arr_set.call(&mut scope, (Some(a), 400, Some(y2))).unwrap();
            arr_fill
                .call(&mut scope, (Some(fa), 10, Some(y3), 20))
                .unwrap();
            arr_set
                .call(&mut scope, (Some(y_src), 3, Some(y4)))
                .unwrap();
            arr_copy
                .call(&mut scope, (Some(ca), 12, Some(y_src), 3, 1))
                .unwrap();

            // Host StructRef::set_field + ArrayRef::set write barriers!
            hp.as_struct(&scope)
                .unwrap()
                .unwrap()
                .set_field(&mut scope, 0, Val::AnyRef(Some(y5)))
                .unwrap();
            a.as_array(&scope)
                .unwrap()
                .unwrap()
                .set(&mut scope, 500, Val::AnyRef(Some(y5)))
                .unwrap();
        }

        // Churn ~400 KiB of short-lived garbage -> triggers >= 3 Minor GCs without copying Old Space!
        let _ = churn.call(&mut store, 16_000).unwrap();

        let mut scope = RootScope::new(&mut store);
        let p = old_parent.to_rooted(&mut scope);
        let hp = old_host_parent.to_rooted(&mut scope);
        let a = old_arr.to_rooted(&mut scope);
        let fa = old_fill_arr.to_rooted(&mut scope);
        let ca = old_copy_dst.to_rooted(&mut scope);

        assert_eq!(get_child_val.call(&mut scope, Some(p)).unwrap(), base + 111);
        assert_eq!(
            arr_get_val.call(&mut scope, (Some(a), 400)).unwrap(),
            base + 222
        );
        assert_eq!(
            arr_get_val.call(&mut scope, (Some(fa), 25)).unwrap(),
            base + 333
        );
        assert_eq!(
            arr_get_val.call(&mut scope, (Some(ca), 12)).unwrap(),
            base + 444
        );
        assert_eq!(
            get_child_val.call(&mut scope, Some(hp)).unwrap(),
            base + 555
        );
        assert_eq!(
            arr_get_val.call(&mut scope, (Some(a), 500)).unwrap(),
            base + 555
        );
    }

    assert!(
        store.gc_minor_count() >= 5,
        "expected >= 5 minor GCs, got {}",
        store.gc_minor_count()
    );
    assert_eq!(
        store.gc_major_count(),
        major_before,
        "Old Space should not have triggered a Major GC while headroom remained"
    );
    assert_eq!(
        old_parent.to_raw(&mut store).unwrap(),
        old_parent_raw,
        "Old object address must remain stable across Minor GCs"
    );
    assert_eq!(
        old_arr.to_raw(&mut store).unwrap(),
        old_arr_raw,
        "Old array address must remain stable across Minor GCs"
    );

    // Exercise Hill 10 register-allocated GC refs across both Minor and Major GCs!
    assert_eq!(live_regs.call(&mut store, 40_000).unwrap(), 360);
    assert!(store.gc_minor_count() >= 10);
}

#[test]
fn generational_minor_gc_weakmap_ephemeron_and_externref_semantics() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wtime_aot_host::{
        ArrayRef, ArrayRefPre, ArrayType, ExternRef, FieldType, GcEphemeron, Mutability,
        StorageType, StructRef, StructRefPre, StructType, WeakAnyRef,
    };

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let mut store = Store::new(&engine, ());

    let st_ty = StructType::new(
        &engine,
        [
            FieldType::new(
                Mutability::Var,
                StorageType::ValType(wtime_aot_host::ValType::I32),
            ),
            FieldType::new(
                Mutability::Var,
                StorageType::ValType(wtime_aot_host::ValType::EXTERNREF),
            ),
        ],
    )
    .unwrap();
    let st_pre = StructRefPre::new(&mut store, st_ty);
    let eq_arr_ty = ArrayType::new(
        &engine,
        FieldType::new(
            Mutability::Var,
            StorageType::ValType(wtime_aot_host::ValType::ANYREF),
        ),
    );
    let eq_arr_pre = ArrayRefPre::new(&mut store, eq_arr_ty);
    let i8_arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
    let i8_pre = ArrayRefPre::new(&mut store, i8_arr_ty);

    let dropped_live = Arc::new(AtomicUsize::new(0));
    let dropped_dead = Arc::new(AtomicUsize::new(0));

    // Create Old objects: weakmap table, old key, old owner, and old struct holding live ExternRef.
    let (old_wm, old_owner, old_key, old_ext_holder) = {
        let mut scope = RootScope::new(&mut store);
        let ext_live = ExternRef::new(&mut scope, DropCounter(Arc::clone(&dropped_live))).unwrap();
        let _ext_dead = ExternRef::new(&mut scope, DropCounter(Arc::clone(&dropped_dead))).unwrap();
        let holder = StructRef::new(
            &mut scope,
            &st_pre,
            &[Val::I32(99), Val::ExternRef(Some(ext_live))],
        )
        .unwrap();
        let wm = ArrayRef::new(&mut scope, &eq_arr_pre, &Val::AnyRef(None), 6).unwrap();
        let owner =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(1), Val::ExternRef(None)]).unwrap();
        let key =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(2), Val::ExternRef(None)]).unwrap();
        let wm_raw = wm.to_anyref().to_raw(&mut scope).unwrap();
        unsafe { GcEphemeron::register_table_raw(&mut scope, wm_raw).unwrap() };
        (
            wm.to_owned_rooted(&mut scope).unwrap(),
            owner.to_owned_rooted(&mut scope).unwrap(),
            key.to_owned_rooted(&mut scope).unwrap(),
            holder.to_owned_rooted(&mut scope).unwrap(),
        )
    };
    // Promote them to Old Space (and sweep `_ext_dead`).
    store.gc(None).unwrap();
    assert_eq!(dropped_dead.load(Ordering::SeqCst), 1);
    assert_eq!(dropped_live.load(Ordering::SeqCst), 0);
    let major_before = store.gc_major_count();

    // Populate Old WeakMap, Ephemerons, and WeakRefs with Young objects!
    let (eph_live, eph_dead, weak_live, weak_dead, young_live_key) = {
        let mut scope = RootScope::new(&mut store);
        let y_val_for_old_key =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(777), Val::ExternRef(None)]).unwrap();
        let y_live_k =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(888), Val::ExternRef(None)]).unwrap();
        let y_live_v =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(889), Val::ExternRef(None)]).unwrap();
        let y_dead_k =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(666), Val::ExternRef(None)]).unwrap();
        let y_dead_v =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(667), Val::ExternRef(None)]).unwrap();
        let y_eph_v =
            StructRef::new(&mut scope, &st_pre, &[Val::I32(555), Val::ExternRef(None)]).unwrap();

        let wm = old_wm.to_rooted(&mut scope);
        let ok = old_key.to_rooted(&mut scope);
        wm.set(&mut scope, 0, Val::AnyRef(Some(ok.to_anyref())))
            .unwrap();
        wm.set(
            &mut scope,
            1,
            Val::AnyRef(Some(y_val_for_old_key.to_anyref())),
        )
        .unwrap();
        wm.set(&mut scope, 2, Val::AnyRef(Some(y_live_k.to_anyref())))
            .unwrap();
        wm.set(&mut scope, 3, Val::AnyRef(Some(y_live_v.to_anyref())))
            .unwrap();
        wm.set(&mut scope, 4, Val::AnyRef(Some(y_dead_k.to_anyref())))
            .unwrap();
        wm.set(&mut scope, 5, Val::AnyRef(Some(y_dead_v.to_anyref())))
            .unwrap();

        let e_live = GcEphemeron::new(&mut scope, &old_owner, &old_key, Some(&y_eph_v)).unwrap();
        let e_dead = GcEphemeron::new(&mut scope, &old_owner, &y_dead_k, Some(&y_dead_v)).unwrap();
        let w_live = WeakAnyRef::new(&mut scope, &old_owner, &y_live_k).unwrap();
        let w_dead = WeakAnyRef::new(&mut scope, &old_owner, &y_dead_k).unwrap();
        (
            e_live,
            e_dead,
            w_live,
            w_dead,
            y_live_k.to_owned_rooted(&mut scope).unwrap(),
        )
    };

    // Trigger several Minor GCs via short-lived byte arrays (NOT a Major GC).
    for _ in 0..12 {
        let mut scope = RootScope::new(&mut store);
        let _ = ArrayRef::new(&mut scope, &i8_pre, &Val::I32(3), 24 * 1024).unwrap();
    }
    assert!(store.gc_minor_count() >= 2);
    assert_eq!(store.gc_major_count(), major_before);
    // Live ExternRef inside Old struct MUST NOT be dropped by Minor GC!
    assert_eq!(dropped_live.load(Ordering::SeqCst), 0);

    // Check WeakMap, Ephemerons, and WeakRefs after Minor GC.
    {
        let mut scope = RootScope::new(&mut store);
        let wm = old_wm.to_rooted(&mut scope);
        let v0 = wm
            .get(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .expect("old_key -> young_val promoted");
        assert_eq!(
            v0.as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 0)
                .unwrap()
                .unwrap_i32(),
            777
        );
        let v1 = wm
            .get(&mut scope, 3)
            .unwrap()
            .unwrap_anyref()
            .expect("young_live_k -> young_live_v promoted");
        assert_eq!(
            v1.as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 0)
                .unwrap()
                .unwrap_i32(),
            889
        );
        assert!(
            wm.get(&mut scope, 4).unwrap().unwrap_anyref().is_none(),
            "dead young key must clear"
        );
        assert!(
            wm.get(&mut scope, 5).unwrap().unwrap_anyref().is_none(),
            "dead young val must clear"
        );

        assert!(eph_live.is_live(&scope).unwrap());
        let ev = eph_live
            .value(&mut scope)
            .unwrap()
            .expect("ephemeron young value promoted");
        assert_eq!(
            ev.as_struct(&scope)
                .unwrap()
                .unwrap()
                .field(&mut scope, 0)
                .unwrap()
                .unwrap_i32(),
            555
        );
        assert!(!eph_dead.is_live(&scope).unwrap());

        assert!(weak_live.upgrade(&mut scope).unwrap().is_some());
        assert!(weak_dead.upgrade(&mut scope).unwrap().is_none());
    }

    // Now drop `old_ext_holder` and trigger Major GC -> live ExternRef must finally be swept!
    drop(old_ext_holder);
    drop(young_live_key);
    store.gc(None).unwrap();
    assert_eq!(dropped_live.load(Ordering::SeqCst), 1);
}

#[test]
fn store_snapshot_roundtrips_gc_heap_funcrefs_globals_memory_and_weak_state() {
    use wtime_aot_host::{GcEphemeron, WeakAnyRef};

    let wasm = wat::parse_str(
        r#"(module
            (type $fn_i32 (func (param i32) (result i32)))
            (type $closure (struct (field (ref $fn_i32)) (field (mut i32)) (field (mut (ref null $closure)))))
            (type $arr (array (mut (ref null $closure))))

            (import "host" "bump" (func $host_bump (type $fn_i32)))

            (memory 1)
            (table $ftbl 2 funcref)
            (global $g_root (mut (ref null $closure)) (ref.null $closure))
            (global $g_churn (mut (ref null $closure)) (ref.null $closure))
            (global $g_fn (mut (ref null $fn_i32)) (ref.null $fn_i32))
            (global $g_counter (mut i32) (i32.const 0))

            (elem declare func $add_ten $host_bump)

            (func $add_ten (type $fn_i32)
                (i32.add (local.get 0) (i32.const 10)))

            (func (export "init_state") (result eqref)
                (local $leaf (ref $closure))
                (local $head (ref $closure))
                (local.set $leaf (struct.new $closure (ref.func $host_bump) (i32.const 7) (ref.null $closure)))
                (local.set $head (struct.new $closure (ref.func $add_ten) (i32.const 3) (local.get $leaf)))
                (global.set $g_root (local.get $head))
                (global.set $g_fn (ref.func $add_ten))
                (global.set $g_counter (i32.const 42))
                (table.set $ftbl (i32.const 0) (ref.func $add_ten))
                (table.set $ftbl (i32.const 1) (ref.func $host_bump))
                (i32.store (i32.const 64) (i32.const 0x12345678))
                (local.get $head))

            (func (export "invoke_snapshot_state") (param $x i32) (result i32)
                (local $head (ref $closure))
                (local $leaf (ref $closure))
                (local $r1 i32)
                (local $r2 i32)
                (local $r3 i32)
                (local.set $head (ref.as_non_null (global.get $g_root)))
                (local.set $leaf (ref.as_non_null (struct.get $closure 2 (local.get $head))))
                ;; Call Wasm funcref stored inside GC struct (`$add_ten(x)` = x + 10)
                (local.set $r1 (call_ref $fn_i32 (local.get $x) (struct.get $closure 0 (local.get $head))))
                ;; Call Host funcref stored inside nested GC struct (`$host_bump(r1)` = r1 + host_bias)
                (local.set $r2 (call_ref $fn_i32 (local.get $r1) (struct.get $closure 0 (local.get $leaf))))
                ;; Call indirect via restored table[1] (`$host_bump(100)`) + linear memory + global counter
                (local.set $r3 (call_indirect $ftbl (type $fn_i32) (i32.const 100) (i32.const 1)))
                (i32.add
                    (i32.add (local.get $r2) (local.get $r3))
                    (i32.add (i32.load (i32.const 64)) (global.get $g_counter))))

            (func (export "mutate_and_churn") (param $new_val i32) (result i32)
                (local $head (ref $closure))
                (local $fresh (ref $closure))
                (local $i i32)
                (local.set $head (ref.as_non_null (global.get $g_root)))
                (local.set $fresh (struct.new $closure (ref.func $add_ten) (local.get $new_val) (ref.null $closure)))
                ;; Write barrier on Old restored object -> Young fresh child!
                (struct.set $closure 2 (local.get $head) (local.get $fresh))
                (loop $lp
                    ;; Escape transient closure allocation to `$g_churn` so dead-alloc elimination
                    ;; does not fold away the Minor GC pressure loop.
                    (global.set $g_churn (struct.new $closure (ref.func $add_ten) (local.get $i) (ref.null $closure)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $lp (i32.lt_u (local.get $i) (i32.const 12000))))
                (global.set $g_churn (ref.null $closure))
                (struct.get $closure 1 (ref.as_non_null (struct.get $closure 2 (local.get $head)))))
        )"#,
    )
    .expect("wat");

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let module = Module::new(&engine, &wasm).expect("module");

    let make_store = |bias: i32| {
        let mut store = Store::new(&engine, bias);
        let mut linker = Linker::new(&engine);
        linker
            .func_wrap("host", "bump", |caller: Caller<'_, i32>, v: i32| -> i32 {
                v + *caller.data()
            })
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        (store, inst)
    };

    // 1. Initialize Store A (host bias = 1000) and capture snapshot + extra root + ephemeron + weak ref.
    let (mut store_a, inst_a) = make_store(1000);
    let init_a = inst_a
        .get_typed_func::<(), Option<Rooted<EqRef>>>(&mut store_a, "init_state")
        .unwrap();
    let head_root = init_a
        .call(&mut store_a, ())
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store_a)
        .unwrap();
    let eph_a = GcEphemeron::new(&mut store_a, &head_root, &head_root, Some(&head_root)).unwrap();
    let weak_a = WeakAnyRef::new(&mut store_a, &head_root, &head_root).unwrap();

    let snap = store_a
        .capture_snapshot(&[&head_root])
        .expect("capture snapshot");
    assert!(snap.heap_bytes_len() > 0);
    drop(store_a); // Destroy Store A completely before restoring into Store B & C!

    // 2. Restore into Store B (host bias = 5) and Store C (host bias = 200) — verifies host FuncRef remapping!
    for &(bias, mutate_v) in &[(5i32, 9001i32), (200i32, 7777i32)] {
        let (mut store, inst) = make_store(bias);
        let restored_roots = store.restore_snapshot(&snap).expect("restore snapshot");
        assert_eq!(restored_roots.len(), 1);

        // Verify rebound ephemeron & weak ref resolve cleanly to the restored root in this Store.
        let eph = store.rebind_ephemeron(eph_a);
        let weak = store.rebind_weak_ref(weak_a);
        assert!(eph.is_live(&store).unwrap());
        {
            let mut scope = RootScope::new(&mut store);
            let e_val = eph.value(&mut scope).unwrap().expect("ephemeron value");
            let w_val = weak.upgrade(&mut scope).unwrap().expect("weak upgrade");
            let r_val = restored_roots[0].to_rooted(&mut scope).to_anyref();
            assert!(Rooted::ref_eq(&scope, &e_val, &r_val).unwrap());
            assert!(Rooted::ref_eq(&scope, &w_val, &r_val).unwrap());
        }

        // Invoke restored GC closures (both Wasm & Host FuncRefs!), indirect table, linear memory, globals!
        let invoke = inst
            .get_typed_func::<i32, i32>(&mut store, "invoke_snapshot_state")
            .unwrap();
        // x=5 -> r1=15, r2=15+bias, r3=100+bias, mem=0x12345678, global=42
        let expected = (15 + bias) + (100 + bias) + 0x1234_5678 + 42;
        assert_eq!(invoke.call(&mut store, 5).unwrap(), expected);

        // Mutate restored Old object to point to fresh Young child + trigger Minor GCs + Major GC!
        let mutate = inst
            .get_typed_func::<i32, i32>(&mut store, "mutate_and_churn")
            .unwrap();
        assert_eq!(mutate.call(&mut store, mutate_v).unwrap(), mutate_v);
        assert!(store.gc_minor_count() >= 1);
        store.gc(None).unwrap();
        assert!(eph.is_live(&store).unwrap());
    }
}

#[test]
fn store_snapshot_portable_bytes_roundtrip_across_engines_with_shifted_canon_ids() {
    use wtime_aot_host::{GcEphemeron, StoreSnapshot, WeakAnyRef};

    let decoy_wasm = wat::parse_str(
        r#"(module
            (type $d0 (struct (field i64) (field f64)))
            (type $d1 (array (mut i32)))
            (type $d2 (struct (field (ref null $d0)) (field (ref null $d1))))
            (func (export "noop") (param (ref null $d2)) (result i32) (i32.const 1))
        )"#,
    )
    .expect("decoy wat");

    let main_wasm = wat::parse_str(
        r#"(module
            (type $fn_i32 (func (param i32) (result i32)))
            (type $node (struct (field (ref $fn_i32)) (field (mut i32)) (field (mut (ref null $node)))))
            (type $bytes (array (mut i8)))
            (import "host" "add_bias" (func $host_add (type $fn_i32)))
            (memory 1)
            (global $g_node (mut (ref null $node)) (ref.null $node))
            (global $g_buf (mut (ref null $bytes)) (ref.null $bytes))
            (elem declare func $double $host_add)
            (func $double (type $fn_i32) (i32.mul (local.get 0) (i32.const 2)))
            (func (export "seed") (result eqref)
                (local $leaf (ref $node))
                (local $head (ref $node))
                (local $arr (ref $bytes))
                (local.set $leaf (struct.new $node (ref.func $host_add) (i32.const 9) (ref.null $node)))
                (local.set $head (struct.new $node (ref.func $double) (i32.const 4) (local.get $leaf)))
                (local.set $arr (array.new $bytes (i32.const 0x5A) (i32.const 16)))
                (global.set $g_node (local.get $head))
                (global.set $g_buf (local.get $arr))
                (i32.store (i32.const 128) (i32.const 777))
                (local.get $head))
            (func (export "check") (param $x i32) (result i32)
                (local $head (ref $node))
                (local $leaf (ref $node))
                (local $arr (ref $bytes))
                (local $v i32)
                (local.set $head (ref.as_non_null (global.get $g_node)))
                (local.set $leaf (ref.as_non_null (struct.get $node 2 (local.get $head))))
                (local.set $arr (ref.as_non_null (global.get $g_buf)))
                (local.set $v (call_ref $fn_i32 (local.get $x) (struct.get $node 0 (local.get $head))))
                (local.set $v (call_ref $fn_i32 (local.get $v) (struct.get $node 0 (local.get $leaf))))
                (i32.add
                    (i32.add (local.get $v) (i32.load (i32.const 128)))
                    (i32.add (array.get_u $bytes (local.get $arr) (i32.const 3)) (array.len (local.get $arr)))))
        )"#,
    )
    .expect("main wat");

    let make_engine = || {
        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024);
        Engine::new(&cfg).expect("engine")
    };

    // Process/Engine A: compile `main_wasm`, serialize both the Module and the StoreSnapshot to raw bytes!
    let engine_a = make_engine();
    let mod_a = Module::new(&engine_a, &main_wasm).expect("mod_a");
    let mod_bytes = mod_a.serialize().expect("serialize mod_a");
    let fp_a = mod_a.fingerprint();

    let mut store_a = Store::new(&engine_a, 10i32);
    let mut linker_a = Linker::new(&engine_a);
    linker_a
        .func_wrap(
            "host",
            "add_bias",
            |caller: Caller<'_, i32>, v: i32| -> i32 { v + *caller.data() },
        )
        .unwrap();
    let inst_a = linker_a.instantiate(&mut store_a, &mod_a).unwrap();
    assert_eq!(store_a.instance_count(), 1);
    assert_eq!(store_a.instance_module(0).unwrap().fingerprint(), fp_a);
    assert!(store_a.instance_module(1).is_none());

    let root_a = inst_a
        .get_typed_func::<(), Option<Rooted<EqRef>>>(&mut store_a, "seed")
        .unwrap()
        .call(&mut store_a, ())
        .unwrap()
        .unwrap()
        .to_owned_rooted(&mut store_a)
        .unwrap();
    let eph_parts = GcEphemeron::new(&mut store_a, &root_a, &root_a, Some(&root_a))
        .unwrap()
        .to_raw_parts();
    let weak_parts = WeakAnyRef::new(&mut store_a, &root_a, &root_a)
        .unwrap()
        .to_raw_parts();

    let snap_a = store_a.capture_snapshot(&[&root_a]).expect("capture");
    let snap_bytes = snap_a.to_bytes();
    assert!(snap_bytes.len() > 64);
    drop(store_a);
    drop(mod_a);
    drop(engine_a);

    // Integrity / corruption checks on `from_bytes`.
    assert!(StoreSnapshot::from_bytes(&snap_bytes[..12]).is_err());
    let mut tampered = snap_bytes.clone();
    tampered[20] ^= 0xFF;
    assert!(StoreSnapshot::from_bytes(&tampered).is_err());

    // Process/Engine B: load `decoy_wasm` FIRST so EVERY canonical type ID of `main_wasm` shifts!
    let engine_b = make_engine();
    let _decoy = Module::new(&engine_b, &decoy_wasm).expect("decoy");
    let mod_b = unsafe { Module::deserialize(&engine_b, &mod_bytes) }.expect("deserialize mod_b");
    assert_eq!(mod_b.fingerprint(), fp_a);

    let snap_b = StoreSnapshot::from_bytes(&snap_bytes).expect("decode snapshot");
    assert_eq!(snap_b.instance_count(), 1);

    let mut store_b = Store::new(&engine_b, 500i32);
    let mut linker_b = Linker::new(&engine_b);
    linker_b
        .func_wrap(
            "host",
            "add_bias",
            |caller: Caller<'_, i32>, v: i32| -> i32 { v + *caller.data() },
        )
        .unwrap();
    let inst_b = linker_b.instantiate(&mut store_b, &mod_b).unwrap();
    let restored_roots = store_b
        .restore_snapshot(&snap_b)
        .expect("cross-engine restore with shifted canon IDs");
    assert_eq!(restored_roots.len(), 1);

    // Reconstruct WeakAnyRef & GcEphemeron solely from raw `(slot_idx, generation)` parts!
    let eph_b = store_b.ephemeron_from_raw_parts(eph_parts.0, eph_parts.1);
    let weak_b = store_b.weak_ref_from_raw_parts(weak_parts.0, weak_parts.1);
    assert!(eph_b.is_live(&store_b).unwrap());
    {
        let mut scope = RootScope::new(&mut store_b);
        let ev = eph_b.value(&mut scope).unwrap().unwrap();
        let wv = weak_b.upgrade(&mut scope).unwrap().unwrap();
        let rv = restored_roots[0].to_rooted(&mut scope).to_anyref();
        assert!(Rooted::ref_eq(&scope, &ev, &rv).unwrap());
        assert!(Rooted::ref_eq(&scope, &wv, &rv).unwrap());
    }

    // Call restored closures + verify remapped struct/array types + linear memory + post-restore GC!
    let check_b = inst_b
        .get_typed_func::<i32, i32>(&mut store_b, "check")
        .unwrap();
    // x=11 -> double(11)=22 -> host_add(22)=522 -> + 777 + 0x5A (90) + 16 = 1405
    assert_eq!(check_b.call(&mut store_b, 11).unwrap(), 1405);
    store_b.gc(None).unwrap();
    assert_eq!(check_b.call(&mut store_b, 11).unwrap(), 1405);
    assert!(eph_b.is_live(&store_b).unwrap());
}

#[test]
fn store_snapshot_with_externs_roundtrips_host_payloads_and_weak_handles_across_engines() {
    use wtime_aot_host::{ExternRef, StoreSnapshot, WeakAnyRef};

    struct TaggedWeak {
        tag: u32,
        weak: WeakAnyRef,
    }

    let wasm = wat::parse_str(
        r#"(module
            (type $box (struct (field (mut i32)) (field (mut externref)) (field (mut anyref))))
            (global $g_box (mut (ref null $box)) (ref.null $box))

            (func (export "alloc") (param $n i32) (param $ext externref) (result eqref)
                (local $b (ref $box))
                (local.set $b (struct.new $box (local.get $n) (local.get $ext) (any.convert_extern (local.get $ext))))
                (global.set $g_box (local.get $b))
                (local.get $b))

            (func (export "get_ext") (result externref)
                (struct.get $box 1 (ref.as_non_null (global.get $g_box))))

            (func (export "get_boxed_ext") (result externref)
                (extern.convert_any (struct.get $box 2 (ref.as_non_null (global.get $g_box)))))

            (func (export "get_num") (result i32)
                (struct.get $box 0 (ref.as_non_null (global.get $g_box))))
        )"#,
    )
    .expect("wat");

    let make_engine = || {
        let mut cfg = Config::new();
        cfg.wasm_gc(true);
        Engine::new(&cfg).expect("engine")
    };

    let engine_a = make_engine();
    let mod_a = Module::new(&engine_a, &wasm).expect("compile");
    let mod_bytes = mod_a.serialize().expect("serialize");
    let mut store_a = Store::new(&engine_a, ());
    let linker_a = Linker::new(&engine_a);
    let inst_a = linker_a.instantiate(&mut store_a, &mod_a).unwrap();

    let root_a = {
        let mut scope = RootScope::new(&mut store_a);
        let target = inst_a
            .get_typed_func::<(i32, Option<Rooted<ExternRef>>), Option<Rooted<EqRef>>>(
                &mut scope, "alloc",
            )
            .unwrap()
            .call(&mut scope, (77, None))
            .unwrap()
            .unwrap()
            .to_owned_rooted(&mut scope)
            .unwrap();
        let weak = WeakAnyRef::new(&mut scope, &target, &target).unwrap();
        let ext = ExternRef::new(&mut scope, TaggedWeak { tag: 0xBEEF, weak }).unwrap();
        let boxed = inst_a
            .get_typed_func::<(i32, Option<Rooted<ExternRef>>), Option<Rooted<EqRef>>>(
                &mut scope, "alloc",
            )
            .unwrap()
            .call(&mut scope, (42, Some(ext)))
            .unwrap()
            .unwrap();
        (target, boxed.to_owned_rooted(&mut scope).unwrap())
    };

    // Default capture_snapshot without extern encoder must still refuse live host ExternRefs.
    assert!(store_a.capture_snapshot(&[&root_a.0, &root_a.1]).is_err());

    let snap_bytes = store_a
        .capture_snapshot_with_externs(&[&root_a.0, &root_a.1], |any| {
            let tw = any
                .downcast_ref::<TaggedWeak>()
                .ok_or_else(|| wtime_aot_host::Error::msg("unexpected extern payload"))?;
            let (slot, gen_id) = tw.weak.to_raw_parts();
            let mut buf = Vec::with_capacity(12);
            buf.extend_from_slice(&tw.tag.to_le_bytes());
            buf.extend_from_slice(&slot.to_le_bytes());
            buf.extend_from_slice(&gen_id.to_le_bytes());
            Ok(buf)
        })
        .expect("capture_snapshot_with_externs")
        .to_bytes();

    drop(store_a);
    drop(mod_a);
    drop(engine_a);

    let engine_b = make_engine();
    let mod_b = unsafe { Module::deserialize(&engine_b, &mod_bytes) }.unwrap();
    let snap_b = StoreSnapshot::from_bytes(&snap_bytes).unwrap();
    let mut store_b = Store::new(&engine_b, ());
    let linker_b = Linker::new(&engine_b);
    let inst_b = linker_b.instantiate(&mut store_b, &mod_b).unwrap();

    // Default restore_snapshot without decoder must refuse snapshots containing extern entries.
    assert!(store_b.restore_snapshot(&snap_b).is_err());

    let restored = store_b
        .restore_snapshot_with_externs(&snap_b, |ctx, bytes| {
            assert_eq!(bytes.len(), 12);
            let tag = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
            let slot = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
            let gen_id = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
            Ok(Box::new(TaggedWeak {
                tag,
                weak: ctx.weak_ref_from_raw_parts(slot, gen_id),
            }))
        })
        .expect("restore_snapshot_with_externs");
    assert_eq!(restored.len(), 2);

    // Verify both the direct externref field and the InternalExternBox roundtrip + survive GC!
    store_b.gc(None).unwrap();
    assert_eq!(
        inst_b
            .get_typed_func::<(), i32>(&mut store_b, "get_num")
            .unwrap()
            .call(&mut store_b, ())
            .unwrap(),
        42
    );
    {
        let mut scope = RootScope::new(&mut store_b);
        let e1 = inst_b
            .get_typed_func::<(), Option<Rooted<ExternRef>>>(&mut scope, "get_ext")
            .unwrap()
            .call(&mut scope, ())
            .unwrap()
            .expect("direct externref");
        let e2 = inst_b
            .get_typed_func::<(), Option<Rooted<ExternRef>>>(&mut scope, "get_boxed_ext")
            .unwrap()
            .call(&mut scope, ())
            .unwrap()
            .expect("boxed externref");
        let tw1 = e1
            .data(&scope)
            .unwrap()
            .unwrap()
            .downcast_ref::<TaggedWeak>()
            .unwrap();
        let tw2 = e2
            .data(&scope)
            .unwrap()
            .unwrap()
            .downcast_ref::<TaggedWeak>()
            .unwrap();
        assert_eq!(tw1.tag, 0xBEEF);
        assert_eq!(tw2.tag, 0xBEEF);
        let weak_copy = tw1.weak;
        let upgraded = weak_copy.upgrade(&mut scope).unwrap().expect("weak alive");
        let target_ref = restored[0].to_rooted(&mut scope).to_anyref();
        assert!(Rooted::ref_eq(&scope, &upgraded, &target_ref).unwrap());
    }
}

#[test]
fn snapshot_restore_preserves_grown_imports_without_replaying_start() {
    let engine = default_engine();
    let module = Module::new(
        &engine,
        parse_wat(
            r#"(module
        (import "env" "memory" (memory 2 4))
        (func $start
            (if (i32.eqz (i32.load8_u (i32.const 0))) (then unreachable))
            (i32.store8 (i32.const 0) (i32.const 0)))
        (start $start))"#,
        ),
    )
    .unwrap();

    let mut store = Store::new(&engine, ());
    let mem = Memory::new(&mut store, MemoryType::new(1, Some(4))).unwrap();
    mem.grow(&mut store, 1).unwrap();
    mem.write(&mut store, 0, &[1]).unwrap();
    Instance::new(&mut store, &module, &[Extern::Memory(mem)]).unwrap();
    assert_eq!(mem.data(&store)[0], 0);
    mem.write(&mut store, 1, &[91]).unwrap();
    let image = store.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();

    let mut restored = Store::new(&engine, ());
    let dest = Memory::new(&mut restored, MemoryType::new(1, Some(4))).unwrap();
    dest.grow(&mut restored, 1).unwrap();
    Instance::new_for_snapshot_restore(&mut restored, &module, &[Extern::Memory(dest)]).unwrap();
    restored.restore_snapshot(&image).unwrap();
    assert_eq!(&dest.data(&restored)[..2], &[0, 91]);
}

#[test]
fn aggregate_linear_memory_budget_tracks_guest_growth_and_last_owner() {
    const PAGE: usize = 65536;
    let engine = default_engine();
    let budget = wtime_aot_host::LinearMemoryBudget::new(4 * PAGE);
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new()
            .linear_memory_budget(budget.clone())
            .build(),
    );
    store.limiter(|limits| limits);
    let failed = Module::new(
        &engine,
        parse_wat("(module (memory 2) (memory 3 3 shared))"),
    )
    .unwrap();
    assert!(Instance::new(&mut store, &failed, &[]).is_err());
    assert_eq!(budget.used(), 0);

    let owner = Module::new(
        &engine,
        parse_wat(
            r#"(module
        (memory (export "private") 1 4)
        (memory (export "shared") 1 4 shared)
    )"#,
        ),
    )
    .unwrap();
    let owner = Instance::new(&mut store, &owner, &[]).unwrap();
    let private = owner.get_memory(&mut store, "private").unwrap();
    let shared = owner.get_shared_memory(&mut store, "shared").unwrap();
    let guest = Module::new(
        &engine,
        parse_wat(
            r#"(module
        (import "x" "p" (memory $p 1 4))
        (import "x" "s" (memory $s 1 4 shared))
        (func (export "gp") (param i32) (result i32) (memory.grow $p (local.get 0)))
        (func (export "gs") (param i32) (result i32) (memory.grow $s (local.get 0)))
    )"#,
        ),
    )
    .unwrap();
    let guest =
        Instance::new(&mut store, &guest, &[private.into(), shared.clone().into()]).unwrap();
    assert_eq!(budget.used(), 2 * PAGE);
    let gp = guest.get_typed_func::<i32, i32>(&mut store, "gp").unwrap();
    let gs = guest.get_typed_func::<i32, i32>(&mut store, "gs").unwrap();
    assert_eq!(gp.call(&mut store, 1).unwrap(), 1);
    assert_eq!(gs.call(&mut store, 1).unwrap(), 1);
    assert_eq!(gp.call(&mut store, 1).unwrap(), -1);
    assert_eq!(gs.call(&mut store, 1).unwrap(), -1);
    assert!(shared.grow(1).is_err());
    assert_eq!(budget.used(), 4 * PAGE);
    drop(store);
    assert_eq!(budget.used(), 2 * PAGE);
    drop(shared);
    assert_eq!(budget.used(), 0);
}

#[test]
fn restore_discards_initial_data_in_aliasable_private_pages() {
    let mut config = Config::new();
    config.wasm_memory_views(true);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(
        &engine,
        parse_wat(r#"(module (memory (export "m") 1) (data (i32.const 0) "x"))"#),
    )
    .unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).unwrap();
    let memory = instance.get_memory(&mut store, "m").unwrap();
    memory.write(&mut store, 0, &[0]).unwrap();
    let image = store.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap();
    let mut restored = Store::new(&engine, ());
    let dest = Instance::new_for_snapshot_restore(&mut restored, &module, &[])
        .unwrap()
        .get_memory(&mut restored, "m")
        .unwrap();
    assert_eq!(dest.data(&restored)[0], b'x');
    restored.restore_snapshot(&image).unwrap();
    assert_eq!(dest.data(&restored)[0], 0);
}

#[test]
fn callee_saved_gc_regs_relocate_across_calls_reentry_and_tail_calls() {
    // Exercises live GC structs + externrefs held in callee-saved GP registers (`Rbx, Rbp, R12`
    // and memoryless `R13, R14`) across:
    //  1. Nested direct calls with mixed callee-saved push subsets (0, 2, 5 regs) + nursery churn.
    //  2. Reentrant Wasm -> Host (`store.gc(None)` + re-entering Wasm to churn nursery) -> Wasm.
    //  3. `try_table (catch)` where the callee triggers moving GC and then throws an exception.
    //  4. Tail-call chains (`return_call` / `return_call_ref`) triggering moving GC at the tail.
    let wat = r#"(module
        (type $box (struct (field (mut i32)) (field (mut anyref))))
        (type $arr (array (mut i8)))
        (type $tail_sig (func (param i32) (result i32)))
        (tag $boom (param i32))

        (import "env" "host_gc" (func $host_gc (param i32 externref) (result i32)))

        (table $ft 1 funcref)
        (elem (i32.const 0) $tail_leaf)

        ;; Leaf that allocates enough garbage to force Minor/Major GC, pushing few regs.
        (func $churn_leaf (export "churn_leaf") (param $n i32) (result i32)
            (local $i i32)
            (local $acc i32)
            (loop $lp
                (if (i32.lt_s (local.get $i) (local.get $n))
                    (then
                        (drop (array.new_default $arr (i32.const 4096)))
                        (local.set $acc (i32.add (local.get $acc) (i32.const 1)))
                        (local.set $i (i32.add (local.get $i) (i32.const 1)))
                        (br $lp))))
            (local.get $acc))

        ;; Intermediate callee that itself holds 4 live GC structs across `$churn_leaf`
        ;; (pushes multiple callee-saved regs, overwriting caller's saved slots!).
        (func $mid_heavy (param $base i32) (param $n i32) (result i32)
            (local $a (ref null $box))
            (local $b (ref null $box))
            (local $c (ref null $box))
            (local $d (ref null $box))
            (local.set $a (struct.new $box (i32.add (local.get $base) (i32.const 1)) (ref.null any)))
            (local.set $b (struct.new $box (i32.add (local.get $base) (i32.const 2)) (local.get $a)))
            (local.set $c (struct.new $box (i32.add (local.get $base) (i32.const 3)) (local.get $b)))
            (local.set $d (struct.new $box (i32.add (local.get $base) (i32.const 4)) (local.get $c)))
            (drop (call $churn_leaf (local.get $n)))
            (i32.add
                (i32.add
                    (struct.get $box 0 (local.get $a))
                    (struct.get $box 0 (local.get $b)))
                (i32.add
                    (struct.get $box 0 (local.get $c))
                    (struct.get $box 0 (local.get $d)))))

        ;; Intermediate callee that does NOT allocate/hold GC refs (pushes 0 or 1 callee-saved reg)
        ;; and forwards straight to `$mid_heavy`.
        (func $mid_light (param $base i32) (param $n i32) (result i32)
            (call $mid_heavy (local.get $base) (local.get $n)))

        ;; Tail-call chain: `$tail_entry` uses callee-saved regs then `return_call_ref` -> `$tail_leaf`.
        (func $tail_leaf (type $tail_sig)
            (drop (call $churn_leaf (local.get 0)))
            (i32.const 77))

        (func $tail_entry (param $n i32) (result i32)
            (local $tmp (ref null $box))
            (local.set $tmp (struct.new $box (local.get $n) (ref.null any)))
            (return_call_ref $tail_sig
                (struct.get $box 0 (local.get $tmp))
                (ref.func $tail_leaf)))

        ;; Callee that forces moving GC and then throws `$boom`.
        (func $gc_and_throw (param $n i32) (result i32)
            (drop (call $mid_heavy (i32.const 50) (local.get $n)))
            (throw $boom (i32.const 123)))

        ;; Outer orchestrator holding 5 live GC structs + 1 live externref across ALL 4 call kinds!
        (func (export "run") (param $n i32) (param $ext externref) (result i32)
            (local $s1 (ref null $box))
            (local $s2 (ref null $box))
            (local $s3 (ref null $box))
            (local $s4 (ref null $box))
            (local $s5 (ref null $box))
            (local $sum i32)
            (local $caught i32)
            (local.set $s1 (struct.new $box (i32.const 10) (ref.null any)))
            (local.set $s2 (struct.new $box (i32.const 20) (local.get $s1)))
            (local.set $s3 (struct.new $box (i32.const 30) (local.get $s2)))
            (local.set $s4 (struct.new $box (i32.const 40) (local.get $s3)))
            (local.set $s5 (struct.new $box (i32.const 50) (local.get $s4)))

            ;; 1. Direct nested call through light + heavy frames forcing moving GC.
            (local.set $sum (call $mid_light (i32.const 100) (local.get $n)))
            ;; 2. Reentrant Host -> GC + Wasm churn -> return (checks externref survival too!).
            (local.set $sum (i32.add (local.get $sum) (call $host_gc (local.get $n) (local.get $ext))))
            ;; 3. Tail-call chain forcing moving GC.
            (local.set $sum (i32.add (local.get $sum) (call $tail_entry (local.get $n))))
            ;; 4. try_table catch after moving GC inside callee!
            (local.set $caught
                (block $on_boom (result i32)
                    (try_table (result i32) (catch $boom $on_boom)
                        (call $gc_and_throw (local.get $n)))))
            (local.set $sum (i32.add (local.get $sum) (local.get $caught)))

            ;; Verify all 5 structs AND their chained references survived every relocation intact!
            (local.set $sum (i32.add (local.get $sum) (struct.get $box 0 (local.get $s1))))
            (local.set $sum (i32.add (local.get $sum) (struct.get $box 0 (local.get $s2))))
            (local.set $sum (i32.add (local.get $sum) (struct.get $box 0 (local.get $s3))))
            (local.set $sum (i32.add (local.get $sum) (struct.get $box 0 (local.get $s4))))
            (local.set $sum (i32.add (local.get $sum) (struct.get $box 0 (local.get $s5))))
            ;; Chase s5 -> s4 -> s3 -> s2 -> s1 to verify interior pointer updates too!
            (local.set $sum
                (i32.add (local.get $sum)
                    (struct.get $box 0
                        (ref.cast (ref $box)
                            (struct.get $box 1
                                (ref.cast (ref $box)
                                    (struct.get $box 1
                                        (ref.cast (ref $box)
                                            (struct.get $box 1
                                                (ref.cast (ref $box)
                                                    (struct.get $box 1 (local.get $s5))))))))))))
            ;; Verify externref survived intact by passing it back to host!
            (local.set $sum (i32.add (local.get $sum) (call $host_gc (i32.const 0) (local.get $ext))))
            (local.get $sum))
    )"#;

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_exceptions(true)
        .wasm_tail_call(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let module = Module::new(&engine, parse_wat(wat)).expect("compile module");
    let mut store = Store::new(&engine, ());

    let host_gc = wtime_aot_host::Func::wrap(
        &mut store,
        |mut caller: Caller<'_, ()>, n: i32, ext: Option<Rooted<ExternRef>>| -> i32 {
            use wtime_aot_host::AsContextMut as _;
            let payload = ext
                .as_ref()
                .and_then(|e| e.data(&caller).ok().flatten())
                .and_then(|a| a.downcast_ref::<i32>().copied())
                .expect("externref payload must survive moving GC");
            assert_eq!(payload, 9001);
            if n > 0 {
                // Force full Major GC while outer Wasm frame is paused on `gc_stack_chain`,
                // AND re-enter Wasm to churn the nursery!
                caller.as_context_mut().gc(None).unwrap();
                if let Some(churn_ext) = caller.get_export("churn_leaf")
                    && let Some(churn_func) = churn_ext.into_func()
                {
                    let churn = churn_func.typed::<i32, i32>(&caller).unwrap();
                    let _ = churn.call(&mut caller, n).unwrap();
                }
                caller.as_context_mut().gc(None).unwrap();
            }
            payload
        },
    );

    let inst = Instance::new(&mut store, &module, &[host_gc.into()]).expect("instantiate");
    let run = inst
        .get_typed_func::<(i32, Option<Rooted<ExternRef>>), i32>(&mut store, "run")
        .unwrap();

    let got = {
        let mut scope = RootScope::new(&mut store);
        let ext = ExternRef::new(&mut scope, 9001i32).unwrap();
        run.call(&mut scope, (40, Some(ext))).unwrap()
    };
    // mid_light(100) = 101+102+103+104 = 410
    // host_gc #1 = 9001
    // tail_entry = 77
    // caught boom = 123
    // s1..s5 = 10+20+30+40+50 = 150
    // chain s5->s1 = 10
    // host_gc #2 = 9001
    assert_eq!(got, 410 + 9001 + 77 + 123 + 150 + 10 + 9001);
    assert!(
        store.gc_count() >= 4,
        "expected >= 4 moving GCs during callee-saved reg stress test, got {}",
        store.gc_count()
    );
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]
#[test]
fn compact_v3_large_frame_roots_survive_minor_and_major_gc() {
    use std::fmt::Write as _;
    use wtime_aot::x64::gc_rt::{
        STORE_COMPACT_SAFEPOINTS_V3, STORE_COMPACT_SAFEPOINTS_V3_SENTINEL,
    };
    use wtime_aot_host::AsContextMut as _;

    const ROOTS: usize = 2300;
    let mut wat = format!(
        r#"(module
        (type $box (struct (field i32)))
        (type $roots (array (mut (ref null $box))))
        (type $bytes (array (mut i8)))
        (import "env" "major" (func $major))
        (func $make_roots (result (ref $roots))
            (local $roots (ref $roots)) (local $i i32)
            (local.set $roots (array.new_default $roots (i32.const {ROOTS})))
            (loop $fill
                (array.set $roots (local.get $roots) (local.get $i)
                    (struct.new $box (local.get $i)))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br_if $fill (i32.lt_u (local.get $i) (i32.const {ROOTS}))))
            (local.get $roots))
        (func (export "run") (param $len i32)
            (local $roots (ref null $roots)) (local $major_done i32)
            (local {})"#,
        "(ref null $box) ".repeat(ROOTS)
    );
    wat.push_str("(local.set $roots (call $make_roots))\n");
    for i in 0..ROOTS {
        writeln!(
            wat,
            "(local.set {} (array.get $roots (local.get $roots) (i32.const {i})))",
            i + 3
        )
        .unwrap();
    }
    wat.push_str(
        r#"(local.set $roots (ref.null $roots))
        (drop (array.new_default $bytes (local.get $len)))
        (drop (array.new_default $bytes (local.get $len)))
        (loop $check"#,
    );
    for i in 0..ROOTS {
        writeln!(
            wat,
            "(if (i32.ne (struct.get $box 0 (local.get {})) (i32.const {i})) (then unreachable))",
            i + 3
        )
        .unwrap();
    }
    wat.push_str(
        r#"(if (i32.eqz (local.get $major_done))
              (then (call $major) (local.set $major_done (i32.const 1)) (br $check))))))"#,
    );

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, parse_wat(&wat)).unwrap();

    let table = store_safepoint_table(&module);
    let word = |offset| u32::from_le_bytes(table[offset..offset + 4].try_into().unwrap());
    assert_eq!(word(4), STORE_COMPACT_SAFEPOINTS_V3);
    let run = module.functions().find(|f| f.index.as_u32() == 2).unwrap();
    let entries_off = word(8) as usize;
    let entries_end = entries_off + 12 * word(0) as usize;
    let sentinel = STORE_COMPACT_SAFEPOINTS_V3_SENTINEL;
    assert!((entries_off..entries_end).step_by(12).any(|off| {
        let ret_pc = word(off) as usize;
        let packed = word(off + 8);
        let frame_field = packed as u16 & sentinel;
        let count_field = (packed >> 16) as u16 & sentinel;
        (run.offset..run.offset + run.len).contains(&ret_pc)
            && frame_field < sentinel
            && 8 + u32::from(frame_field) * 16 > 16 * 1024
            && count_field == sentinel
    }));

    let mut store = Store::new(&engine, ());
    let major = wtime_aot_host::Func::wrap(&mut store, |mut caller: Caller<'_, ()>| {
        caller.as_context_mut().gc(None).unwrap();
    });
    let instance = Instance::new(&mut store, &module, &[major.into()]).unwrap();
    let run = instance
        .get_typed_func::<i32, ()>(&mut store, "run")
        .unwrap();
    let minor_before = store.gc_minor_count();
    let major_before = store.gc_major_count();
    // Two 90,000-byte allocations cannot both fit in the 128 KiB nursery.
    run.call(&mut store, 90_000).unwrap();
    assert!(store.gc_minor_count() > minor_before);
    assert_eq!(store.gc_major_count(), major_before + 1);
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]
fn store_safepoint_table(module: &Module) -> &[u8] {
    use wtime_aot_host::abi::{StoreModuleDesc, WtStoreGetDescFn};

    let elf = module.serialize().unwrap();
    let u32_at = |off| u32::from_le_bytes(elf[off..off + 4].try_into().unwrap()) as usize;
    let u64_at = |off| u64::from_le_bytes(elf[off..off + 8].try_into().unwrap()) as usize;
    let sections = u64_at(40);
    let section_size = u16::from_le_bytes(elf[58..60].try_into().unwrap()) as usize;
    let section_count = u16::from_le_bytes(elf[60..62].try_into().unwrap()) as usize;
    let dynsym = (0..section_count)
        .map(|i| sections + i * section_size)
        .find(|&off| u32_at(off + 4) == 11) // SHT_DYNSYM
        .unwrap();
    let symbols = u64_at(dynsym + 24);
    let dynstr = u64_at(sections + section_size * u32_at(dynsym + 40) + 24);
    let symbol_size = u64_at(dynsym + 56);
    let getter = (symbols..symbols + u64_at(dynsym + 32))
        .step_by(symbol_size)
        .find(|&off| elf[dynstr + u32_at(off)..].starts_with(b"wt_store_get_desc\0"))
        .unwrap();

    let image = module.image_range();
    let getter = image.start.wrapping_add(u64_at(getter + 8));
    assert!((image.start..image.end).contains(&getter));
    let mut desc = StoreModuleDesc::default();
    // The symbol belongs to the compiler-produced image kept alive by module.
    unsafe { std::mem::transmute::<*const u8, WtStoreGetDescFn>(getter)(&mut desc) };
    let table = desc.safepoint_header.cast::<u8>();
    assert!((image.start..image.end).contains(&table));
    assert!(table.addr() + 20 <= desc.code_start);
    let size = unsafe { table.add(16).cast::<u32>().read() } as usize;
    assert!(size <= desc.code_start - table.addr());
    unsafe { std::slice::from_raw_parts(table, size) }
}

#[test]
fn edge_alloc_fold_stub_dedup_minor_root_skips_and_warm_restore() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_exceptions(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");

    // Exercises:
    // - immutable GC global (`$const_box`) promoted on first GC and skipped in subsequent Minor GCs
    // - folded consecutive fixed allocations (`struct.new $pair (struct.new $leaf) (struct.new $leaf)`)
    // - deduplicated cold GC stubs sharing identical live callee-saved roots across a global.set barrier
    // - small br_table inlined helper + nested ArrayNewFixed/StructNew SRA + bounded <=256 loop
    // - Old-space OwnedRooted / WeakAnyRef / GcEphemeron updated with a Young value (`set_value`)
    // - Warm StoreSnapshot restore after Major GC (testing clear_old_a_dirty_cards + Vec reuse)
    let wasm = parse_wat(
        r#"(module
            (type $leaf (struct (field (mut i32))))
            (type $pair (struct (field (ref $leaf)) (field (ref $leaf))))
            (type $arr2 (array (mut (ref $leaf))))
            (global $const_box (ref $leaf) (struct.new $leaf (i32.const 777)))
            (global $sink (mut (ref null $leaf)) (ref.null $leaf))
            (global $pair_sink (mut (ref null $pair)) (ref.null $pair))

            (func $small_switch (param $k i32) (result i32)
                (block $d
                    (block $c
                        (block $b
                            (block $a
                                (br_table $a $b $c $d (local.get $k)))
                            (return (i32.const 10)))
                        (return (i32.const 20)))
                    (return (i32.const 30)))
                (i32.const 40))

            (func (export "alloc_and_verify") (param $n i32) (result i32)
                (local $keep1 (ref $leaf))
                (local $keep2 (ref $leaf))
                (local $p (ref $pair))
                (local $tmp_arr (ref $arr2))
                (local $i i32)
                (local $acc i32)
                (local.set $keep1 (struct.new $leaf (i32.const 11)))
                (local.set $keep2 (struct.new $leaf (i32.const 22)))
                (loop $lp
                    (if (i32.lt_s (local.get $i) (local.get $n))
                        (then
                            ;; Folded 3-alloc batch escaping to `$pair_sink` so it triggers Minor GC mid-loop
                            (local.set $p
                                (struct.new $pair
                                    (struct.new $leaf (local.get $i))
                                    (struct.new $leaf (i32.add (local.get $i) (i32.const 1)))))
                            (global.set $pair_sink (local.get $p))
                            ;; Barrier-separated allocations sharing live ($keep1, $keep2) -> shared cold stub!
                            (global.set $sink (struct.new $leaf (local.get $i)))
                            (global.set $sink (struct.new $leaf (i32.add (local.get $i) (i32.const 2))))
                            ;; Nested non-escaping ArrayNewFixed + StructNew -> SRA eliminated
                            (local.set $tmp_arr
                                (array.new_fixed $arr2 2
                                    (struct.new $leaf (call $small_switch (i32.and (local.get $i) (i32.const 3))))
                                    (struct.new $leaf (i32.const 5))))
                            (local.set $acc
                                (i32.add (local.get $acc)
                                    (i32.add
                                        (struct.get $leaf 0 (struct.get $pair 0 (local.get $p)))
                                        (i32.add
                                            (struct.get $leaf 0 (array.get $arr2 (local.get $tmp_arr) (i32.const 0)))
                                            (struct.get $leaf 0 (array.get $arr2 (local.get $tmp_arr) (i32.const 1)))))))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $lp))))
                (i32.add (local.get $acc)
                    (i32.add
                        (struct.get $leaf 0 (global.get $const_box))
                        (i32.add (struct.get $leaf 0 (local.get $keep1))
                                 (struct.get $leaf 0 (local.get $keep2))))))

            (func (export "make_leaf") (param $v i32) (result (ref $leaf))
                (struct.new $leaf (local.get $v)))
            (func (export "read_leaf") (param $r eqref) (result i32)
                (struct.get $leaf 0 (ref.cast (ref $leaf) (local.get $r))))
            (func (export "read_const") (result i32)
                (struct.get $leaf 0 (global.get $const_box)))
        )"#,
    );

    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("instantiate");
    let alloc_and_verify = inst
        .get_typed_func::<i32, i32>(&mut store, "alloc_and_verify")
        .unwrap();
    let make_leaf = inst
        .get_typed_func::<i32, Rooted<AnyRef>>(&mut store, "make_leaf")
        .unwrap();
    let read_leaf = inst
        .get_typed_func::<Option<Rooted<EqRef>>, i32>(&mut store, "read_leaf")
        .unwrap();
    let read_const = inst
        .get_typed_func::<(), i32>(&mut store, "read_const")
        .unwrap();

    // Seed Old-space OwnedRooted, WeakAnyRef, and GcEphemeron via Major GC, then update
    // ephemeron with a fresh Young Nursery value and trigger multiple Minor GCs!
    let (owner_root, key_root, weak, eph) = {
        let mut scope = RootScope::new(&mut store);
        let owner = make_leaf
            .call(&mut scope, 100)
            .unwrap()
            .to_owned_rooted(&mut scope)
            .unwrap();
        let key = make_leaf
            .call(&mut scope, 200)
            .unwrap()
            .to_owned_rooted(&mut scope)
            .unwrap();
        let weak = WeakAnyRef::new(&mut scope, &owner, &key).unwrap();
        let eph = GcEphemeron::new(
            &mut scope,
            &owner,
            &key,
            None::<&wtime_aot_host::OwnedRooted<AnyRef>>,
        )
        .unwrap();
        (owner, key, weak, eph)
    };
    // Promote everything to Old Space (clears all `*_may_have_young` flags).
    store.gc(None).unwrap();

    // Attach a brand-new Young Nursery object to the Old-space ephemeron (`ephemerons_may_have_young = true`).
    {
        let mut scope = RootScope::new(&mut store);
        let young_val = make_leaf.call(&mut scope, 4242).unwrap();
        eph.set_value(&mut scope, Some(&young_val)).unwrap();
    }

    // Churn enough allocations to run multiple Minor GCs (testing folded allocs, shared cold stubs,
    // immutable global skip, Old weak_refs skip, and dirty ephemeron Young promotion!).
    let n = 4_000i32;
    let got = alloc_and_verify.call(&mut store, n).unwrap();
    let expected_sum: i32 = (0..n)
        .map(|i| {
            let sw = match i & 3 {
                0 => 10,
                1 => 20,
                2 => 30,
                _ => 40,
            };
            i + sw + 5
        })
        .sum::<i32>()
        + 777
        + 11
        + 22;
    assert_eq!(got, expected_sum);
    assert!(
        store.gc_count() >= 3,
        "expected >= 3 GCs during alloc_and_verify, got {}",
        store.gc_count()
    );

    // Verify Old-space weak ref, immutable global, and ephemeron's newly promoted Young value survived!
    assert_eq!(read_const.call(&mut store, ()).unwrap(), 777);
    {
        let mut scope = RootScope::new(&mut store);
        let upgraded = weak
            .upgrade(&mut scope)
            .unwrap()
            .expect("weak target must stay alive");
        let eq = upgraded.as_eqref(&scope).unwrap().unwrap();
        assert_eq!(read_leaf.call(&mut scope, Some(eq)).unwrap(), 200);
        let ev = eph
            .value(&mut scope)
            .unwrap()
            .expect("ephemeron young value must survive Minor GC");
        let eq_v = ev.as_eqref(&scope).unwrap().unwrap();
        assert_eq!(read_leaf.call(&mut scope, Some(eq_v)).unwrap(), 4242);
    }

    // Capture snapshot, run Major GC on dst (flipping OLD_A -> OLD_B), then warm-restore multiple times.
    let snap = store
        .capture_snapshot::<wtime_aot_host::OwnedRooted<EqRef>>(&[])
        .unwrap();
    let mut dst = Store::new(&engine, ());
    let dst_inst = Instance::new(&mut dst, &module, &[]).unwrap();
    let dst_run = dst_inst
        .get_typed_func::<i32, i32>(&mut dst, "alloc_and_verify")
        .unwrap();
    let dst_const = dst_inst
        .get_typed_func::<(), i32>(&mut dst, "read_const")
        .unwrap();
    dst.gc(None).unwrap(); // flips OLD_A -> OLD_B before warm restore!
    for _ in 0..5 {
        dst.restore_snapshot(&snap).unwrap();
        assert_eq!(dst_const.call(&mut dst, ()).unwrap(), 777);
        assert_eq!(dst_run.call(&mut dst, 500).unwrap(), {
            (0..500)
                .map(|i| {
                    let sw = match i & 3 {
                        0 => 10,
                        1 => 20,
                        2 => 30,
                        _ => 40,
                    };
                    i + sw + 5
                })
                .sum::<i32>()
                + 777
                + 11
                + 22
        });
    }
    drop((owner_root, key_root));
}

#[test]
fn single_local_gc_alloc_loop_and_spilled_folded_batch_survive_minor_gc() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).expect("engine");
    let wasm = parse_wat(
        r#"(module
            (type $leaf (struct (field (mut i32))))
            (type $pair (struct (field (ref $leaf)) (field (ref $leaf))))
            (type $quad (struct (field (ref $leaf)) (field (ref $leaf)) (field (ref $leaf)) (field (ref $leaf))))
            (global $sink_l (mut (ref null $leaf)) (ref.null $leaf))
            (global $sink_q (mut (ref null $quad)) (ref.null $quad))

            ;; Only 1 local ($i) besides param $n: R8/R9 are unused by Wasm locals, so
            ;; pick_hoisted_interrupt_ptr_reg MUST NOT hoist across the ColdGcAllocStub!
            (func (export "churn_one_local") (param $n i32) (result i32)
                (local $i i32)
                (loop $lp
                    (if (i32.lt_s (local.get $i) (local.get $n))
                        (then
                            (global.set $sink_l (struct.new $leaf (local.get $i)))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $lp))))
                (struct.get $leaf 0 (ref.as_non_null (global.get $sink_l))))

            ;; High register pressure around a 5-object folded batch (4 leaves + 1 quad) to
            ;; exercise both in-register LEA anchors and spilled tail-offset fallback across GC.
            (func (export "spilled_batch") (param $n i32) (result i32)
                (local $i i32) (local $acc i32)
                (local $a i32) (local $b i32) (local $c i32) (local $d i32)
                (local $e i32) (local $f i32) (local $g i32) (local $h i32)
                (local $k i32) (local $m i32)
                (local $q (ref null $quad))
                (local.set $a (i32.const 1)) (local.set $b (i32.const 2))
                (local.set $c (i32.const 3)) (local.set $d (i32.const 4))
                (local.set $e (i32.const 5)) (local.set $f (i32.const 6))
                (local.set $g (i32.const 7)) (local.set $h (i32.const 8))
                (local.set $k (i32.const 9)) (local.set $m (i32.const 10))
                (loop $lp
                    (if (i32.lt_s (local.get $i) (local.get $n))
                        (then
                            (local.set $q
                                (struct.new $quad
                                    (struct.new $leaf (i32.add (local.get $i) (local.get $a)))
                                    (struct.new $leaf (i32.add (local.get $i) (local.get $b)))
                                    (struct.new $leaf (i32.add (local.get $i) (local.get $c)))
                                    (struct.new $leaf (i32.add (local.get $i) (local.get $d)))))
                            (global.set $sink_q (local.get $q))
                            (local.set $acc
                                (i32.add (local.get $acc)
                                    (i32.add
                                        (i32.add
                                            (struct.get $leaf 0 (struct.get $quad 0 (ref.as_non_null (local.get $q))))
                                            (struct.get $leaf 0 (struct.get $quad 1 (ref.as_non_null (local.get $q)))))
                                        (i32.add
                                            (struct.get $leaf 0 (struct.get $quad 2 (ref.as_non_null (local.get $q))))
                                            (struct.get $leaf 0 (struct.get $quad 3 (ref.as_non_null (local.get $q))))))))
                            (local.set $a (i32.xor (local.get $a) (local.get $e)))
                            (local.set $b (i32.xor (local.get $b) (local.get $f)))
                            (local.set $c (i32.xor (local.get $c) (local.get $g)))
                            (local.set $d (i32.xor (local.get $d) (local.get $h)))
                            (local.set $e (i32.xor (local.get $e) (local.get $k)))
                            (local.set $f (i32.xor (local.get $f) (local.get $m)))
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $lp))))
                (local.get $acc))

            ;; Unrolled 64-iteration bounded inner loop inside an outer loop.
            (func (export "bounded_hash") (param $reps i32) (result i64)
                (local $r i32) (local $i i32) (local $h i32) (local $acc i64)
                (loop $outer
                    (if (i32.lt_s (local.get $r) (local.get $reps))
                        (then
                            (local.set $i (i32.const 0))
                            (local.set $h (local.get $r))
                            (loop $inner
                                (local.set $h (i32.add (i32.mul (local.get $h) (i32.const 31)) (local.get $i)))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br_if $inner (i32.lt_s (local.get $i) (i32.const 64))))
                            (local.set $acc (i64.add (local.get $acc) (i64.extend_i32_s (local.get $h))))
                            (local.set $r (i32.add (local.get $r) (i32.const 1)))
                            (br $outer))))
                (local.get $acc))
        )"#,
    );
    let module = Module::new(&engine, &wasm).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("instantiate");
    let churn = inst
        .get_typed_func::<i32, i32>(&mut store, "churn_one_local")
        .unwrap();
    let spilled = inst
        .get_typed_func::<i32, i32>(&mut store, "spilled_batch")
        .unwrap();
    let bounded = inst
        .get_typed_func::<i32, i64>(&mut store, "bounded_hash")
        .unwrap();

    assert_eq!(churn.call(&mut store, 20_000).unwrap(), 19_999);
    assert!(
        store.gc_count() >= 5,
        "expected >= 5 GCs during churn_one_local, got {}",
        store.gc_count()
    );

    let gc_before = store.gc_count();
    let got_spilled = spilled.call(&mut store, 4_000).unwrap();
    assert!(
        store.gc_count() > gc_before,
        "expected GCs during spilled_batch"
    );
    let mut expected_spilled = 0i32;
    let (mut a, mut b, mut c, mut d, mut e, mut f, g, h, k, m) = (1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    for i in 0..4_000i32 {
        expected_spilled = expected_spilled
            .wrapping_add(i.wrapping_add(a))
            .wrapping_add(i.wrapping_add(b))
            .wrapping_add(i.wrapping_add(c))
            .wrapping_add(i.wrapping_add(d));
        a ^= e;
        b ^= f;
        c ^= g;
        d ^= h;
        e ^= k;
        f ^= m;
    }
    assert_eq!(got_spilled, expected_spilled);

    let got_hash = bounded.call(&mut store, 200).unwrap();
    let mut expected_hash = 0i64;
    for r in 0..200i32 {
        let mut hv = r;
        for i in 0..64i32 {
            hv = hv.wrapping_mul(31).wrapping_add(i);
        }
        expected_hash = expected_hash.wrapping_add(i64::from(hv));
    }
    assert_eq!(got_hash, expected_hash);
}

#[test]
fn store_memoryless_transitive_cross_module_call_preserves_r13_r14_gc_and_scalars() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).expect("engine");

    // Memoryful helper module: its memory base/len are non-zero so `emit_store_import_trampoline`
    // loads non-zero values into `R14`/`R13`, then invokes host GC while outer memoryless frames
    // hold live GC structs and scalars across a transitive local call.
    let mem_wat = r#"(module
        (type $gc_marker (struct (field i32)))
        (import "env" "host_gc" (func $host_gc (param i32) (result i32)))
        (memory (export "mem") 2)
        (func (export "touch_and_gc") (param $x i32) (result i32)
            (i32.store (i32.const 0) (local.get $x))
            (i32.add (call $host_gc (local.get $x)) (i32.load (i32.const 0))))
    )"#;

    // Memoryless GC module: `$outer` calls local `$mid` (prevented from inlining via recursive
    // guard), and `$mid` performs a non-tail call to imported `$touch_and_gc`.
    // `$outer` keeps 5 distinct GC structs + 5 distinct i64 values live across `call $mid`
    // so register pressure would allocate `R13`/`R14` if `for_function` missed transitive
    // non-tail import calls!
    let nomem_wat = r#"(module
        (type $box (struct (field (mut i32)) (field (mut (ref null $box)))))
        (import "env" "touch_and_gc" (func $touch_and_gc (param i32) (result i32)))
        (global $sink (mut (ref null $box)) (ref.null $box))

        (func $mid (param $depth i32) (result i32)
            (if (result i32) (i32.gt_s (local.get $depth) (i32.const 0))
                (then
                    (i32.add
                        (call $mid (i32.sub (local.get $depth) (i32.const 1)))
                        (i32.const 1)))
                (else
                    (i32.add
                        (call $touch_and_gc (i32.const 40))
                        (i32.const 2)))))

        (func (export "run") (param $seed i32) (result i64)
            (local $s1 (ref $box))
            (local $s2 (ref $box))
            (local $s3 (ref $box))
            (local $s4 (ref $box))
            (local $s5 (ref $box))
            (local $k1 i64)
            (local $k2 i64)
            (local $k3 i64)
            (local $k4 i64)
            (local $k5 i64)
            (local $r i32)
            (local.set $s1 (struct.new $box (i32.add (local.get $seed) (i32.const 1)) (ref.null $box)))
            (local.set $s2 (struct.new $box (i32.add (local.get $seed) (i32.const 2)) (local.get $s1)))
            (local.set $s3 (struct.new $box (i32.add (local.get $seed) (i32.const 3)) (local.get $s2)))
            (local.set $s4 (struct.new $box (i32.add (local.get $seed) (i32.const 4)) (local.get $s3)))
            (local.set $s5 (struct.new $box (i32.add (local.get $seed) (i32.const 5)) (local.get $s4)))
            (local.set $k1 (i64.add (i64.extend_i32_s (local.get $seed)) (i64.const 1000)))
            (local.set $k2 (i64.add (i64.extend_i32_s (local.get $seed)) (i64.const 2000)))
            (local.set $k3 (i64.add (i64.extend_i32_s (local.get $seed)) (i64.const 3000)))
            (local.set $k4 (i64.add (i64.extend_i32_s (local.get $seed)) (i64.const 4000)))
            (local.set $k5 (i64.add (i64.extend_i32_s (local.get $seed)) (i64.const 5000)))
            (local.set $r (call $mid (i32.const 2)))
            ;; Store relocated `$s5` into a global and capture a snapshot later to mirror dd_bootstrap!
            (global.set $sink (local.get $s5))
            (i64.add
                (i64.extend_i32_s
                    (i32.add
                        (local.get $r)
                        (i32.add
                            (i32.add (struct.get $box 0 (local.get $s1)) (struct.get $box 0 (local.get $s2)))
                            (i32.add
                                (struct.get $box 0 (local.get $s3))
                                (i32.add (struct.get $box 0 (local.get $s4)) (struct.get $box 0 (local.get $s5)))))))
                (i64.add
                    (i64.add (local.get $k1) (local.get $k2))
                    (i64.add (local.get $k3) (i64.add (local.get $k4) (local.get $k5))))))
    )"#;

    let mem_mod = Module::new(&engine, parse_wat(mem_wat)).expect("compile mem_mod");
    let nomem_mod = Module::new(&engine, parse_wat(nomem_wat)).expect("compile nomem_mod");
    let mut store = Store::new(&engine, ());
    let host_gc =
        wtime_aot_host::Func::wrap(&mut store, |mut caller: Caller<'_, ()>, x: i32| -> i32 {
            use wtime_aot_host::AsContextMut as _;
            caller.as_context_mut().gc(None).unwrap();
            x + 5
        });
    let mem_inst = Instance::new(&mut store, &mem_mod, &[host_gc.into()]).expect("mem_inst");
    let touch_and_gc = mem_inst
        .get_export(&mut store, "touch_and_gc")
        .expect("touch_and_gc");
    let nomem_inst = Instance::new(&mut store, &nomem_mod, &[touch_and_gc]).expect("nomem_inst");
    let run = nomem_inst
        .get_typed_func::<i32, i64>(&mut store, "run")
        .unwrap();

    let got = run.call(&mut store, 10).unwrap();
    // touch_and_gc(40) = (40 + 5) + 40 = 85; mid(2) = 85 + 2 + 1 + 1 = 89
    // s1..s5 = 11+12+13+14+15 = 65; k1..k5 = 1010+2010+3010+4010+5010 = 15050
    assert_eq!(got, 89 + 65 + 15050);

    // Follow-up full Major GC (like `capture_snapshot`) must cleanly trace the relocated chain in `$sink`.
    let snap = store
        .capture_snapshot::<wtime_aot_host::OwnedRooted<EqRef>>(&[])
        .expect("capture_snapshot after transitive cross-module GC");
    assert!(snap.heap_bytes_len() > 0);
}

/// Regression test for Minor GC shrinking `nursery_cap` below `req_bytes` when a prior large
/// allocation had grown `nursery_cap` above `adaptive_max` and a subsequent large dynamic
/// `array.new` satisfied `can_minor` (previously caused `mprotect(PROT_NONE)` + SIGSEGV while
/// initializing the newly allocated array).
#[test]
fn minor_gc_preserves_nursery_headroom_for_large_array_alloc() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(256 * 1024);
    let engine = Engine::new(&cfg).expect("engine");

    let wat = r#"(module
        (type $u16arr (array (mut i16)))
        (global $g1 (mut (ref null $u16arr)) (ref.null $u16arr))
        (global $g2 (mut (ref null $u16arr)) (ref.null $u16arr))
        (global $g3 (mut (ref null $u16arr)) (ref.null $u16arr))

        (func (export "alloc_three_large") (param $len i32) (result i32 i32 i32)
            (local $a1 (ref $u16arr))
            (local $a2 (ref $u16arr))
            (local $a3 (ref $u16arr))
            ;; 1st large alloc (> nursery_init_cap): triggers Major GC, grows nursery_cap to ~4 MiB.
            (local.set $a1 (array.new $u16arr (i32.const 11) (local.get $len)))
            (global.set $g1 (local.get $a1))
            ;; 2nd large alloc: triggers Major GC, promotes $a1 to Old Space (growing old_cap >= 8 MiB)
            ;; while keeping nursery_cap at ~4 MiB and placing $a2 in the nursery.
            (local.set $a2 (array.new $u16arr (i32.const 22) (local.get $len)))
            (global.set $g2 (local.get $a2))
            ;; 3rd large alloc: hits `can_minor` (old_used + nursery_used <= old_cap, req <= nursery_cap).
            ;; Minor GC MUST NOT shrink nursery_cap below `req_usize` before returning Ok(()).
            (local.set $a3 (array.new $u16arr (i32.const 33) (local.get $len)))
            (global.set $g3 (local.get $a3))
            (array.get_u $u16arr (local.get $a1) (i32.sub (local.get $len) (i32.const 1)))
            (array.get_u $u16arr (local.get $a2) (i32.sub (local.get $len) (i32.const 1)))
            (array.get_u $u16arr (local.get $a3) (i32.sub (local.get $len) (i32.const 1))))
    )"#;

    let module = Module::new(&engine, parse_wat(wat)).expect("compile");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("instantiate");
    let alloc_three_large = inst
        .get_typed_func::<i32, (i32, i32, i32)>(&mut store, "alloc_three_large")
        .unwrap();
    // 2,000,000 u16 elements (~3.81 MiB): well above 1 MiB nursery_init_cap, while two live
    // arrays (~7.63 MiB) fit inside the 8 MiB Old Space grown by the 2nd allocation so the
    // 3rd allocation deterministically takes `can_minor` -> `collect_minor_gc`.
    let got = alloc_three_large.call(&mut store, 2_000_000).unwrap();
    assert_eq!(got, (11, 22, 33));
}

#[test]
fn nested_root_scopes_keep_outer_roots_and_reject_cross_engine_layouts() {
    let engine = default_engine();
    let mut store = Store::new(&engine, ());
    let ty = StructType::new(
        &engine,
        [FieldType::new(
            Mutability::Const,
            StorageType::ValType(ValType::I32),
        )],
    )
    .unwrap();
    let pre = StructRefPre::new(&store, ty);
    let mut other_store = Store::new(&engine, ());
    let shared = StructRef::new(&mut other_store, &pre, &[Val::I32(19)]).unwrap();
    assert_eq!(shared.field(&mut other_store, 0).unwrap().unwrap_i32(), 19);

    let mut foreign_store = Store::new(&default_engine(), ());
    assert!(StructRef::new(&mut foreign_store, &pre, &[Val::I32(19)]).is_err());
    let mut outer = RootScope::new(&mut store);
    let preserved = StructRef::new(&mut outer, &pre, &[Val::I32(23)]).unwrap();
    for _ in 0..3 {
        let retired = {
            let mut inner = RootScope::new(&mut outer);
            let root = StructRef::new(&mut inner, &pre, &[Val::I32(42)]).unwrap();
            for index in 0..160 {
                StructRef::new(&mut inner, &pre, &[Val::I32(index)]).unwrap();
            }
            assert_eq!(root.field(&mut inner, 0).unwrap().unwrap_i32(), 42);
            root
        };
        assert!(retired.field(&mut outer, 0).is_err());
        assert_eq!(preserved.field(&mut outer, 0).unwrap().unwrap_i32(), 23);
    }
}

#[test]
fn wide_dynamic_callbacks_keep_simd_words_and_recover_after_a_trap() {
    use wtime_aot_host::{Error, Func, FuncType};

    let engine = default_engine();
    let mut store = Store::new(&engine, ());
    let ty = FuncType::new(
        &engine,
        [const { ValType::V128 }; 9],
        [const { ValType::V128 }; 5],
    );
    let callback = Func::new(&mut store, ty, |_, args, results| {
        if matches!(args[0], Val::V128(0)) {
            return Err(Error::msg("test host trap"));
        }
        results.copy_from_slice(&args[4..]);
        Ok(())
    });
    let args = std::array::from_fn::<_, 9, _>(|i| Val::V128(((i + 1) as u128) << 72 | i as u128));
    for _ in 0..3 {
        let mut results = [Val::V128(0); 5];
        assert!(
            callback
                .call(&mut store, &[Val::V128(0); 9], &mut results)
                .is_err()
        );
        callback.call(&mut store, &args, &mut results).unwrap();
        for (i, result) in results.into_iter().enumerate() {
            let Val::V128(expected) = args[i + 4] else {
                unreachable!()
            };
            assert!(matches!(result, Val::V128(bits) if bits == expected));
        }
    }
}

#[test]
fn dynamic_array_traps_and_nullable_join_recover() {
    let mut config = Config::new();
    config.collector(Collector::Copying).wasm_gc(true);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(
        &engine,
        parse_wat(
            r#"(module
        (type $array (array i32))
        (func (export "read") (param $len i32) (param $mode i32) (result i32)
          (local $a (ref null $array))
          (if (local.get $mode)
            (then (local.set $a (array.new $array (i32.const 77) (local.get $len)))))
          (if (i32.eq (local.get $mode) (i32.const 2))
            (then (return (i32.div_s (i32.const 1) (local.get $len)))))
          (array.get $array (ref.as_non_null (local.get $a)) (i32.const 0))))"#,
        ),
    )
    .unwrap();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new().memory_size(1 << 20).build(),
    );
    store.limiter(|limits| limits);
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let read = inst
        .get_typed_func::<(i32, i32), i32>(&mut store, "read")
        .unwrap();
    for (args, trap) in [
        ((7, 0), Trap::BadSignature),
        ((0, 1), Trap::MemoryOutOfBounds),
        ((0, 2), Trap::IntegerDivisionByZero),
        ((-1, 1), Trap::AllocationTooLarge),
    ] {
        let err = read.call(&mut store, args).unwrap_err();
        assert_eq!(err.downcast_ref::<Trap>(), Some(&trap), "{args:?}: {err}");
        assert_eq!(read.call(&mut store, (7, 1)).unwrap(), 77);
    }
}

#[test]
fn dynamic_array_segment_initializers_return_the_array_base() {
    let engine = default_engine();
    let module = Module::new(&engine, parse_wat(r#"(module
        (type $bytes (array i8))
        (type $refs (array funcref))
        (type $sig (func (result i32)))
        (func $f (type $sig) (i32.const 83))
        (data $d "\01\fe\80")
        (elem $e func $f)
        (func (export "byte") (param $src i32) (result i32)
          (array.get_u $bytes
            (array.new_data $bytes $d (local.get $src) (i32.const 1)) (i32.const 0)))
        (func (export "ref") (param $n i32) (result i32)
          (call_ref $sig (ref.cast (ref $sig)
            (array.get $refs (array.new_elem $refs $e (i32.const 0) (local.get $n)) (i32.const 0))))))"#)).unwrap();
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let byte = inst.get_typed_func::<i32, i32>(&mut store, "byte").unwrap();
    let reference = inst.get_typed_func::<i32, i32>(&mut store, "ref").unwrap();
    assert_eq!(byte.call(&mut store, 1).unwrap(), 254);
    assert_eq!(reference.call(&mut store, 1).unwrap(), 83);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn outlined_fixed_allocations_keep_roots_and_unwind_on_oom() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    // Global stores separate fixed allocations into individual safepoints.
    let site = "(global.set $head (struct.new $node (local.get $n) (global.get $head)))";
    for (cold, sites) in [(false, 4), (true, 4), (false, 12)] {
        let hint = if cold {
            r#"(@custom "squid:cold" "\01\01\00")"#
        } else {
            ""
        };
        let wasm = parse_wat(&format!(
            r#"(module {hint}
            (type $node (struct (field i32) (field (ref null $node))))
            (global $head (mut (ref null $node)) (ref.null $node))
            (func (export "run") (param $n i32) (result i32)
              (local $keep (ref null $node))
              (global.set $head (struct.new $node (local.get $n) (ref.null $node)))
              (local.set $keep (global.get $head))
              {prefix}
              (loop $again
                {site}
                (local.set $n (i32.sub (local.get $n) (i32.const 1)))
                (br_if $again (local.get $n)))
              (struct.get $node 0 (local.get $keep)))
            (func (export "head") (result i32)
              (struct.get $node 0 (global.get $head))))"#,
            prefix = site.repeat(sites)
        ));
        let module = Module::new(&engine, wasm).unwrap();
        let f = module.functions().find(|f| f.index.as_u32() == 0).unwrap();
        let code = &module.text()[f.offset..f.offset + f.len];
        // A bump call targets a helper beginning with the store pointer load
        // and add r10,[r11]. The original inline slow stubs also call helpers
        // with an immediate size, but their targets start with a frame setup.
        let mut bump_entry = vec![0x4d, 0x8b, 0x9f];
        bump_entry.extend_from_slice(&wtime_aot::x64::OFF_STORE_PTR.to_le_bytes());
        bump_entry.extend_from_slice(&[0x4d, 0x03, 0x13]);
        let calls = code
            .windows(11)
            .enumerate()
            .filter(|(i, w)| {
                if w[..7] != [0x41, 0xba, 16, 0, 0, 0, 0xe8] {
                    return false;
                }
                let disp = i32::from_le_bytes(w[7..].try_into().unwrap());
                (i + 11)
                    .checked_add_signed(disp as isize)
                    .and_then(|off| code.get(off..))
                    .is_some_and(|body| body.starts_with(&bump_entry))
            })
            .count();
        let expected = if cold {
            sites + 2
        } else if sites >= 8 {
            sites + 1
        } else {
            0
        };
        assert_eq!(calls, expected, "cold={cold} prefix={sites}");
        if cold || sites >= 8 {
            let wave1_bytes = if cold { 760 } else { 1407 };
            assert!(module.text().len() < wave1_bytes * 95 / 100);
        }
        let mut store = Store::new(
            &engine,
            StoreLimitsBuilder::new().memory_size(64 * 1024).build(),
        );
        store.limiter(|l| l);
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        let head = inst.get_typed_func::<(), i32>(&mut store, "head").unwrap();
        assert_eq!(run.call(&mut store, 2500).unwrap(), 2500);
        assert!(store.gc_minor_count() > 0);
        store.gc(None).unwrap();
        assert_eq!(head.call(&mut store, ()).unwrap(), 1);
        let err = run.call(&mut store, 20000).unwrap_err();
        assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::AllocationTooLarge));
        assert_eq!(run.call(&mut store, 7).unwrap(), 7);
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn integer_spill_operands_match_wrapping_reference() {
    use std::fmt::Write as _;
    let engine = default_engine();
    const N: usize = 40;
    for wide in [false, true] {
        let ty = if wide { "i64" } else { "i32" };
        let mut wat = format!(
            r#"(module (func (export "run") (param {}) (result {ty}) (local $acc {ty})"#,
            format!("{ty} ").repeat(N)
        );
        let ops = ["add", "sub", "and", "or", "xor"];
        for i in 0..N {
            let op = ops[i % ops.len()];
            let cmp = match i % 3 {
                0 => format!("({ty}.lt_s (local.get {i}) ({ty}.const 0))"),
                1 => format!("({ty}.ge_u (local.get {i}) ({ty}.const -2147483648))"),
                _ => format!("({ty}.lt_u (local.get $acc) (local.get {i}))"),
            };
            let bit = if wide {
                format!("(i64.extend_i32_u {cmp})")
            } else {
                cmp
            };
            writeln!(wat,"(local.set $acc ({ty}.add ({ty}.rotl ({ty}.{op} (local.get $acc) (local.get {i})) ({ty}.const 7)) {bit}))").unwrap();
        }
        wat.push_str("(local.get $acc)))");
        let module = Module::new(&engine, parse_wat(&wat)).unwrap();
        let text = module.text();
        let wave1_bytes = if wide { 1635 } else { 1618 };
        assert!(text.len() + 32 < wave1_bytes);
        // ModR/M with mod=01 (disp8) and r/m=100 (SIB); SIB 0x24 is [rsp].
        for opcode in [0x03, 0x2b, 0x23, 0x0b, 0x33, 0x3b] {
            assert!(
                text.windows(3)
                    .any(|w| w[0] == opcode && w[1] & 0xc7 == 0x44 && w[2] == 0x24),
                "{ty} opcode {opcode:x}"
            );
        }
        for opcode in [0x81, 0x83] {
            assert!(
                text.windows(3).any(|w| w == [opcode, 0x7c, 0x24]),
                "{ty} cmp immediate {opcode:x}"
            );
        }
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_func(&mut store, "run").unwrap();
        let values = [
            0,
            1,
            -1,
            i64::MIN,
            i64::MAX,
            i64::from(i32::MIN),
            0x8000_0000,
            i64::from(i32::MAX),
            -19,
        ];
        for start in 0..values.len() {
            let mut args = Vec::new();
            let mut acc = 0u64;
            let mask = if wide { u64::MAX } else { u64::from(u32::MAX) };
            for i in 0..N {
                let v = values[(start + i) % values.len()];
                args.push(if wide {
                    Val::I64(v)
                } else {
                    Val::I32(v as i32)
                });
                let x = v as u64 & mask;
                let bit = match i % 3 {
                    0 => {
                        if wide {
                            v < 0
                        } else {
                            (v as i32) < 0
                        }
                    }
                    1 => x >= (i32::MIN as u64 & mask),
                    _ => acc < x,
                };
                acc = match i % 5 {
                    0 => acc.wrapping_add(x),
                    1 => acc.wrapping_sub(x),
                    2 => acc & x,
                    3 => acc | x,
                    _ => acc ^ x,
                };
                acc = if wide {
                    acc.rotate_left(7)
                } else {
                    u64::from((acc as u32).rotate_left(7))
                };
                acc = acc.wrapping_add(u64::from(bit)) & mask;
            }
            let mut result = [if wide { Val::I64(0) } else { Val::I32(0) }];
            run.call(&mut store, &args, &mut result).unwrap();
            let actual = if wide {
                result[0].unwrap_i64() as u64
            } else {
                u64::from(result[0].unwrap_i32() as u32)
            };
            assert_eq!(actual, acc);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn outlined_constant_arrays_collect_at_non_loop_sites() {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg).unwrap();
    // Different request sizes can share a root map. The initial filled array
    // stays live while subsequent zero-filled arrays exhaust the nursery.
    let pair = r#"(global.set $sink (array.new_default $bytes (i32.const 4095)))
                  (global.set $sink (array.new $bytes (local.get $byte) (i32.const 8191)))"#;
    let wasm = parse_wat(&format!(
        r#"(module (@custom "squid:cold" "\01\01\01")
        (type $bytes (array (mut i8)))
        (global $sink (mut (ref null $bytes)) (ref.null $bytes))
        (func (export "fill") (param $byte i32) (result i32)
            (local $keep (ref null $bytes))
            (local.set $keep (array.new $bytes (local.get $byte) (i32.const 19)))
            {}
            (i32.add (array.get_u $bytes (local.get $keep) (i32.const 18))
                     (array.get_u $bytes (global.get $sink) (i32.const 8190))))
        (func (export "oom")
            (global.set $sink (array.new_default $bytes (i32.const 65528)))))"#,
        pair.repeat(5)
    ));
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(
        &engine,
        StoreLimitsBuilder::new().memory_size(64 * 1024).build(),
    );
    store.limiter(|l| l);
    let inst = Instance::new(&mut store, &module, &[]).unwrap();
    let fill = inst.get_typed_func::<i32, i32>(&mut store, "fill").unwrap();
    let oom = inst.get_typed_func::<(), ()>(&mut store, "oom").unwrap();
    assert_eq!(fill.call(&mut store, 0x9d).unwrap(), 314);
    assert!(store.gc_minor_count() > 0);
    store.gc(None).unwrap();
    assert_eq!(
        oom.call(&mut store, ()).unwrap_err().downcast_ref::<Trap>(),
        Some(&Trap::AllocationTooLarge)
    );
    assert_eq!(fill.call(&mut store, 0x83).unwrap(), 262);
}

#[test]
fn custom_descriptors_gc_relocation_snapshot_and_feature_gate() {
    fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        let mut n = payload.len() as u32;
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
        out.extend_from_slice(payload);
        out
    }

    // Rec group:
    //   type 0 = (sub (descriptor 1) (struct (field (mut i32))))
    //   type 1 = (sub (describes 0) (struct (field i64)))
    // Standalone func types:
    //   type 2 = (func (param i32 i64) (result i64))
    //   type 3 = (func (param i64) (result i64))
    //   type 4 = (func (result (ref null 0)))
    let mut type_sec_body = vec![4];
    type_sec_body.extend_from_slice(&[
        0x4e, 2, // rec group of 2 types
        0x50, 0, 0x4d, 1, 0x5f, 1, 0x7f, 1, // type 0: described struct (mut i32)
        0x50, 0, 0x4c, 0, 0x5f, 1, 0x7e, 0, // type 1: descriptor struct (i64)
        0x60, 2, 0x7f, 0x7e, 1, 0x7e, // type 2: (i32, i64) -> i64
        0x60, 1, 0x7e, 1, 0x7e, // type 3: (i64) -> i64
        0x60, 0, 1, 0x63, 0, // type 4: () -> (ref null 0)
    ]);

    let func_sec_body = vec![3, 2, 3, 4];

    // Global 0: (mut (ref null 0)) = ref.null 0
    // Global 1: (mut (ref null (exact 1))) = ref.null (exact 1)
    let global_sec_body = vec![
        2, // count
        0x63, 0, 1, 0xd0, 0, 0x0b, // global 0: (mut (ref null 0))
        0x63, 0x62, 1, 1, 0xd0, 0x62, 1, 0x0b, // global 1: (mut (ref null (exact 1)))
    ];

    let mut export_sec_body = vec![3];
    for (name, idx) in [("make", 0u8), ("check_cast", 1), ("get_obj", 2)] {
        export_sec_body.push(name.len() as u8);
        export_sec_body.extend_from_slice(name.as_bytes());
        export_sec_body.push(0x00);
        export_sec_body.push(idx);
    }

    // func 0 ("make"): allocate descriptor + described struct, save both in globals, return f0 + desc.f0
    let body0: Vec<u8> = vec![
        0, // 0 local groups
        // global.set 1 (struct.new 1 (local.get 1))
        0x20, 1, 0xfb, 0x00, 1, 0x24, 1,
        // global.set 0 (struct.new_desc 0 (local.get 0) (ref.as_non_null (global.get 1)))
        0x20, 0, 0x23, 1, 0xd4, 0xfb, 0x20, 0, 0x24, 0,
        // i64.add (i64.extend_i32_s (struct.get 0 0 (global.get 0)))
        //         (struct.get 1 0 (ref.get_desc 0 (global.get 0)))
        0x23, 0, 0xfb, 0x02, 0, 0, 0xac, 0x23, 0, 0xfb, 0x22, 0, 0xfb, 0x02, 1, 0, 0x7c, 0x0b,
    ];
    // func 1 ("check_cast"): if param == 0 cast global0 against global1 (succeeds), else against a
    // fresh descriptor (must trap with CastFailure!).
    let body1: Vec<u8> = vec![
        0, // 0 local groups
        0x20, 0, 0x50, // i64.eqz (param 0)
        0x04, 0x7e, // if (result i64)
        0x23, 0, 0x23, 1, 0xd4, 0xfb, 0x23, 0, // ref.cast_desc_eq 0
        0xfb, 0x22, 0, // ref.get_desc 0
        0xfb, 0x02, 1, 0,    // struct.get 1 0
        0x05, // else
        0x23, 0, 0x20, 0, 0xfb, 0x00, 1, 0xfb, 0x23, 0, // ref.cast_desc_eq against fresh desc
        0xfb, 0x22, 0, 0xfb, 0x02, 1, 0, 0x0b, 0x0b,
    ];
    // func 2 ("get_obj"): return global.get 0
    let body2: Vec<u8> = vec![0, 0x23, 0, 0x0b];

    let mut code_sec_body = vec![3];
    for b in [&body0, &body1, &body2] {
        code_sec_body.push(b.len() as u8);
        code_sec_body.extend_from_slice(b);
    }

    let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    wasm.extend_from_slice(&sec(1, &type_sec_body));
    wasm.extend_from_slice(&sec(3, &func_sec_body));
    wasm.extend_from_slice(&sec(6, &global_sec_body));
    wasm.extend_from_slice(&sec(7, &export_sec_body));
    wasm.extend_from_slice(&sec(10, &code_sec_body));

    // 1. Feature gate: `wasm_custom_descriptors(false)` must reject validation and change compat hash.
    let mut cfg_off = Config::new();
    cfg_off.wasm_custom_descriptors(false);
    let engine_off = Engine::new(&cfg_off).unwrap();
    assert!(!engine_off.get_wasm_features().custom_descriptors());
    assert!(Module::validate(&engine_off, &wasm).is_err());

    let mut cfg_on = Config::new();
    cfg_on
        .collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_custom_descriptors(true)
        .gc_heap_initial_size(64 * 1024);
    let engine = Engine::new(&cfg_on).unwrap();
    assert!(engine.get_wasm_features().custom_descriptors());
    assert_ne!(
        engine.precompile_compatibility_hash(),
        engine_off.precompile_compatibility_hash()
    );

    // 2. Compile, instantiate, exercise GC relocation (minor + major), ref.get_desc, ref.cast_desc_eq.
    let module = Module::new(&engine, &wasm).expect("compile custom_descriptors");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("instantiate");
    let make = inst
        .get_typed_func::<(i32, i64), i64>(&mut store, "make")
        .unwrap();
    let check_cast = inst
        .get_typed_func::<i64, i64>(&mut store, "check_cast")
        .unwrap();
    let get_obj = inst.get_func(&mut store, "get_obj").unwrap();

    assert_eq!(make.call(&mut store, (42, 1_000_000)).unwrap(), 1_000_042);

    // Force multiple Major GCs so both the described struct and its descriptor relocate across spaces!
    store.gc(None).unwrap();
    store.gc(None).unwrap();
    assert_eq!(check_cast.call(&mut store, 0).unwrap(), 1_000_000);
    // Casting against a distinct descriptor instance traps (ABI 8 maps cast traps to TRAP_INDIRECT_CALL -> BadSignature).
    let err = check_cast.call(&mut store, 999).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::BadSignature));

    // 3. Host StructRef inspection must expose true user field 0 (42), NOT the hidden +8 descriptor,
    //    and StructRef::new must fail closed on a described struct type.
    let mut results = [Val::I32(0)];
    get_obj.call(&mut store, &[], &mut results).unwrap();
    let Val::AnyRef(Some(any)) = results[0] else {
        panic!("expected non-null AnyRef from get_obj");
    };
    let sref = any.as_struct(&store).unwrap().expect("StructRef");
    assert_eq!(sref.field(&mut store, 0).unwrap().unwrap_i32(), 42);
    assert!(sref.field(&mut store, 1).is_err());
    let sty = sref.ty(&store).unwrap();
    assert_eq!(sty.fields().len(), 1);
    let pre = StructRefPre::new(&store, sty);
    assert!(StructRef::new(&mut store, &pre, &[Val::I32(7)]).is_err());

    // 4. StoreSnapshot capture + verification + warm restore must preserve + relocate the descriptor!
    let snap = store
        .capture_snapshot::<wtime_aot_host::OwnedRooted<EqRef>>(&[])
        .expect("capture snapshot with described struct");
    let mut dst = Store::new(&engine, ());
    let dst_inst = Instance::new(&mut dst, &module, &[]).unwrap();
    let dst_check = dst_inst
        .get_typed_func::<i64, i64>(&mut dst, "check_cast")
        .unwrap();
    dst.restore_snapshot(&snap)
        .expect("restore snapshot with described struct");
    dst.gc(None).unwrap();
    assert_eq!(dst_check.call(&mut dst, 0).unwrap(), 1_000_000);
    assert_eq!(
        dst_check
            .call(&mut dst, 1234)
            .unwrap_err()
            .downcast_ref::<Trap>(),
        Some(&Trap::BadSignature)
    );

    // 5. Cross-module type canonicalization: an undescribed struct whose explicit field 0 is
    //    `(ref (exact $d2))` MUST NOT alias a described struct with `(descriptor $d)`!
    let mut plain_type_sec = vec![2];
    plain_type_sec.extend_from_slice(&[
        0x4e, 2, // rec group of 2 types
        0x50, 0, 0x5f, 2, 0x64, 0x62, 1, 0, 0x7f,
        1, // type 0: plain struct ((ref (exact 1)), (mut i32))
        0x50, 0, 0x5f, 1, 0x7e, 0, // type 1: plain struct (i64)
        0x60, 0, 1, 0x63, 0, // type 2: () -> (ref null 0)
    ]);
    let plain_func_sec = vec![1, 2];
    let mut plain_export_sec = vec![1];
    plain_export_sec.push(5);
    plain_export_sec.extend_from_slice(b"plain");
    plain_export_sec.extend_from_slice(&[0x00, 0]);
    let plain_body = vec![0, 0xd0, 0, 0x0b];
    let mut plain_code_sec = vec![1, plain_body.len() as u8];
    plain_code_sec.extend_from_slice(&plain_body);
    let mut plain_wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    plain_wasm.extend_from_slice(&sec(1, &plain_type_sec));
    plain_wasm.extend_from_slice(&sec(3, &plain_func_sec));
    plain_wasm.extend_from_slice(&sec(7, &plain_export_sec));
    plain_wasm.extend_from_slice(&sec(10, &plain_code_sec));
    let plain_mod = Module::new(&engine, &plain_wasm).expect("compile plain struct module");
    let described_export_ty = module.get_export("get_obj").unwrap();
    let plain_export_ty = plain_mod.get_export("plain").unwrap();
    assert_ne!(
        format!("{described_export_ty:?}"),
        format!("{plain_export_ty:?}"),
        "described struct must not canonically alias an undescribed struct with matching field 0"
    );
}

#[test]
fn config_pgo_profile_and_cross_module_inlines_native() {
    use std::collections::BTreeMap;

    // 1. WTPGO2 polymorphic 2-target IC + edge weights passed through `Config::pgo_profile`.
    let pgo_wasm = parse_wat(
        r#"(module
            (type $bin (func (param i32) (result i32)))
            (table 4 funcref)
            (elem (i32.const 0) $add1 $mul3 $sub7 $xor5)
            (func $add1 (type $bin) (i32.add (local.get 0) (i32.const 1)))
            (func $mul3 (type $bin) (i32.mul (local.get 0) (i32.const 3)))
            (func $sub7 (type $bin) (i32.sub (local.get 0) (i32.const 7)))
            (func $xor5 (type $bin) (i32.xor (local.get 0) (i32.const 5)))
            (func (export "dispatch") (param $idx i32) (param $x i32) (result i32)
                (call_indirect (type $bin) (local.get 1) (local.get 0)))
        )"#,
    );
    let ci_sites = vec![CiSiteProfile::polymorphic(1000, &[(0, 600), (1, 400)])];
    let mut edges = BTreeMap::new();
    edges.insert((4u32, 0u32, 1u32), 1000u64);
    let profile = Arc::new(
        PgoProfile::from_v2(
            pgo_module_hash_lo(&pgo_wasm),
            vec![600, 400, 1, 1, 1000],
            ci_sites,
            edges,
        )
        .expect("valid WTPGO2 profile"),
    );
    let mut pgo_cfg = Config::new();
    pgo_cfg.pgo_profile(Some(profile));
    let pgo_engine = Engine::new(&pgo_cfg).unwrap();
    let pgo_mod = Module::new(&pgo_engine, &pgo_wasm).expect("compile with WTPGO2 profile");
    let mut pgo_store = Store::new(&pgo_engine, ());
    let pgo_inst = Instance::new(&mut pgo_store, &pgo_mod, &[]).unwrap();
    let dispatch = pgo_inst
        .get_typed_func::<(i32, i32), i32>(&mut pgo_store, "dispatch")
        .unwrap();
    assert_eq!(dispatch.call(&mut pgo_store, (0, 10)).unwrap(), 11);
    assert_eq!(dispatch.call(&mut pgo_store, (1, 10)).unwrap(), 30);
    assert_eq!(dispatch.call(&mut pgo_store, (2, 10)).unwrap(), 3);
    assert_eq!(dispatch.call(&mut pgo_store, (3, 10)).unwrap(), 15);

    // 2. Opt-in cross-module pure leaf inlining via `Config::cross_module_inlines`.
    let callee_wasm = parse_wat(
        r#"(module
            (func (export "mix") (param i32 i32) (result i32)
                (i32.xor (i32.mul (local.get 0) (i32.const 31)) (local.get 1)))
        )"#,
    );
    let caller_wasm = parse_wat(
        r#"(module
            (import "math" "mix" (func $mix (param i32 i32) (result i32)))
            (func (export "eval") (param i32 i32) (result i32)
                (i32.add (call $mix (local.get 0) (local.get 1)) (i32.const 9)))
        )"#,
    );
    let mut cm_cfg = Config::new();
    cm_cfg.cross_module_inlines(vec![CrossModuleInline::new(0, callee_wasm, 0)]);
    let cm_engine = Engine::new(&cm_cfg).unwrap();
    let cm_mod = Module::new(&cm_engine, &caller_wasm).expect("compile with cross_module_inlines");
    let mut cm_store = Store::new(&cm_engine, ());
    let mut linker = Linker::new(&cm_engine);
    linker
        .func_wrap("math", "mix", |a: i32, b: i32| a.wrapping_mul(31) ^ b)
        .unwrap();
    let cm_inst = linker.instantiate(&mut cm_store, &cm_mod).unwrap();
    let eval = cm_inst
        .get_typed_func::<(i32, i32), i32>(&mut cm_store, "eval")
        .unwrap();
    assert_eq!(
        eval.call(&mut cm_store, (7, 13)).unwrap(),
        ((7 * 31) ^ 13) + 9
    );
}

#[test]
fn exact_defined_enforced_in_host_global_table_and_imports() {
    use wtime_aot_host::{Global, Table};

    fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        let mut n = payload.len();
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
        out.extend_from_slice(payload);
        out
    }

    // Type section:
    //   type 0 ($base): (sub (struct (field i32)))
    //   type 1 ($sub):  (sub final 0 (struct (field i32) (field i64)))
    //   type 2:         (func (param i32) (result (ref 0)))
    //   type 3:         (func (param i32 i64) (result (ref 1)))
    let mut type_sec = vec![3];
    type_sec.extend_from_slice(&[
        0x4e, 2, // rec group of 2 types ($base, $sub)
        0x50, 0, 0x5f, 1, 0x7f, 0, // type 0: (sub (struct (field i32)))
        0x4f, 1, 0, 0x5f, 2, 0x7f, 0, 0x7e,
        0, // type 1: (sub final 0 (struct (field i32) (field i64)))
        0x60, 1, 0x7f, 1, 0x64, 0, // type 2: (i32) -> (ref 0)
        0x60, 2, 0x7f, 0x7e, 1, 0x64, 1, // type 3: (i32, i64) -> (ref 1)
    ]);

    let func_sec = vec![2, 2, 3];

    // Tables:
    //   table 0: (table 1 4 (ref null (exact 0)))
    //   table 1: (table 1 4 (ref null 0))
    let table_sec = vec![
        2, // count
        0x63, 0x62, 0, 0x01, 1, 4, // table 0: (ref null (exact $base))
        0x63, 0, 0x01, 1, 4, // table 1: (ref null $base)
    ];

    // Globals:
    //   global 0: (global (mut (ref null (exact 0))) (ref.null (exact 0)))
    //   global 1: (global (mut (ref null 0)) (ref.null 0))
    let global_sec = vec![
        2, // count
        0x63, 0x62, 0, 1, 0xd0, 0x62, 0, 0x0b, // global 0: exact
        0x63, 0, 1, 0xd0, 0, 0x0b, // global 1: inexact
    ];

    let mut export_sec = vec![6];
    for (name, kind, idx) in [
        ("make_base", 0x00u8, 0u8),
        ("make_sub", 0x00, 1),
        ("t_exact", 0x01, 0),
        ("t_inexact", 0x01, 1),
        ("g_exact", 0x03, 0),
        ("g_inexact", 0x03, 1),
    ] {
        export_sec.push(name.len() as u8);
        export_sec.extend_from_slice(name.as_bytes());
        export_sec.push(kind);
        export_sec.push(idx);
    }

    let body_base = vec![0, 0x20, 0, 0xfb, 0x00, 0, 0x0b];
    let body_sub = vec![0, 0x20, 0, 0x20, 1, 0xfb, 0x00, 1, 0x0b];
    let mut code_sec = vec![2];
    for body in [&body_base, &body_sub] {
        code_sec.push(body.len() as u8);
        code_sec.extend_from_slice(body);
    }

    let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    wasm.extend_from_slice(&sec(1, &type_sec));
    wasm.extend_from_slice(&sec(3, &func_sec));
    wasm.extend_from_slice(&sec(4, &table_sec));
    wasm.extend_from_slice(&sec(6, &global_sec));
    wasm.extend_from_slice(&sec(7, &export_sec));
    wasm.extend_from_slice(&sec(10, &code_sec));

    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_custom_descriptors(true);
    let engine = Engine::new(&cfg).expect("engine");
    let module = Module::new(&engine, &wasm).expect("compile exact global/table module");
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[]).expect("instantiate");

    let g_exact = inst
        .get_export(&mut store, "g_exact")
        .unwrap()
        .into_global()
        .unwrap();
    let g_inexact = inst
        .get_export(&mut store, "g_inexact")
        .unwrap()
        .into_global()
        .unwrap();
    let t_exact = inst
        .get_export(&mut store, "t_exact")
        .unwrap()
        .into_table()
        .unwrap();
    let t_inexact = inst
        .get_export(&mut store, "t_inexact")
        .unwrap()
        .into_table()
        .unwrap();

    assert!(g_exact.ty(&store).content().unwrap_ref().is_exact());
    assert!(!g_inexact.ty(&store).content().unwrap_ref().is_exact());
    assert!(t_exact.ty(&store).element().is_exact());
    assert!(!t_inexact.ty(&store).element().is_exact());

    let make_base = inst.get_func(&mut store, "make_base").unwrap();
    let make_sub = inst.get_func(&mut store, "make_sub").unwrap();

    let mut base_out = [Val::I32(0)];
    make_base
        .call(&mut store, &[Val::I32(11)], &mut base_out)
        .expect("construct $base");
    let base_val = base_out[0];

    let mut sub_out = [Val::I32(0)];
    make_sub
        .call(&mut store, &[Val::I32(22), Val::I64(33)], &mut sub_out)
        .expect("construct $sub");
    let sub_val = sub_out[0];

    // Exact global and table MUST accept `$base` (and null), and MUST reject proper subtype `$sub`.
    g_exact
        .set(&mut store, base_val)
        .expect("Global::set exact accepts $base");
    assert!(
        g_exact.set(&mut store, sub_val).is_err(),
        "Global::set on (ref null (exact $base)) must reject subtype $sub"
    );
    g_exact
        .set(&mut store, Val::AnyRef(None))
        .expect("Global::set exact accepts null");

    t_exact
        .set(&mut store, 0, base_val)
        .expect("Table::set exact accepts $base");
    assert!(
        t_exact.set(&mut store, 0, sub_val).is_err(),
        "Table::set on (ref null (exact $base)) must reject subtype $sub"
    );
    assert!(
        t_exact.grow(&mut store, 1, sub_val).is_err(),
        "Table::grow on (ref null (exact $base)) must reject subtype $sub"
    );
    assert_eq!(
        t_exact
            .grow(&mut store, 1, base_val)
            .expect("Table::grow exact accepts $base"),
        1
    );
    t_exact
        .set(&mut store, 0, Val::AnyRef(None))
        .expect("Table::set exact accepts null");

    // Standalone host Global::new / Table::new with exact types enforce exactness too.
    let g_exact_ty = g_exact.ty(&store);
    let t_exact_ty = t_exact.ty(&store);
    assert!(Global::new(&mut store, g_exact_ty.clone(), sub_val).is_err());
    Global::new(&mut store, g_exact_ty, base_val).expect("Global::new exact accepts $base");
    assert!(Table::new(&mut store, t_exact_ty.clone(), sub_val).is_err());
    Table::new(&mut store, t_exact_ty, base_val).expect("Table::new exact accepts $base");

    // Inexact global and table still accept proper subtype `$sub <: $base`.
    g_inexact
        .set(&mut store, sub_val)
        .expect("inexact Global::set accepts subtype $sub");
    t_inexact
        .set(&mut store, 0, sub_val)
        .expect("inexact Table::set accepts subtype $sub");

    // Linker import checks must reject inexact global/table for exact mutable imports.
    let mut imp_type_sec = vec![1];
    imp_type_sec.extend_from_slice(&[
        0x4e, 2, // identical rec group ($base, $sub)
        0x50, 0, 0x5f, 1, 0x7f, 0, 0x4f, 1, 0, 0x5f, 2, 0x7f, 0, 0x7e, 0,
    ]);
    let mut imp_sec = vec![2];
    // import "env" "g" (global (mut (ref null (exact 0))))
    imp_sec.extend_from_slice(&[3, b'e', b'n', b'v', 1, b'g', 0x03, 0x63, 0x62, 0, 1]);
    // import "env" "t" (table 1 4 (ref null (exact 0)))
    imp_sec.extend_from_slice(&[
        3, b'e', b'n', b'v', 1, b't', 0x01, 0x63, 0x62, 0, 0x01, 1, 4,
    ]);
    let mut imp_wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    imp_wasm.extend_from_slice(&sec(1, &imp_type_sec));
    imp_wasm.extend_from_slice(&sec(2, &imp_sec));
    let imp_mod = Module::new(&engine, &imp_wasm).expect("compile exact importer");

    let mut ok_linker = Linker::new(&engine);
    ok_linker.define(&store, "env", "g", g_exact).unwrap();
    ok_linker.define(&store, "env", "t", t_exact).unwrap();
    ok_linker
        .instantiate(&mut store, &imp_mod)
        .expect("exact imports satisfy exact module requirements");

    let mut bad_global_linker = Linker::new(&engine);
    bad_global_linker
        .define(&store, "env", "g", g_inexact)
        .unwrap();
    bad_global_linker
        .define(&store, "env", "t", t_exact)
        .unwrap();
    assert!(
        bad_global_linker.instantiate(&mut store, &imp_mod).is_err(),
        "inexact global must not satisfy exact mutable global import"
    );

    let mut bad_table_linker = Linker::new(&engine);
    bad_table_linker
        .define(&store, "env", "g", g_exact)
        .unwrap();
    bad_table_linker
        .define(&store, "env", "t", t_inexact)
        .unwrap();
    assert!(
        bad_table_linker.instantiate(&mut store, &imp_mod).is_err(),
        "inexact table must not satisfy exact table import"
    );
}

#[test]
fn serialized_module_compatibility_tracks_cross_module_inlines() {
    let leaf_one_wasm = parse_wat(
        r#"(module
            (func (export "val") (result i32) (i32.const 1))
        )"#,
    );
    let leaf_two_wasm = parse_wat(
        r#"(module
            (func (export "val") (result i32) (i32.const 2))
        )"#,
    );
    let caller_wasm = parse_wat(
        r#"(module
            (import "leaf" "val" (func $val (result i32)))
            (func (export "run") (result i32) (call $val))
        )"#,
    );

    let engine_default = Engine::default();

    let mut cfg_one = Config::new();
    cfg_one.cross_module_inlines(vec![CrossModuleInline::new(0, leaf_one_wasm.clone(), 0)]);
    let engine_one = Engine::new(&cfg_one).unwrap();

    let mut cfg_one_match = Config::new();
    cfg_one_match.cross_module_inlines(vec![CrossModuleInline::new(0, leaf_one_wasm, 0)]);
    let engine_one_match = Engine::new(&cfg_one_match).unwrap();

    let mut cfg_two = Config::new();
    cfg_two.cross_module_inlines(vec![CrossModuleInline::new(0, leaf_two_wasm, 0)]);
    let engine_two = Engine::new(&cfg_two).unwrap();

    assert_ne!(
        engine_one.precompile_compatibility_hash(),
        engine_default.precompile_compatibility_hash()
    );
    assert_ne!(
        engine_one.precompile_compatibility_hash(),
        engine_two.precompile_compatibility_hash()
    );
    assert_eq!(
        engine_one.precompile_compatibility_hash(),
        engine_one_match.precompile_compatibility_hash()
    );

    let artifact = engine_one
        .precompile_module(&caller_wasm)
        .expect("precompile caller with leaf=1 inline");

    assert!(
        unsafe { Module::deserialize(&engine_default, &artifact) }.is_err(),
        "default Engine (no inlines) must reject artifact precompiled with cross_module_inlines"
    );
    assert!(
        unsafe { Module::deserialize(&engine_two, &artifact) }.is_err(),
        "Engine with different cross_module_inlines (leaf=2) must reject leaf=1 artifact"
    );

    let deser = unsafe { Module::deserialize(&engine_one_match, &artifact) }
        .expect("matching Engine must accept leaf=1 artifact");
    let mut store = Store::new(&engine_one_match, ());
    let mut linker = Linker::new(&engine_one_match);
    linker.func_wrap("leaf", "val", || 1i32).unwrap();
    let inst = linker.instantiate(&mut store, &deser).unwrap();
    let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
    assert_eq!(run.call(&mut store, ()).unwrap(), 1);
}

#[test]
fn loop_list_scheduler_preserves_call_result_raw_dependencies() {
    let wat = r#"
        (module
            (import "env" "base" (func $base (result i64)))
            (import "env" "priv" (memory 1))
            (import "env" "shared" (memory 1 16 shared))
            (func (export "sum_shared") (param $off i64) (param $len i64) (result i32)
                (local $i i64)
                (local $acc i32)
                (local $pos i64)
                (block $done
                    (loop $next
                        (br_if $done (i64.ge_u (local.get $i) (local.get $len)))
                        (local.set $pos (i64.add (local.get $off) (local.get $i)))
                        (local.set $acc
                            (i32.add
                                (local.get $acc)
                                (i32.load8_u 1
                                    (i32.wrap_i64
                                        (i64.add (call $base) (local.get $pos))))))
                        (local.set $i (i64.add (local.get $i) (i64.const 1)))
                        (br $next)))
                (local.get $acc)))
    "#;
    let wasm = wat::parse_str(wat).unwrap();

    #[cfg(target_arch = "x86_64")]
    {
        let so = wtime_aot::x64::compile_wasm_to_x64_so(
            &wasm,
            &wtime_aot::x64::X64CompileOptions {
                target: wtime_aot::x64::module::X64Target::StoreCdylib,
                opt: true,
                optimize_for_size: false,
                verify: true,
                ..Default::default()
            },
        )
        .expect("loop list scheduler must preserve Call rets RAW edges");
        assert!(!so.is_empty());
    }

    let mut cfg = Config::new();
    cfg.opt_level(wtime_aot_host::OptLevel::Speed)
        .wasm_multi_memory(true)
        .wasm_threads(true);
    let engine = Engine::new(&cfg).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let priv_mem = Memory::new(&mut store, MemoryType::new(1, None)).unwrap();
    let shared_mem = SharedMemory::new(&engine, MemoryType::shared(1, 16)).unwrap();
    for i in 0..8usize {
        unsafe {
            std::sync::atomic::AtomicU8::from_ptr(shared_mem.data_ptr().add(8 + i))
                .store((i as u8) + 10, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let mut linker = Linker::new(&engine);
    linker.func_wrap("env", "base", || 8i64).unwrap();
    linker.define(&store, "env", "priv", priv_mem).unwrap();
    linker.define(&store, "env", "shared", shared_mem).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let sum_shared = inst
        .get_typed_func::<(i64, i64), i32>(&mut store, "sum_shared")
        .unwrap();
    // Bytes at [8+2 .. 8+8) are 12, 13, 14, 15, 16, 17 => sum = 87.
    assert_eq!(sum_shared.call(&mut store, (2, 6)).unwrap(), 87);
}

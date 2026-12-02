//! End-to-end `wtime-aot-host` incremental cache parity tests for native AArch64 `StoreCdylib`.

#![cfg(target_arch = "aarch64")]

use wtime_aot_host::{
    Cache, CacheConfig, Collector, Config, Engine, Linker, Module, OptLevel, Store,
    StoreContextRestore,
};

fn parse_wat(src: &str) -> Vec<u8> {
    wat::parse_str(src).expect("valid WAT test module")
}

#[test]
fn aarch64_host_store_cdylib_incremental_cache_bit_exact_speed_size_and_gc() {
    let dir = std::env::temp_dir().join(format!("wtime_a64_host_inc_test_{}", std::process::id()));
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
    let inc_dir = dir.join("a64-inc");

    for opt_level in [OptLevel::Speed, OptLevel::SpeedAndSize] {
        let mut cold_cfg = Config::new();
        cold_cfg.cranelift_opt_level(opt_level);
        let cold_engine = Engine::new(&cold_cfg).unwrap();

        let mut ccfg = CacheConfig::new();
        ccfg.with_directory(&dir);
        let mut inc_cfg = Config::new();
        inc_cfg
            .cranelift_opt_level(opt_level)
            .cache(Some(Cache::new(ccfg).unwrap()));
        let inc_engine = Engine::new(&inc_cfg).unwrap();

        for policy in [StoreContextRestore::Inline, StoreContextRestore::Shared] {
            let cold_v2 =
                Module::new_with_store_context_restore(&cold_engine, &wasm_v2, policy).unwrap();
            let cold_v2_bytes = cold_v2.serialize().unwrap();

            let inc_v1 =
                Module::new_with_store_context_restore(&inc_engine, &wasm_v1, policy).unwrap();
            assert!(
                inc_dir.is_dir(),
                "expected a64-inc directory to be populated on cold StoreCdylib compile"
            );
            let has_bin = std::fs::read_dir(&inc_dir)
                .unwrap()
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("bin"));
            let has_vidx = std::fs::read_dir(&inc_dir)
                .unwrap()
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("vidx"));
            assert!(has_bin, "expected .bin cache file in a64-inc");
            assert!(has_vidx, "expected .vidx file in a64-inc");

            let inc_v2 =
                Module::new_with_store_context_restore(&inc_engine, &wasm_v2, policy).unwrap();
            let inc_v2_bytes = inc_v2.serialize().unwrap();
            assert_eq!(
                inc_v2_bytes, cold_v2_bytes,
                "AArch64 incremental StoreCdylib image must match cold compile bit-for-bit ({opt_level:?}, {policy:?})"
            );
            let has_delta = std::fs::read_dir(&inc_dir)
                .unwrap()
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("delta"));
            assert!(
                has_delta,
                "expected compact .delta sidecar on 1-fn edit in a64-inc"
            );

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
            assert_eq!(eval(&inc_v1), 142);
            assert_eq!(eval(&inc_v2), 177);
        }
    }

    // WasmGC module with live refs across safepoints.
    let make_gc_wat = |k: i32| {
        parse_wat(&format!(
            r#"
            (module
              (type $node (struct (field i32) (field (ref null $node))))
              (func $keep0 (param $x i32) (result i32)
                (local $n (ref null $node))
                (local.set $n (struct.new $node (local.get $x) (ref.null $node)))
                (local.set $n (struct.new $node (i32.add (local.get $x) (i32.const 1)) (local.get $n)))
                (struct.get $node 0 (local.get $n))
              )
              (func $edit1 (param $x i32) (result i32)
                (local $n (ref null $node))
                (local.set $n (struct.new $node (i32.add (local.get $x) (i32.const {k})) (ref.null $node)))
                (local.set $n (struct.new $node (i32.add (local.get $x) (i32.const 2)) (local.get $n)))
                (i32.add
                  (call $keep0 (local.get $x))
                  (i32.add
                    (struct.get $node 0 (local.get $n))
                    (struct.get $node 0 (struct.get $node 1 (local.get $n)))))
              )
              (func (export "run") (param $x i32) (result i32)
                (call $edit1 (local.get $x))
              )
            )
            "#
        ))
    };
    let gc_v1 = make_gc_wat(10);
    let gc_v2 = make_gc_wat(25);
    let mut gc_cold_cfg = Config::new();
    gc_cold_cfg
        .collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_reference_types(true);
    let gc_cold_engine = Engine::new(&gc_cold_cfg).unwrap();
    let mut ccfg = CacheConfig::new();
    ccfg.with_directory(&dir);
    let mut gc_inc_cfg = Config::new();
    gc_inc_cfg
        .collector(Collector::Copying)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_reference_types(true)
        .cache(Some(Cache::new(ccfg).unwrap()));
    let gc_inc_engine = Engine::new(&gc_inc_cfg).unwrap();

    let cold_gc_v2 = Module::new(&gc_cold_engine, &gc_v2)
        .unwrap()
        .serialize()
        .unwrap();
    let inc_gc_v1 = Module::new(&gc_inc_engine, &gc_v1).unwrap();
    let inc_gc_v2 = Module::new(&gc_inc_engine, &gc_v2).unwrap();
    assert_eq!(inc_gc_v2.serialize().unwrap(), cold_gc_v2);

    let eval_gc = |m: &Module| -> i32 {
        let mut store = Store::new(&gc_inc_engine, ());
        let inst = Linker::new(&gc_inc_engine)
            .instantiate(&mut store, m)
            .unwrap();
        let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        run.call(&mut store, 5).unwrap()
    };
    assert_eq!(eval_gc(&inc_gc_v1), (5 + 1) + (5 + 2) + (5 + 10));
    assert_eq!(eval_gc(&inc_gc_v2), (5 + 1) + (5 + 2) + (5 + 25));

    let _ = std::fs::remove_dir_all(&dir);
}

#![cfg(target_arch = "x86_64")]

use wtime_aot_host::{Config, Engine, Linker, Module, OptLevel, Store, Trap};

#[test]
fn short_run_checks_bodies_and_respects_the_engine_feature_set() {
    let mut config = Config::new();
    config.opt_level(OptLevel::ShortRun);
    let engine = Engine::new(&config).unwrap();
    let bad = wat::parse_str("(module (func (result i32) i64.const 1))").unwrap();
    assert!(Module::new(&engine, bad).is_err());
    let bytes = wat::parse_str("(module (memory i64 1 1))").unwrap();
    assert!(Module::new(&engine, &bytes).is_ok());
    config.wasm_memory64(false);
    let restricted = Engine::new(&config).unwrap();
    assert!(Module::new(&restricted, &bytes).is_err());
}

#[test]
fn short_run_memory64_preserves_loop_values_and_traps() {
    let wasm = wat::parse_str(
        r#"(module
            (memory i64 1 1)
            (func (export "sum") (param $n i64) (result i64)
              (local $sum i64)
              (loop $again
                (i64.store (local.get $n) (local.get $n))
                (local.set $sum (i64.add (local.get $sum) (i64.load (local.get $n))))
                (local.set $n (i64.sub (local.get $n) (i64.const 1)))
                (br_if $again (i64.gt_s (local.get $n) (i64.const 0))))
              local.get $sum))"#,
    )
    .unwrap();
    let mut config = Config::new();
    config.opt_level(OptLevel::ShortRun).consume_fuel(true);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(&engine, ());
    store.set_fuel(10_000).unwrap();
    let instance = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let sum = instance
        .get_typed_func::<i64, i64>(&mut store, "sum")
        .unwrap();
    assert_eq!(sum.call(&mut store, 100).unwrap(), 5050);
    // An eight-byte store at 65529 crosses the end of the only page.
    let err = sum.call(&mut store, 65529).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));

    store.set_fuel(50).unwrap();
    let err = sum.call(&mut store, 10_000).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::OutOfFuel));
}

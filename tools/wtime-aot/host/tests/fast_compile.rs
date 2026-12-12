#![cfg(target_arch = "x86_64")]

use wtime_aot_host::{Config, Engine, Linker, Module, OptLevel, Store, Trap};

#[test]
fn fast_compile_validates_all_bodies_and_respects_disabled_features() {
    let mut config = Config::new();
    config.opt_level(OptLevel::FastCompile);
    let engine = Engine::new(&config).unwrap();
    // Even the unexported function must be checked.
    let bad =
        wat::parse_str("(module (func (export \"run\")) (func (result i32) i64.const 1))").unwrap();
    assert!(Module::new(&engine, bad).is_err());
    let bytes = wat::parse_str("(module (memory i64 1))").unwrap();
    assert!(Module::new(&engine, &bytes).is_ok());
    config.wasm_memory64(false);
    assert!(Module::new(&Engine::new(&config).unwrap(), bytes).is_err());
}

#[test]
fn fast_compile_keeps_memory64_addresses_and_instance_state() {
    let wasm = wat::parse_str(
        r#"(module
        (import "env" "inc" (func $inc (param i32) (result i32)))
        (memory i64 1 2)
        (func (export "next") (param $where i64) (result i32)
          local.get $where
          local.get $where
          i32.load
          call $inc
          i32.store
          local.get $where
          i32.load))"#,
    )
    .unwrap();
    let mut config = Config::new();
    config.opt_level(OptLevel::FastCompile);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(&engine, wasm).unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("env", "inc", |v: i32| -> i32 { v + 1 })
        .unwrap();
    for _ in 0..2 {
        let mut store = Store::new(&engine, ());
        let instance = linker.instantiate(&mut store, &module).unwrap();
        let next = instance
            .get_typed_func::<i64, i32>(&mut store, "next")
            .unwrap();
        assert_eq!(next.call(&mut store, 0).unwrap(), 1);
        for address in [65533, 1_i64 << 32, -1] {
            let err = next.call(&mut store, address).unwrap_err();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
        }
        assert_eq!(next.call(&mut store, 0).unwrap(), 2);
    }
}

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

#[test]
fn fast_compile_preserves_checks_on_sibling_paths_and_wider_accesses() {
    for ty in ["i32", "i64"] {
        let wasm = wat::parse_str(format!(
            r#"(module
            (memory {ty} 1 2)
            (func (export "access") (param $addr i32) (param $side i32) (result i32)
              (local $p {ty})
              (local.set $p {address})
              (drop (i32.load8_u (local.get $p)))
              (if (local.get $side)
                (then (i32.store offset=1 (local.get $p) (i32.const 77)))
                (else (drop (i32.load offset=1 (local.get $p)))))
              (i32.load8_u (local.get $p))))"#,
            address = if ty == "i64" {
                "(i64.extend_i32_u (local.get $addr))"
            } else {
                "(local.get $addr)"
            }
        ))
        .unwrap();
        let mut config = Config::new();
        config.opt_level(OptLevel::FastCompile);
        let engine = Engine::new(&config).unwrap();
        let module = Module::new(&engine, wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let access = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "access")
            .unwrap();
        for side in [0, 1] {
            assert_eq!(access.call(&mut store, (65531, side)).unwrap(), 0);
            let err = access.call(&mut store, (65532, side)).unwrap_err();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
        }
    }
}

#[test]
fn fast_compile_nested_loops_keep_helper_traps_and_store_effects() {
    // The exported wrapper reaches the kernel through a direct call. A
    // trapping load in the inner loop must leave all prior stores visible.
    let wasm = wat::parse_str(
        r#"(module
        (memory i64 1 2)
        (func $read (param i64) (result i32) (call $byte (local.get 0)))
        (func $byte (param i64) (result i32) (i32.load8_u (local.get 0)))
        (func $record (param i32)
            (i32.store (i64.const 0) (i32.add (i32.load (i64.const 0)) (local.get 0))))
        (func $rows (param $addr i64)
            (local $row i32) (local $col i32)
            (loop $outer
                (local.set $col (i32.const 0))
                (block
                    (loop $inner
                        (call $record (i32.add (call $read (local.get $addr)) (i32.const 1)))
                        (local.set $addr (i64.add (local.get $addr) (i64.const 1)))
                        (local.set $col (i32.add (local.get $col) (i32.const 1)))
                        (br_if $inner (i32.lt_u (local.get $col) (i32.const 3)))))
                (local.set $row (i32.add (local.get $row) (i32.const 1)))
                (br_if $outer (i32.lt_u (local.get $row) (i32.const 2)))))
        (func (export "run") (param i64) (call $rows (local.get 0)))
        (func (export "count") (result i32) (i32.load (i64.const 0))))"#,
    )
    .unwrap();
    let mut config = Config::new();
    config.opt_level(OptLevel::FastCompile);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let run = instance
        .get_typed_func::<i64, ()>(&mut store, "run")
        .unwrap();
    let count = instance
        .get_typed_func::<(), i32>(&mut store, "count")
        .unwrap();
    run.call(&mut store, 65530).unwrap();
    assert_eq!(count.call(&mut store, ()).unwrap(), 6);
    let err = run.call(&mut store, 65532).unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
    assert_eq!(count.call(&mut store, ()).unwrap(), 10);
}

#[test]
fn repeated_addresses_respect_control_flow_and_wrapping() {
    // Each arm defines the same address independently. The final access
    // must work even when the branch that wrote the value did not run.
    let wasm = wat::parse_str(
        r#"(module
        (memory i64 1 2)
        (func (export "guarded") (param $base i64) (param $write i32) (result i32)
          (drop (i32.load8_u (local.get $base)))
          (if (local.get $write)
            (then (i32.store offset=2 (i64.add (local.get $base) (i64.const 6)) (local.get $write))))
          (i32.load offset=1 (i64.add (local.get $base) (i64.const 7))))
        (func (export "access") (param $base i64) (param $write i32) (result i32)
          (if (local.get $write)
            (then
              (i32.store (i64.add (local.get $base) (i64.const 8)) (local.get $write))
              (i32.store (i64.add (local.get $base) (i64.const 8)) (i32.const 77)))
            (else
              (drop (i32.load8_u (i64.add (local.get $base) (i64.const 8))))))
          (i32.load (i64.add (local.get $base) (i64.const 8)))))"#,
    )
    .unwrap();
    for level in [OptLevel::FastCompile, OptLevel::Speed] {
        let mut config = Config::new();
        config.opt_level(level);
        let engine = Engine::new(&config).unwrap();
        let module = Module::new(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let access = instance
            .get_typed_func::<(i64, i32), i32>(&mut store, "access")
            .unwrap();
        for base in [-8, 65524] {
            assert_eq!(access.call(&mut store, (base, 0)).unwrap(), 0);
            assert_eq!(access.call(&mut store, (base, 1)).unwrap(), 77);
            assert_eq!(access.call(&mut store, (base, 0)).unwrap(), 77);
        }
        // A prior access proves the base is valid, but the wider range
        // including the address addition and the Wasm offset still needs a check.
        let guarded = instance
            .get_typed_func::<(i64, i32), i32>(&mut store, "guarded")
            .unwrap();
        assert_eq!(guarded.call(&mut store, (65524, 0)).unwrap(), 77);
        assert_eq!(guarded.call(&mut store, (65524, 42)).unwrap(), 42);
        for write in [0, 1] {
            for base in [65525, -8] {
                let err = guarded.call(&mut store, (base, write)).unwrap_err();
                assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
            }
            let err = access.call(&mut store, (65525, write)).unwrap_err();
            assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::MemoryOutOfBounds));
        }
    }
}

#[test]
fn fast_compile_table_loop_observes_memory_growth_after_a_local_call() {
    // The local callee cannot switch instances, but it can change the
    // memory base and length used by the next iteration.
    let wasm = wat::parse_str(
        r#"(module
        (type $sig (func (result i32)))
        (memory 1 2)
        (table 1 funcref)
        (elem (i32.const 0) func $kernel)
        (func $grow (result i32) (memory.grow (i32.const 1)))
        (func $kernel (type $sig) (local $i i32)
          (loop $again
            (i32.store (i32.shl (local.get $i) (i32.const 16)) (local.get $i))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $again (i32.eq (call $grow) (i32.const 1))))
          (i32.load (i32.const 65536)))
        (func (export "run") (type $sig)
          (call_indirect (type $sig) (i32.const 0))))"#,
    )
    .unwrap();
    let engine = Engine::new(Config::new().opt_level(OptLevel::FastCompile)).unwrap();
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let run = instance
        .get_typed_func::<(), i32>(&mut store, "run")
        .unwrap();
    assert_eq!(run.call(&mut store, ()).unwrap(), 1);
}

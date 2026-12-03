//! Moving GC across normal and exceptional returns must preserve both live phi results.
#![cfg(all(
    any(target_os = "linux", target_os = "macos", target_os = "windows"),
    target_arch = "x86_64"
))]

use wtime_aot_host::{
    Caller, Config, Engine, Linker, Module, OptLevel, Store, StoreContextRestore,
};

#[test]
fn swapped_join_roots_survive_cross_instance_collection_and_unwind() {
    let mut config = Config::new();
    config.cranelift_opt_level(OptLevel::Speed);
    let engine = Engine::new(&config).unwrap();
    let library = Module::new(
        &engine,
        wat::parse_str(
            r#"
      (module (type $cell (struct (field i32)))
        (import "host" "collect" (func $gc))
        (tag $err)
        (func (export "make") (param i32) (result (ref $cell))
          (struct.new $cell (local.get 0)))
        (func (export "visit") (param i32)
          (call $gc)
          (if (local.get 0) (then (throw $err)))))
    "#,
        )
        .unwrap(),
    )
    .unwrap();
    let guest = Module::new_with_store_context_restore(
        &engine,
        wat::parse_str(
            r#"
      (module (type $cell (struct (field i32)))
        (import "lib" "make" (func $make (param i32) (result (ref $cell))))
        (import "lib" "visit" (func $visit (param i32)))
        (func (export "run") (param $swap i32) (param $throw i32) (result i32)
          (local $left (ref $cell)) (local $right (ref $cell))
          (local $first (ref $cell)) (local $second (ref $cell)) (local $caught i32)
          (local.set $left (call $make (i32.const 19)))
          (local.set $right (call $make (i32.const 37)))
          (if (result (ref $cell) (ref $cell)) (local.get $swap)
            (then (local.get $right) (local.get $left))
            (else (local.get $left) (local.get $right)))
          (local.set $second) (local.set $first)
          (block $done
            (block $handler
              (try_table (catch_all $handler) (call $visit (local.get $throw)))
              (br $done))
            (local.set $caught (i32.const 1)))
          (i32.add (local.get $caught) (i32.add
            (i32.mul (struct.get $cell 0 (local.get $first)) (i32.const 100))
            (struct.get $cell 0 (local.get $second))))))
    "#,
        )
        .unwrap(),
        StoreContextRestore::Shared,
    )
    .unwrap();
    let mut store = Store::new(&engine, 0);
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "host",
            "collect",
            |mut caller: Caller<'_, u32>| -> wtime_aot_host::Result<()> {
                *caller.data_mut() += 1;
                caller.gc(None)?;
                caller.gc(None)?;
                Ok(())
            },
        )
        .unwrap();
    let lib = linker.instantiate(&mut store, &library).unwrap();
    for name in ["make", "visit"] {
        let export = lib.get_export(&mut store, name).unwrap();
        linker.define(&store, "lib", name, export).unwrap();
    }
    let app = linker.instantiate(&mut store, &guest).unwrap();
    let run = app
        .get_typed_func::<(i32, i32), i32>(&mut store, "run")
        .unwrap();
    for (swap, expected) in [(0, 1937), (1, 3719)] {
        for throw in [0, 1] {
            assert_eq!(
                run.call(&mut store, (swap, throw)).unwrap(),
                expected + throw
            );
        }
    }
    assert_eq!(*store.data(), 4);
}

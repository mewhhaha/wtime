use wtime_aot_host::{Caller, Config, Engine, EqRef, Linker, Module, Rooted, Store};

#[test]
fn prepared_restore_skips_start_and_rebinds_the_imported_function() {
    let engine = Engine::new(&Config::new()).unwrap();
    let wasm = wat::parse_str(
        r#"(module
            (import "h" "next" (func $next (result i32)))
            (memory 1)
            (data (i32.const 0) "\09")
            (func $init (i32.store (i32.const 4) (call $next)))
            (start $init)
            (func (export "run") (result i32)
                (i32.add (i32.add (i32.load (i32.const 0)) (i32.load (i32.const 4))) (call $next))))"#,
    )
    .unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap("h", "next", |mut caller: Caller<'_, i32>| -> i32 {
            *caller.data_mut() += 1;
            *caller.data()
        })
        .unwrap();
    let plan = linker.instantiate_pre(&module).unwrap();
    let snapshot = {
        let mut source = Store::new(&engine, 10);
        plan.instantiate(&mut source).unwrap();
        assert_eq!(*source.data(), 11);
        source.capture_snapshot::<Rooted<EqRef>>(&[]).unwrap()
    };
    // The Store owns the only defined memory and the plan imports only a host callback.
    let mut resumed = unsafe {
        snapshot.instantiate_prepared(Store::new(&engine, 20), &plan, None, None, |_, _| {
            unreachable!("no externrefs in this module")
        })
    }
    .unwrap();
    assert_eq!(*resumed.store.data(), 20);
    let run = resumed
        .last
        .get_typed_func::<(), i32>(&mut resumed.store, "run")
        .unwrap();
    assert_eq!(run.call(&mut resumed.store, ()).unwrap(), 41);
    assert_eq!(*resumed.store.data(), 21);
}

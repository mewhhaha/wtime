#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use wtime_aot_host::{Config, Engine, Instance, Module, Store};

#[test]
fn live_modules_in_distinct_engines_keep_disjoint_leases_and_reuse_released_space() {
    fn compile(engine: &Engine, value: i32) -> Module {
        let wasm = wat::parse_str(format!(
            r#"(module (func (export "value") (result i32) i32.const {value}))"#
        ))
        .unwrap();
        Module::new(engine, &wasm).unwrap()
    }

    let first_engine = Engine::new(&Config::new()).unwrap();
    let second_engine = Engine::new(&Config::new()).unwrap();
    let first = compile(&first_engine, 11);
    let first_range = first.image_range();
    let mut first_store = Store::new(&first_engine, ());
    let first_instance = Instance::new(&mut first_store, &first, &[]).unwrap();
    let first_value = first_instance
        .get_typed_func::<(), i32>(&mut first_store, "value")
        .unwrap();
    drop(first);

    let second = compile(&second_engine, 22);
    let second_range = second.image_range();
    assert_eq!(first_range.start.addr() % 0x10000, 0);
    assert_eq!(second_range.start.addr() % 0x10000, 0);
    assert!(first_range.end <= second_range.start || second_range.end <= first_range.start);
    let mut second_store = Store::new(&second_engine, ());
    let second_instance = Instance::new(&mut second_store, &second, &[]).unwrap();
    let second_value = second_instance
        .get_typed_func::<(), i32>(&mut second_store, "value")
        .unwrap();
    assert_eq!(first_value.call(&mut first_store, ()).unwrap(), 11);
    assert_eq!(second_value.call(&mut second_store, ()).unwrap(), 22);

    drop(first_store);
    let replacement = compile(&first_engine, 33);
    assert_eq!(replacement.image_range().start, first_range.start);
    let mut replacement_store = Store::new(&first_engine, ());
    let replacement_instance = Instance::new(&mut replacement_store, &replacement, &[]).unwrap();
    let replacement_value = replacement_instance
        .get_typed_func::<(), i32>(&mut replacement_store, "value")
        .unwrap();
    assert_eq!(
        replacement_value.call(&mut replacement_store, ()).unwrap(),
        33
    );
    assert_eq!(second_value.call(&mut second_store, ()).unwrap(), 22);
}

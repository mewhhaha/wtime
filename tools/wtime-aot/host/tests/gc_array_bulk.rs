#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use wtime_aot_host::{Collector, Config, Engine, Instance, Module, RootScope, Store, Val};

const ARRAY_TYPES: [(&str, &str, Val, Val); 5] = [
    ("i8", "i32", Val::I32(0x1234ab), Val::I32(0xab)),
    ("i16", "i32", Val::I32(0x1234abcd), Val::I32(0xabcd)),
    ("i32", "i32", Val::I32(0x12345678), Val::I32(0x12345678)),
    (
        "i64",
        "i64",
        Val::I64(0x123456789abcdef0),
        Val::I64(0x123456789abcdef0),
    ),
    (
        "v128",
        "v128",
        Val::V128(0x123456789abcdef0_0fedcba987654321),
        Val::V128(0x123456789abcdef0_0fedcba987654321),
    ),
];

fn bits(value: Val) -> u128 {
    match value {
        Val::I32(v) => v as u32 as u128,
        Val::I64(v) => v as u64 as u128,
        Val::V128(v) => v,
        _ => panic!("expected numeric array element, got {value:?}"),
    }
}

#[test]
fn native_x64_array_new_default_new_and_fill_cover_all_element_widths() {
    let mut config = Config::new();
    config.collector(Collector::Copying).wasm_gc(true);
    let engine = Engine::new(&config).unwrap();
    for (storage, value_ty, pattern, expected) in ARRAY_TYPES {
        let wat = format!(
            r#"(module
                (type $a (array (mut {storage})))
                (func (export "default") (param i32) (result (ref $a))
                    (array.new_default $a (local.get 0)))
                (func (export "new") (param {value_ty} i32) (result (ref $a))
                    (array.new $a (local.get 0) (local.get 1)))
                (func (export "fill") (param (ref $a) i32 {value_ty} i32)
                    (array.fill $a (local.get 0) (local.get 1) (local.get 2) (local.get 3))))"#,
        );
        let module = Module::new(&engine, wat::parse_str(wat).unwrap()).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let make_default = inst.get_func(&mut store, "default").unwrap();
        let make = inst.get_func(&mut store, "new").unwrap();
        let fill = inst.get_func(&mut store, "fill").unwrap();
        let zero = match pattern {
            Val::I32(_) => Val::I32(0),
            Val::I64(_) => Val::I64(0),
            Val::V128(_) => Val::V128(0),
            _ => unreachable!(),
        };
        for len in 0..=35 {
            let mut scope = RootScope::new(&mut store);
            for (func, args, expected_value) in [
                (make_default, vec![Val::I32(len)], 0),
                (make, vec![zero, Val::I32(len)], 0),
                (make, vec![pattern, Val::I32(len)], bits(expected)),
            ] {
                let mut result = [Val::AnyRef(None)];
                func.call(&mut scope, &args, &mut result).unwrap();
                let Val::AnyRef(Some(result)) = result[0] else {
                    panic!("expected non-null {storage} array");
                };
                let arr = result.as_array(&scope).unwrap().unwrap();
                assert_eq!(arr.len(&scope).unwrap(), len as u32);
                for i in 0..len as u32 {
                    assert_eq!(
                        bits(arr.get(&mut scope, i).unwrap()),
                        expected_value,
                        "{storage}, len={len}, index={i}"
                    );
                }
                assert!(arr.get(&mut scope, len as u32).is_err());
            }

            // Fill an interior range with a different value from both neighbors.
            for (initial, fill_value, neighbor, interior) in [
                (pattern, zero, bits(expected), 0),
                (zero, pattern, 0, bits(expected)),
            ] {
                let mut result = [Val::AnyRef(None)];
                make.call(&mut scope, &[initial, Val::I32(len + 2)], &mut result)
                    .unwrap();
                fill.call(
                    &mut scope,
                    &[result[0], Val::I32(1), fill_value, Val::I32(len)],
                    &mut [],
                )
                .unwrap();
                let Val::AnyRef(Some(result)) = result[0] else {
                    panic!("expected non-null {storage} array");
                };
                let arr = result.as_array(&scope).unwrap().unwrap();
                for i in 0..len as u32 + 2 {
                    let want = if i == 0 || i == len as u32 + 1 {
                        neighbor
                    } else {
                        interior
                    };
                    assert_eq!(
                        bits(arr.get(&mut scope, i).unwrap()),
                        want,
                        "{storage}, fill len={len}, index={i}"
                    );
                }
            }
        }
    }
}

#[test]
fn native_x64_array_copy_matches_memmove_for_all_element_widths() {
    let mut config = Config::new();
    config.collector(Collector::Copying).wasm_gc(true);
    let engine = Engine::new(&config).unwrap();
    const LEN: usize = 132;
    for (storage, _, pattern, _) in ARRAY_TYPES {
        let wat = format!(
            r#"(module
                (type $a (array (mut {storage})))
                (func (export "new") (param i32) (result (ref $a))
                    (array.new_default $a (local.get 0)))
                (func (export "copy") (param (ref $a) i32 (ref $a) i32 i32)
                    (array.copy $a $a (local.get 0) (local.get 1)
                        (local.get 2) (local.get 3) (local.get 4))))"#,
        );
        let module = Module::new(&engine, wat::parse_str(wat).unwrap()).unwrap();
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let make = inst.get_func(&mut store, "new").unwrap();
        let copy = inst.get_func(&mut store, "copy").unwrap();
        for len in 0..=65 {
            for (dst, dst_off, src, src_off) in [
                (1, 1, 0, 2),
                (0, 2, 1, 1),
                (0, 1, 0, 1),
                (0, 1, 0, 2),
                (0, 2, 0, 1),
                (0, 1 + len, 0, 1),
                (0, 1, 0, 1 + len),
            ] {
                let mut scope = RootScope::new(&mut store);
                let mut refs = [Val::AnyRef(None); 2];
                let arrays = refs.each_mut().map(|slot| {
                    make.call(
                        &mut scope,
                        &[Val::I32(LEN as i32)],
                        std::slice::from_mut(slot),
                    )
                    .unwrap();
                    let Val::AnyRef(Some(array)) = *slot else {
                        panic!("expected non-null {storage} array");
                    };
                    array.as_array(&scope).unwrap().unwrap()
                });
                let mut expected = [[0; LEN]; 2];
                for (id, (array, elements)) in arrays.iter().zip(&mut expected).enumerate() {
                    for (i, element) in elements.iter_mut().enumerate() {
                        let n = (i + 1 + id * LEN) as u128;
                        let value = match pattern {
                            Val::I32(_) => Val::I32((n & 0xff) as i32),
                            Val::I64(_) => Val::I64((n | n << 32) as i64),
                            Val::V128(_) => Val::V128(n | n << 72),
                            _ => unreachable!(),
                        };
                        array.set(&mut scope, i as u32, value).unwrap();
                        *element = bits(value);
                    }
                }
                let from = expected[src];
                expected[dst][dst_off..dst_off + len]
                    .copy_from_slice(&from[src_off..src_off + len]);
                copy.call(
                    &mut scope,
                    &[
                        refs[dst],
                        Val::I32(dst_off as i32),
                        refs[src],
                        Val::I32(src_off as i32),
                        Val::I32(len as i32),
                    ],
                    &mut [],
                )
                .unwrap();
                for (id, (array, elements)) in arrays.iter().zip(&expected).enumerate() {
                    for (i, &element) in elements.iter().enumerate() {
                        assert_eq!(
                            bits(array.get(&mut scope, i as u32).unwrap()),
                            element,
                            "{storage}, copy {src}:{src_off} -> {dst}:{dst_off}, len={len}, [{id}][{i}]"
                        );
                    }
                }
            }
        }
    }
}

(component
  (core module $owner
    (type $item (struct (field i32)))
    (table $items (export "items") 2 (ref null $item))
    (memory 1 3)
    (func (export "make") (param i32) (result (ref $item))
      (struct.new $item (i32.add (local.get 0) (memory.grow (i32.const 1))))))
  (core instance $lib (instantiate $owner))
  (core module $command
    (type $other (struct (field i64)))
    (type $item (struct (field (mut i32))))
    (import "state" "items" (table $items 2 (ref null $item)))
    (import "state" "make" (func $make (param i32) (result (ref $item))))
    (func $init
      (table.set $items (i32.const 0) (call $make (i32.const 10))))
    (start $init)
    (func (export "run") (result i32)
      (table.set $items (i32.const 1) (call $make (i32.const 20)))
      (i32.or
        (i32.ne (struct.get $item 0 (table.get $items (i32.const 0))) (i32.const 11))
        (i32.ne (struct.get $item 0 (table.get $items (i32.const 1))) (i32.const 22)))))
  (core instance $app (instantiate $command (with "state" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

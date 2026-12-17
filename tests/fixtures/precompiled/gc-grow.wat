(component
  (core module $owner
    (type $item (struct (field i32)))
    (table $items (export "items") 1 4 (ref null $item))
    (func $init
      (drop (table.grow $items (struct.new $item (i32.const 37)) (i32.const 2))))
    (start $init))
  (core instance $lib (instantiate $owner))
  (core module $command
    (type $item (struct (field i32)))
    (import "state" "items" (table $items 3 4 (ref null $item)))
    (func (export "run") (result i32)
      (i32.ne (struct.get $item 0 (table.get $items (i32.const 2))) (i32.const 37))))
  (core instance $app (instantiate $command (with "state" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

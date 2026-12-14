(component
  (core module $owner
    (table (export "callbacks") 1 4 funcref)
    (memory 1 2)
    (global $n (mut i32) (i32.const 5))
    (func $update (param i32) (result i32)
      (global.set $n (i32.add (local.get 0) (global.get $n)))
      (i32.add (memory.grow (i32.const 1)) (global.get $n)))
    (elem (i32.const 0) $update))
  (core instance $lib (instantiate $owner))
  (core module $command
    (type (func (result i32)))
    (type $callback (func (param i32) (result i32)))
    (import "lib" "callbacks" (table 1 4 funcref))
    (func (export "run") (result i32)
      (i32.or
        (i32.ne (call_indirect (type $callback) (i32.const 6) (i32.const 0)) (i32.const 12))
        (i32.ne (call_indirect (type $callback) (i32.const 7) (i32.const 0)) (i32.const 17)))))
  (core instance $app (instantiate $command (with "lib" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

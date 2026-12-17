(component
  (core module $owner
    (global (export "base") i32 (i32.const 5)))
  (core instance $lib (instantiate $owner))
  (core module $command
    (type $callback (func (result i32)))
    (import "lib" "base" (global $base i32))
    (global $at i32 (i32.add (i32.const 5) (i32.const 1)))
    (memory 1 1)
    (data (i32.mul (i32.const 5) (i32.const 2)) "\2a")
    (table 5 funcref)
    (func $read (type $callback) (i32.load8_u (i32.const 10)))
    (elem (i32.sub (i32.const 5) (i32.const 1)) $read)
    (func (export "run") (result i32)
      (i32.or
        (i32.ne (global.get $at) (i32.add (global.get $base) (i32.const 1)))
        (i32.ne (call_indirect (type $callback) (i32.const 4)) (i32.const 42)))))
  (core instance $app (instantiate $command (with "lib" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

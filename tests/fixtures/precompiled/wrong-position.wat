(component
  (core module $owner
    (memory (export "buffer") 1 2)
    (func (export "write") (param i32)))
  (core instance $lib (instantiate $owner))
  (core module $command
    (import "state" "buffer" (memory 1 2))
    (import "state" "write" (func (param i64)))
    (func (export "run") (result i32) (i32.const 0)))
  (core instance $app (instantiate $command (with "state" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

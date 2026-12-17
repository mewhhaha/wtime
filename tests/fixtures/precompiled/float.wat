(component
  (core module $math
    (func (export "rounded") (param f32 f64) (result f64)
      (f64.add (f64.promote_f32 (f32.nearest (local.get 0)))
               (f64.floor (local.get 1))))
    (func (export "zero") (param f64 f32) (result f32)
      (f32.min (f32.demote_f64 (local.get 0)) (local.get 1))))
  (core instance $lib (instantiate $math))
  (core module $command
    (import "num" "rounded" (func $rounded (param f32 f64) (result f64)))
    (import "num" "zero" (func $zero (param f64 f32) (result f32)))
    (func (export "run") (result i32)
      (i32.or
        (f64.ne (call $rounded (f32.const 2.5) (f64.const -1.25)) (f64.const 0))
        (i32.ne (i32.reinterpret_f32 (call $zero (f64.const -0) (f32.const 0)))
                (i32.const 0x80000000)))))
  (core instance $app (instantiate $command (with "num" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

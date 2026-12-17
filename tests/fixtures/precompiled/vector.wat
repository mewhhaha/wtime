(component
  (core module $math
    (global $v (export "value") (mut v128) (v128.const i64x2 7 11))
    (func (export "mix")
      (param v128 f64 v128 f64 v128 f64 v128 f64 f32 v128)
      (result v128 f64 v128 f64 v128 f64 v128 f64 f32 v128)
      local.get 0 local.get 1 local.get 2 local.get 3 local.get 4 local.get 5
      local.get 6 local.get 7 local.get 8
      local.get 9 global.get $v i64x2.add))
  (core instance $lib (instantiate $math))
  (core module $command
    (import "num" "value" (global $v (mut v128)))
    (import "num" "mix" (func $mix
      (param v128 f64 v128 f64 v128 f64 v128 f64 f32 v128)
      (result v128 f64 v128 f64 v128 f64 v128 f64 f32 v128)))
    (func (export "run") (result i32)
      (global.set $v (i64x2.add (global.get $v) (v128.const i64x2 1 2)))
      v128.const i64x2 1 -2 f64.const 2
      v128.const i64x2 3 -4 f64.const 4
      v128.const i64x2 5 -6 f64.const 6
      v128.const i64x2 7 -8 f64.const 8
      f32.const 9 v128.const i64x2 10 11 call $mix
      v128.const i64x2 18 24 v128.xor v128.any_true if unreachable end
      f32.const 9 f32.ne if unreachable end
      f64.const 8 f64.ne if unreachable end
      v128.const i64x2 7 -8 v128.xor v128.any_true if unreachable end
      f64.const 6 f64.ne if unreachable end
      v128.const i64x2 5 -6 v128.xor v128.any_true if unreachable end
      f64.const 4 f64.ne if unreachable end
      v128.const i64x2 3 -4 v128.xor v128.any_true if unreachable end
      f64.const 2 f64.ne if unreachable end
      v128.const i64x2 1 -2 v128.xor v128.any_true))
  (core instance $app (instantiate $command (with "num" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

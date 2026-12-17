(component
  (core module $math
    (func (export "mix")
      (param i64 f32 i32 f64 i64 f32 i32 f64 i64 f32 i32 f64 i64 f32 i32 f64 i64 f32)
      (result f32 i64 f64 i32 f32 i64 f64 i32 f32 i64 f64 i32 f32 i64 f64 i32 f32 i64)
      local.get 17 local.get 16 local.get 15 local.get 14 local.get 13 local.get 12
      local.get 11 local.get 10 local.get 9 local.get 8 local.get 7 local.get 6
      local.get 5 local.get 4 local.get 3 local.get 2 local.get 1 local.get 0))
  (core instance $lib (instantiate $math))
  (core module $command
    (import "num" "mix" (func $mix
      (param i64 f32 i32 f64 i64 f32 i32 f64 i64 f32 i32 f64 i64 f32 i32 f64 i64 f32)
      (result f32 i64 f64 i32 f32 i64 f64 i32 f32 i64 f64 i32 f32 i64 f64 i32 f32 i64)))
    (func (export "run") (result i32)
      i64.const -1 f32.const 2 i32.const 3 f64.const 4.5
      i64.const -5 f32.const 6 i32.const 7 f64.const 8.5
      i64.const -9 f32.const 10 i32.const 11 f64.const 12.5
      i64.const -13 f32.const 14 i32.const 15 f64.const 16.5
      i64.const -17 f32.const -0 call $mix
      i64.const -1 i64.ne if unreachable end
      f32.const 2 f32.ne if unreachable end
      i32.const 3 i32.ne if unreachable end
      f64.const 4.5 f64.ne if unreachable end
      i64.const -5 i64.ne if unreachable end
      f32.const 6 f32.ne if unreachable end
      i32.const 7 i32.ne if unreachable end
      f64.const 8.5 f64.ne if unreachable end
      i64.const -9 i64.ne if unreachable end
      f32.const 10 f32.ne if unreachable end
      i32.const 11 i32.ne if unreachable end
      f64.const 12.5 f64.ne if unreachable end
      i64.const -13 i64.ne if unreachable end
      f32.const 14 f32.ne if unreachable end
      i32.const 15 i32.ne if unreachable end
      f64.const 16.5 f64.ne if unreachable end
      i64.const -17 i64.ne if unreachable end
      i32.reinterpret_f32 i32.const 0x80000000 i32.ne))
  (core instance $app (instantiate $command (with "num" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

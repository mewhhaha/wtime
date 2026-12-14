(module
  (import "test" "convert" (func $convert (param i64 f32) (result f64)))
  (type $wide (func
    (param i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32)
    (result i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32 i64 f32)))
  (import "test" "wide" (func $callback (type $wide)))
  (export "forward" (func $convert))
  (table 1 funcref)
  (elem (i32.const 0) $callback)
  (func (export "wide") (type $wide)
    local.get 0 local.get 1 local.get 2 local.get 3 local.get 4 local.get 5
    local.get 6 local.get 7 local.get 8 local.get 9 local.get 10 local.get 11
    local.get 12 local.get 13 local.get 14 local.get 15 local.get 16 local.get 17
    i32.const 0 call_indirect (type $wide))
  (func (export "run") (param i64 f32) (result f64)
    (call $convert (local.get 0) (local.get 1))))

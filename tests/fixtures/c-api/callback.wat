(module
  (import "test" "convert" (func $convert (param i64 f32) (result f64)))
  (func (export "run") (param i64 f32) (result f64)
    (call $convert (local.get 0) (local.get 1))))

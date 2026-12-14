(module
  (import "goose" "print_i64" (func $num (param i64)))
  (import "goose" "newline" (func $nl))
  (func (export "_start")
    f64.const -1.5 i64.trunc_f64_s call $num call $nl
    i32.const 255 i32.extend8_s i64.extend_i32_s call $num call $nl
    f32.const 0 f32.const -0 f32.min i32.reinterpret_f32 i64.extend_i32_u call $num call $nl
    i64.const -1 i64.const -4 i64.gt_s i64.extend_i32_u call $num call $nl
    f32.const nan i32.trunc_f32_s drop))

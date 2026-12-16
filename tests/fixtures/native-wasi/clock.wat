(module
  (import "wasi_snapshot_preview1" "clock_time_get" (func $get (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "clock_res_get" (func $res (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "_start") (local $i i32)
    (loop
      (if (call $get (local.get $i) (i64.const 1) (i32.mul (local.get $i) (i32.const 8))) (then unreachable))
      (if (call $res (local.get $i) (i32.add (i32.const 32) (i32.mul (local.get $i) (i32.const 8)))) (then unreachable))
      (br_if 0 (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 4))))
    (i32.store (i32.const 68) (i32.const 64))
    (if (call $write (i32.const 1) (i32.const 64) (i32.const 1) (i32.const 72)) (then unreachable))))

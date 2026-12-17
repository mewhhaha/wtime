(module
  (import "wasi_snapshot_preview1" "random_get" (func $rng (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "_start")
    (if (call $rng (i32.const 0) (i32.const 64)) (then unreachable))
    (i32.store (i32.const 68) (i32.const 64))
    (if (call $write (i32.const 1) (i32.const 64) (i32.const 1) (i32.const 72)) (then unreachable))))

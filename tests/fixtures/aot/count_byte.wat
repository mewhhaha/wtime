;; Count line endings in 3 MiB of repeated 16-byte log records.
(module
  (memory (export "memory") 49)
  (data (i32.const 0) "GET /v1/abc 200\0a")
  (func (export "prepare") (param $size i32) (local $i i32)
    (local.set $i (i32.const 16))
    (loop $setup
      (memory.copy (local.get $i) (i32.const 0) (local.get $i))
      (br_if $setup
        (i32.lt_u (local.tee $i (i32.add (local.get $i) (local.get $i))) (i32.const 2097152))))
    (memory.copy (local.get $i) (i32.const 0) (i32.const 1048576)))
  (func (export "run") (param $size i32) (result i32)
    (local $i i32) (local $sum i32)
    (block $done
      (loop $scan
        (br_if $done (i32.ge_u (local.get $i) (local.get $size)))
        (local.set $sum
          (i32.add (local.get $sum) (i32.eq (i32.load8_u (local.get $i)) (i32.const 10))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.get $sum)))

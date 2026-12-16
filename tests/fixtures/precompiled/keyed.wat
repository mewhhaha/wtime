(module
  (type $tag (struct (field i32) (field i32)))
  (import "host" "touch" (func $touch (param i32) (result i32)))
  (memory 1 2)
  ;; wave2_runtime MPK and GC fuel-poll workloads.
  (func (export "work") (param $n i32) (result i32)
    (local $i i32)
    (i32.store (i32.const 0) (local.get $n))
    (loop $lp
      (if (i32.lt_s (local.get $i) (local.get $n))
        (then
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp))))
    (i32.add (i32.load (i32.const 0)) (call $touch (local.get $i))))
  (func (export "sum_with_gc") (param $n i32) (result i32)
    (local $t (ref $tag)) (local $i i32) (local $acc i32)
    (local.set $t (struct.new $tag (i32.const 123) (i32.const 456)))
    (loop $lp
      (if (i32.le_s (local.get $i) (local.get $n))
        (then
          (local.set $acc (i32.add (local.get $acc) (local.get $i)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp))))
    (i32.add (local.get $acc)
      (i32.add (struct.get $tag 0 (local.get $t)) (struct.get $tag 1 (local.get $t)))))
  (func (export "grow") (result i32)
    (i32.store (i32.const 16) (i32.const 100))
    (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1)) (then unreachable))
    (i32.store (i32.const 100000) (call $touch (i32.load (i32.const 16))))
    (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 100000))))
  (func (export "oob") (result i32) (i32.load (i32.const 131072)))
  (func (export "park") (result i32) (call $touch (i32.load (i32.const 16))))
  (func (export "read") (result i32) (i32.load (i32.const 100000))))

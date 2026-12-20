;; Sum 65,536 consecutive word addresses with wrapping i32 arithmetic.
(module (memory 16 16)
  (func $run (export "run") (result i32) (local $i i32) (local $s i32) (local $c i32)
    (local.set $c (i32.const 17))
    (local.set $i (i32.const 0))
    (loop $lp
      (local.set $s (i32.add (local.get $s) (local.get $i)))
      (local.set $i (i32.add (local.get $i) (i32.const 4)))
      (br_if $lp (i32.lt_u (local.get $i) (i32.const 262144))))
    (local.get $s))
  (func (export "_start")
    (if (i32.ne (call $run) (i32.const 4294836224)) (then unreachable))))

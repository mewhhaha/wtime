(module
  (global $v (mut v128) (v128.const i64x2 37 -41))
  (global $n (mut i64) (i64.const 17))
  (func (export "_start")
    (global.set $v (i64x2.add (global.get $v) (v128.const i64x2 23 68)))
    (if (i64.ne (global.get $n) (i64.const 17)) (then unreachable))
    (if (v128.any_true (v128.xor (global.get $v) (v128.const i64x2 60 27)))
      (then unreachable))))

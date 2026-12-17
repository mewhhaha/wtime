(component
  (core module $owner
    (type $array (array (mut v128)))
    ;; ABI 5 puts the first vector at byte 8 and the last at byte 32.
    (type $box (struct (field (mut v128)) (field i8) (field (ref $array)) (field v128)))
    (global $seed v128 (v128.const i64x2 37 -42))
    (global $root (export "root") (ref $box)
      (struct.new $box (global.get $seed) (i32.const 255)
        (array.new_fixed $array 3 (v128.const i64x2 1 -2) (global.get $seed) (v128.const i64x2 5 -6))
        (v128.const i64x2 23 -19)))
    (func (export "check") (param $v (ref $box)) (result i32)
      (local $a (ref null $array))
      (local.set $a (struct.get $box 2 (local.get $v)))
      (struct.get $box 0 (local.get $v))
      v128.const i64x2 -101 102 v128.xor v128.any_true if unreachable end
      (array.get $array (local.get $a) (i32.const 1))
      v128.const i64x2 1 -2 v128.xor v128.any_true if unreachable end
      (array.get $array (local.get $a) (i32.const 2))
      v128.const i64x2 37 -42 v128.xor v128.any_true if unreachable end
      (array.get $array (local.get $a) (i32.const 0))
      v128.const i64x2 -51 52 v128.xor v128.any_true))
  (core instance $lib (instantiate $owner))
  (core module $command
    (type $array (array (mut v128)))
    (type $box (struct (field (mut v128)) (field i8) (field (ref $array)) (field v128)))
    (import "state" "root" (global $root (ref $box)))
    (import "state" "check" (func $check (param (ref $box)) (result i32)))
    (func (export "run") (result i32)
      (local $a (ref null $array))
      (local.set $a (struct.get $box 2 (global.get $root)))
      (struct.get $box 0 (global.get $root))
      v128.const i64x2 37 -42 v128.xor v128.any_true if unreachable end
      (struct.get_u $box 1 (global.get $root))
      i32.const 255 i32.ne if unreachable end
      (struct.get $box 3 (global.get $root))
      v128.const i64x2 23 -19 v128.xor v128.any_true if unreachable end
      (array.get $array (local.get $a) (i32.const 2))
      v128.const i64x2 5 -6 v128.xor v128.any_true if unreachable end
      (array.copy $array $array (local.get $a) (i32.const 1) (local.get $a) (i32.const 0) (i32.const 2))
      (array.set $array (local.get $a) (i32.const 0) (v128.const i64x2 -51 52))
      (struct.set $box 0 (global.get $root) (v128.const i64x2 -101 102))
      (call $check (global.get $root))))
  (core instance $app (instantiate $command (with "state" (instance $lib))))
  (func $run (result (result)) (canon lift (core func $app "run")))
  (instance $cli (export "run" (func $run)))
  (export "wasi:cli/run@0.2.0" (instance $cli)))

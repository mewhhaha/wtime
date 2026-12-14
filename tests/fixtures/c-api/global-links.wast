(module
  (global (export "value") (mut i32) (i32.const 16))
  (global (export "seed") i32 (i32.const 7)))
(register "owner")

(module
  (global $v (import "owner" "value") (mut i32))
  (global $s (import "owner" "seed") i32)
  (global $copy (export "copy") i32 (global.get $s))
  (export "alias" (global $v))
  (func (export "read") (result i32) (global.get $v)))
(assert_return (invoke "read") (i32.const 16))
(register "relay")

(module
  (global $seed (import "relay" "copy") i32)
  (global $v (import "relay" "alias") (mut i32))
  (func (export "add") (result i32)
    (global.set $v (i32.add (global.get $v) (global.get $seed)))
    (global.get $v)))
(assert_return (invoke "add") (i32.const 23))

(module
  (global $v (import "owner" "value") (mut i32))
  (func (export "read") (result i32) (global.get $v)))
(assert_return (invoke "read") (i32.const 23))

(assert_unlinkable
  (module (global (import "owner" "value") i32))
  "incompatible import type")
(assert_unlinkable
  (module (global (import "owner" "seed") i64))
  "incompatible import type")

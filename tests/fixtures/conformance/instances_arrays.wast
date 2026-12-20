;; Initialization, exceptions and independent storage across instances.
(module definition $M
  (type $bytes (array (mut i8)))
  (tag $value (param i32))
  (global $buf (ref $bytes) (array.new_default $bytes (i32.const 2)))
  (data $data "\0a\20")
  (func (export "init") (param $src i32)
    (array.init_data $bytes $data (global.get $buf)
      (i32.const 0) (local.get $src) (i32.const 2)))
  (func (export "first") (result i32)
    (block $caught (result i32)
      (try_table (catch $value $caught)
        (throw $value (array.get_u $bytes (global.get $buf) (i32.const 0))))
      unreachable)))
(module instance $a $M)
(module instance $b $M)
(assert_return (invoke $a "init" (i32.const 0)))
(assert_return (invoke $a "first") (i32.const 10))
(assert_trap (invoke $a "init" (i32.const 1)) "out of bounds memory access")
(assert_return (invoke $a "first") (i32.const 10))
(assert_return (invoke $b "first") (i32.const 0))

(module
  (type $pair (struct (field i64) (field $"v\u{61}lue" i32)))
  (func (export "field") (result i32)
    (struct.get $pair $value (struct.new $pair (i64.const 1) (i32.const 42)))))
(assert_return (invoke "field") (i32.const 42))

;; A bulk move must preserve the original source in both directions.
(module
  (type $a (array (mut i32)))
  (func (export "shift") (result i32 i32 i32)
    (local $v (ref null $a))
    (local.set $v (array.new_fixed $a 4 (i32.const 1) (i32.const 2) (i32.const 3) (i32.const 4)))
    (array.copy $a $a (local.get $v) (i32.const 1) (local.get $v) (i32.const 0) (i32.const 3))
    (array.copy $a $a (local.get $v) (i32.const 0) (local.get $v) (i32.const 1) (i32.const 3))
    (array.fill $a (local.get $v) (i32.const 2) (i32.const 42) (i32.const 2))
    (array.fill $a (local.get $v) (i32.const 4) (i32.const 9) (i32.const 0))
    (array.get $a (local.get $v) (i32.const 0))
    (array.get $a (local.get $v) (i32.const 1))
    (array.get $a (local.get $v) (i32.const 3))))
(assert_return (invoke "shift") (i32.const 1) (i32.const 2) (i32.const 42))

;; A second registration replaces only matching names in that namespace.
(module
  (func (export "a") (result i32) i32.const 5)
  (func (export "b") (result i32) i32.const 6))
(register "provider")
(register "untouched")
(module (func (export "a") (result i32) i32.const 17))
(register "provider")
(module
  (import "provider" "a" (func $a (result i32)))
  (import "provider" "b" (func $b (result i32)))
  (import "untouched" "a" (func $orig (result i32)))
  (func (export "read") (result i32 i32 i32) call $a call $b call $orig))
(assert_return (invoke "read") (i32.const 17) (i32.const 6) (i32.const 5))

;; Reordered exports and a new name must not overwrite an adjacent namespace.
(module
  (func (export "b") (result i32) i32.const 12)
  (func (export "a") (result i32) i32.const 11)
  (func (export "c") (result i32) i32.const 13))
(register "provider")
(module
  (import "provider" "a" (func $a (result i32)))
  (import "provider" "b" (func $b (result i32)))
  (import "provider" "c" (func $c (result i32)))
  (import "untouched" "a" (func $orig (result i32)))
  (func (export "check") (result i32 i32 i32 i32) call $a call $b call $c call $orig))
(assert_return (invoke "check") (i32.const 11) (i32.const 12) (i32.const 13) (i32.const 5))

;; The same i8 type can have small and paged backing storage.
(module
  (type $b (array (mut i8)))
  (data $d "\01\ff\03\04")
  (global $v (ref $b) (array.new_default $b (i32.const 8200)))
  (func (export "bytes") (result i32 i32 i32 i32)
    (local $tiny (ref null $b))
    (local.set $tiny (array.new_fixed $b 3 (i32.const 7) (i32.const 8) (i32.const 9)))
    (array.init_data $b $d (global.get $v) (i32.const 4094) (i32.const 0) (i32.const 4))
    (array.copy $b $b (global.get $v) (i32.const 4095) (global.get $v) (i32.const 4094) (i32.const 4))
    (array.copy $b $b (global.get $v) (i32.const 8191) (local.get $tiny) (i32.const 0) (i32.const 3))
    (array.copy $b $b (local.get $tiny) (i32.const 0) (global.get $v) (i32.const 4095) (i32.const 3))
    (array.fill $b (global.get $v) (i32.const 8192) (i32.const 256) (i32.const 8))
    (array.get_s $b (local.get $tiny) (i32.const 1))
    (array.get_u $b (global.get $v) (i32.const 4098))
    (array.get_u $b (global.get $v) (i32.const 8191))
    (array.get_u $b (global.get $v) (i32.const 8192))))
(assert_return (invoke "bytes") (i32.const -1) (i32.const 4) (i32.const 7) (i32.const 0))

(module
  (type $b (array (mut i8)))
  (data $d "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
           "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef!")
  (func (export "data") (result i32 i32)
    (local $v (ref null $b))
    (local.set $v (array.new_data $b $d (i32.const 1) (i32.const 128)))
    (array.get_u $b (local.get $v) (i32.const 0))
    (array.get_u $b (local.get $v) (i32.const 127))))
(assert_return (invoke "data") (i32.const 49) (i32.const 33))

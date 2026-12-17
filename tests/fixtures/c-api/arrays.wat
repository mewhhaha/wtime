(module
  (type $bytes (array (mut i8)))
  (type $words (array (mut i16)))
  (type $wide (array (mut i64)))
  (type $box (array (mut arrayref)))

  (func (export "pack") (param i32) (result i32)
    (array.get_s $bytes
      (array.new_fixed $bytes 3 (i32.const 1) (i32.const 255) (i32.const 4))
      (local.get 0)))

  (func (export "word") (param i32) (result i32)
    (local $v (ref null $words))
    (local.set $v (array.new $words (i32.const 0x1234abcd) (i32.const 4)))
    (array.set $words (local.get $v) (i32.const 2) (i32.const -1))
    (array.get_u $words (local.get $v) (local.get 0)))

  (func (export "wide") (param i32) (result i64)
    (local $v (ref null $wide))
    (local.set $v (array.new_default $wide (i32.const 2)))
    (array.set $wide (local.get $v) (local.get 0) (i64.const 0x8000000000000001))
    (array.get $wide (local.get $v) (i32.const 1)))

  (func (export "box") (param i32) (result i32)
    (local $v (ref null $box))
    (local.set $v (array.new_default $box (i32.const 2)))
    (array.set $box (local.get $v) (i32.const 1) (array.new_default $words (i32.const 31)))
    (array.len (array.get $box (local.get $v) (local.get 0))))

  (func (export "distinct") (param i32) (result i32)
    (ref.eq (array.new_default $wide (local.get 0)) (array.new_default $wide (local.get 0))))
)

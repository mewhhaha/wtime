;; Module-local type indices differ. Equal groups and corresponding members
;; must still match. Different members of one group stay distinct.
(module
  (rec
    (type $left (func))
    (type $right (func)))
  (tag (export "event") (type $left))
  (global (export "node") (ref null $left) (ref.null $left))
)
(register "producer")
(module
  (type (array i8))
  (rec
    (type $first (func))
    (type $second (func)))
  (tag (import "producer" "event") (type $first))
  (global (import "producer" "node") (ref null $first))
)
(assert_unlinkable
  (module
    (rec (type $first (func)) (type $second (func)))
    (tag (import "producer" "event") (type $second)))
  "incompatible import type")
(assert_unlinkable
  (module (func (import "spectest" "print_i32") (param i64)))
  "incompatible import type")
(assert_unlinkable
  (module (table (import "spectest" "table") i64 10 funcref))
  "incompatible import type")

(module
  (type $a (sub (struct (field i32))))
  (type $b (sub (struct (field i32))))
  (type $c (sub $a (struct (field i32 i32))))
  (func (export "cast") (result i32)
    (ref.test (ref $b) (struct.new_default $c)))
  (func (export "roundtrip") (result i32)
    (i31.get_u (ref.cast (ref i31)
      (any.convert_extern (extern.convert_any (ref.i31 (i32.const 77)))))))
)
(assert_return (invoke "cast") (i32.const 1))
(assert_return (invoke "roundtrip") (i32.const 77))
(assert_invalid
  (module
    (func (param anyref) (result (ref i31))
      (br_on_cast 0 anyref i31ref (local.get 0)) unreachable))
  "type mismatch")

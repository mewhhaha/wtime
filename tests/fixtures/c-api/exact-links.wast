(module
  (type $a (sub (struct)))
  (type $b (sub final $a (struct)))
  (global (export "a") (ref (exact $a)) (struct.new $a))
  (global (export "b") (ref (exact $b)) (struct.new $b))
  (global (export "wide") (ref $a) (struct.new $a))
  (global (export "mutable") (mut (ref null (exact $a))) (ref.null none))
  (table (export "table") 1 (ref null (exact $a))))
(register "p")
(module
  (type $dummy (array i32))
  (type $a (sub (struct)))
  (import "p" "a" (global (ref (exact $a))))
  (import "p" "b" (global (ref $a)))
  (import "p" "mutable" (global (mut (ref null (exact $a)))))
  (import "p" "table" (table 1 (ref null (exact $a)))))
(assert_unlinkable
  (module
    (type $a (sub (struct)))
    (import "p" "wide" (global (ref (exact $a)))))
  "incompatible import type")
(assert_unlinkable
  (module
    (type $a (sub (struct)))
    (import "p" "b" (global (ref (exact $a)))))
  "incompatible import type")
(assert_unlinkable
  (module
    (type $a (sub (struct)))
    (import "p" "mutable" (global (mut (ref null $a)))))
  "incompatible import type")
(assert_unlinkable
  (module
    (type $a (sub (struct)))
    (import "p" "table" (table 1 (ref null $a))))
  "incompatible import type")
(assert_unlinkable
  (module
    (type $a (sub (struct (field i64))))
    (import "p" "table" (table 1 (ref null (exact $a)))))
  "incompatible import type")

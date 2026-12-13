;; Cold and cached callers share a helper. Falling back for a host import
;; must neither replay a store nor discard the helper used by another export.
(module $counter
  (import "spectest" "memory" (memory 1 2))
  (import "spectest" "print_i32" (func $print (param i32)))
  (func $bump (export "bump") (result i32)
    (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 1)))
    (i32.load (i32.const 0)))
  (func (export "report") (call $print (call $bump)))
  (func (export "add") (param i32) (result i32)
    (i32.add (call $bump) (local.get 0)))
  (func (export "fault") (result i32)
    (i32.add (call $bump) (i32.load (i32.const 65535)))))
(assert_return (invoke $counter "report"))
(assert_return (invoke $counter "add" (i32.const 40)) (i32.const 42))
(assert_trap (invoke $counter "fault") "out of bounds memory access")
(assert_return (invoke $counter "bump") (i32.const 4))
(assert_return (invoke $counter "report"))
(assert_return (invoke $counter "add" (i32.const 10)) (i32.const 16))

;; Function indices restart in a second module. Its start function and
;; exported wrapper must use that module's helper and leave the first intact.
(module
  (func $inc (param i32) (result i32) (i32.add (local.get 0) (i32.const 2)))
  (func $init (drop (call $inc (i32.const 0))))
  (start $init)
  (func (export "add") (param i32) (result i32) (call $inc (local.get 0))))
(assert_return (invoke "add" (i32.const 7)) (i32.const 9))
(assert_return (invoke $counter "add" (i32.const 7)) (i32.const 14))

;; A host-calling function with a closed inner loop. Check both exit
;; branches and leave an operand below the block on the caller's stack.
(module $loops
  (import "spectest" "print_i32" (func $print (param i32)))
  (memory 1)
  (func (export "sum") (param $bound i32) (result i32)
    (local $i i32) (local $total i32)
    (call $print (local.get $bound))
    i32.const 5
    (block $done (loop $again
      (br_if $done (i32.ge_u (local.get $i) (local.get $bound)))
      (br_if $done (i32.eq (local.get $i) (i32.const 10)))
      (local.set $total (i32.add (local.get $total) (local.get $i)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $again)))
    local.get $total
    i32.add)
  (func (export "fault")
    (local $i i32)
    (call $print (i32.const 0))
    (block (loop $again
      (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 1)))
      (drop (i32.load8_u (i32.add (i32.const 65534) (local.get $i))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $again))))
  (func (export "count") (result i32) (i32.load (i32.const 0))))
(assert_return (invoke $loops "sum" (i32.const 0)) (i32.const 5))
(assert_return (invoke $loops "sum" (i32.const 6)) (i32.const 20))
(assert_return (invoke $loops "sum" (i32.const 100)) (i32.const 50))
(assert_trap (invoke $loops "fault") "out of bounds memory access")
(assert_return (invoke $loops "count") (i32.const 3))

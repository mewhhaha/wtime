;; Echo the complete Fetch request frame after a per-instance counter.
;; The response header is "x-dd: ok". There is no optional deallocator.
(module
  (memory (export "memory") 1 4)
  (global $calls (mut i32) (i32.const 0))
  (data (i32.const 4) "\01\00\00\00")
  (data (i32.const 12) "\04\00\00\00\02\00\00\00x-ddok")
  (func (export "dd_alloc") (param i32) (result i32) (i32.const 32768))
  (func (export "dd_fetch") (param $ptr i32) (param $len i32) (result i64)
    (local $initial i32)
    (local.set $initial (i32.load8_u offset=16 (local.get $ptr)))
    ;; GROW returns the previous number of pages, or -1 on rejection.
    (if (i32.eq (local.get $initial) (i32.const 71))
      (then
        (i32.store (i32.const 0) (i32.const 200))
        (i32.store (i32.const 8) (i32.const 4))
        (i32.store (i32.const 26) (memory.grow (i32.const 1)))
        (return (i64.const 128849018880))))
    ;; Tests use TRAP and INVALID to exercise the two error paths.
    (if (i32.eq (local.get $initial) (i32.const 84)) (then unreachable))
    (i32.store (i32.const 0)
      (select (i32.const 600) (i32.const 201) (i32.eq (local.get $initial) (i32.const 73))))
    (i32.store (i32.const 8) (i32.add (local.get $len) (i32.const 4)))
    (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
    (i32.store (i32.const 26) (global.get $calls))
    (memory.copy (i32.const 30) (local.get $ptr) (local.get $len))
    (i64.shl (i64.extend_i32_u (i32.add (local.get $len) (i32.const 30))) (i64.const 32))))

;; The notifier can start before its peer. It must yield inside the loop
;; and resume with the previous operands and locals intact.
(module $shared (memory (export "data") 1 1 shared))
(thread $notifier (shared (module $shared))
  (register "mem" $shared)
  (module
    (import "mem" "data" (memory 1 1 shared))
    (func (export "signal") (result i32) (local $saved i32)
      (local.set $saved (i32.const 5))
      (i32.const 37)
      (loop $again
        (br_if $again (i32.eqz (memory.atomic.notify (i32.const 8) (i32.const 1)))))
      (local.get $saved)
      i32.add))
  (assert_return (invoke "signal") (i32.const 42)))
(thread $listener (shared (module $shared))
  (register "mem" $shared)
  (module
    (import "mem" "data" (memory 1 1 shared))
    (func $wait (result i32)
      (memory.atomic.wait64 (i32.const 8) (i64.const 0) (i64.const -1)))
    (func (export "listen") (result i32)
      (i32.add (i32.const 7) (call $wait)))
    (func (export "expire") (result i32)
      (memory.atomic.wait32 (i32.const 0) (i32.const 0) (i64.const 1000000))))
  (assert_return (invoke "listen") (i32.const 7))
  (assert_return (invoke "expire") (i32.const 2)))
(wait $notifier)
;; The script implicitly joins the listener.

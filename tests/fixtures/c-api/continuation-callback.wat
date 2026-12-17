(module
  (type $step (func (param i32) (result i32)))
  (type $inner (cont $step))
  (type $work (func (param (ref $inner) (ref $step) i32) (result i32)))
  (type $outer (cont $work))
  (import "host" "add_bias" (func $bias (type $step)))
  (global $saved (mut (ref null $inner)) (ref.null $inner))
  (elem declare func $bias $worker)
  (func $worker (type $work)
    (call_ref $step (resume $inner (local.get 2) (local.get 0)) (local.get 1)))
  (func (export "bind")
    ;; The same host function is a start target and a bound function reference.
    (global.set $saved (cont.bind $outer $inner
      (cont.new $inner (ref.func $bias)) (ref.func $bias)
      (cont.new $outer (ref.func $worker)))))
  (func (export "finish") (param i32) (result i32)
    (resume $inner (local.get 0) (global.get $saved))))

(module
  (type $box (struct (field i32)))
  (type $bytes (array (mut i8)))
  (type $worker-fn (func (param (ref $box)) (result i32)))
  (type $worker-k (cont $worker-fn))
  (type $resume-fn (func (param v128 (ref $box)) (result i32)))
  (type $resume-k (cont $resume-fn))
  (type $ready (func (result i32)))
  (type $bound (cont $ready))
  (tag $pause (result v128 (ref $box)))
  (global $saved (mut (ref null $resume-k)) (ref.null $resume-k))
  (global $pending (mut (ref null $bound)) (ref.null $bound))
  (global $scratch (mut (ref null $bytes)) (ref.null $bytes))

  ;; Exceed the initial heap with only one live array. Repeated collections
  ;; reuse the space previously occupied by the two boxes.
  (func $churn (export "collect") (local $i i32)
    (loop $again
      (global.set $scratch (array.new_default $bytes (i32.const 64000)))
      (br_if $again (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 300)))))

  (func $worker (type $worker-fn) (local $vec v128) (local $reply (ref $box))
    (suspend $pause)
    local.set $reply
    local.set $vec
    (call $churn)
    (if (i32.ne (i32x4.extract_lane 2 (local.get $vec)) (i32.const 333)) (then unreachable))
    (i32.add (struct.get $box 0 (local.get 0)) (struct.get $box 0 (local.get $reply))))
  (elem declare func $worker)

  (func (export "park") (param i32)
    (global.set $scratch (array.new_default $bytes (i32.const 64000)))
    (block $handle (result (ref $resume-k))
      (resume $worker-k (on $pause $handle) (struct.new $box (local.get 0))
        (cont.new $worker-k (ref.func $worker)))
      unreachable)
    global.set $saved)

  (func (export "bind") (param i32)
    (global.set $pending
      (cont.bind $worker-k $bound (struct.new $box (local.get 0))
        (cont.bind $resume-k $worker-k (v128.const i32x4 111 222 333 444) (global.get $saved)))))

  (func (export "finish") (result i32)
    (resume $bound (global.get $pending))))

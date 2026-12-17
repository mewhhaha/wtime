(module
  (type $item (struct (field i32)))
  (type $action (func (param i32)))
  (global $sink (mut (ref null $item)) (ref.null $item))
  (table 1 funcref)
  (elem (i32.const 0) $churn)
  (func $churn (type $action) (param $n i32)
    (loop $again
      (global.set $sink (struct.new $item (local.get $n)))
      (br_if $again (local.tee $n (i32.sub (local.get $n) (i32.const 1))))))
  (func $nested (param i32)
    (call_indirect (type $action) (local.get 0) (i32.const 0)))
  (func $intermediate (param i32)
    (return_call $wider (local.get 0) (v128.const i64x2 33 44)))
  (func $wider (param i32 v128)
    (call $nested (local.get 0)))
  (func (export "run") (param $n i32) (result i32)
    (local $v v128) (local $keep (ref null $item))
    (local.set $keep (struct.new $item (local.get $n)))
    ;; One reference has no local or global copy. A two-word vector
    ;; and the argument are above it in the suspended caller.
    (struct.new $item (i32.add (local.get $n) (i32.const 7)))
    (v128.const i64x2 37 -42)
    (call $intermediate (local.get $n))
    local.set $v
    struct.get $item 0
    local.get $keep struct.get $item 0 i32.add
    local.get $v i32x4.extract_lane 0 i32.add))

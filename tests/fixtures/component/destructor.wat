(module
  (global $last (mut i32) (i32.const 0))
  (func (export "destroy") (param i32)
    (global.set $last (local.get 0)))
  (func (export "last") (result i32) (global.get $last)))

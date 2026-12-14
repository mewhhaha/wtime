(module
  (memory (export "memory") 1 4)
  (global $n (mut i32) (i32.const 5))
  (func (export "next") (result i32)
    (global.set $n (i32.add (global.get $n) (i32.const 1)))
    (global.get $n))
  (func (export "grow") (result i32) (memory.grow (i32.const 1))))

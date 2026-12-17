(module
  (memory (export "memory") 1 8)
  (func (export "grow") (result i32) (memory.grow (i32.const 7))))

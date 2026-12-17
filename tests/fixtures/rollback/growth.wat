(module
  (import "m" "mem" (memory 17))
  (import "m" "t" (table 1 funcref))
  (memory 1)
  (table 8 funcref)
  (data (memory 1) (i32.const 0) "private")
  (data (memory 0) (i32.const 65536) "imported")
  (func $init
    (drop (table.grow 0 (ref.null func) (i32.const 2)))
    (drop (memory.grow 0 (i32.const 1)))
    unreachable)
  (start $init))

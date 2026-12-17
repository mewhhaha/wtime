(module
  (memory 3 4097 (pagesize 1))
  (data (i32.const 2) "x")
  (func (export "_start")
    i32.const 1 memory.grow i32.const 3 i32.ne if unreachable end
    i32.const 2 i32.load8_u i32.const 120 i32.ne if unreachable end
    i32.const 3 i32.load8_u if unreachable end
    i32.const 4093 memory.grow i32.const 4 i32.ne if unreachable end
    i32.const 4096 i32.const 7 i32.store8
    i32.const 1 memory.grow i32.const -1 i32.ne if unreachable end
    i32.const 4097 i32.load8_u drop))

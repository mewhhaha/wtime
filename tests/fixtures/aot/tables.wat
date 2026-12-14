(module
  (type $answer (func (result i32)))
  (memory 1 2)
  (memory $wide i64 1 2)
  (table 1 4 funcref)
  (global $vector (mut v128) (v128.const i64x2 11 22))
  (global $neighbor i64 (i64.const 42))
  (data (memory $wide) (i64.const 34) "A")
  (data $d "B")
  (elem $e func $a)
  (func $a (type $answer) i32.const 5)
  (func (export "_start") (result i32)
    global.get $vector i64x2.extract_lane 1 i64.const 22 i64.ne if unreachable end
    global.get $vector i64.const 77 i64x2.replace_lane 1 global.set $vector
    global.get $vector i64x2.extract_lane 0 i64.const 11 i64.ne if unreachable end
    global.get $vector i64x2.extract_lane 1 i64.const 77 i64.ne if unreachable end
    global.get $neighbor i64.const 42 i64.ne if unreachable end
    i64.const 1 memory.grow $wide i64.const 1 i64.ne if unreachable end
    i64.const 65536 i32.const 0 i32.const 1 memory.init $wide $d
    data.drop $d
    i64.const 35 i64.const 65536 i64.const 1 memory.copy $wide $wide
    i32.const 0 i64.const 34 i32.const 2 memory.copy 0 $wide
    ref.null func i32.const 3 table.grow 0 i32.const 1 i32.ne if unreachable end
    i32.const 0 i32.const 0 i32.const 1 table.init 0 $e
    elem.drop $e
    i32.const 1 i32.const 0 i32.const 1 table.copy 0 0
    i32.const 0 i32.load8_u
    i32.const 1 i32.load8_u i32.add
    i32.const 1 call_indirect (type $answer) i32.add
    i32.const 119 i32.sub))

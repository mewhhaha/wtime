(module
  (func $double (param i32) (result i32)
    local.get 0 i32.const 2 i32.mul)
  (func (export "_start") (local $saved i32) (local $pair v128)
    ;; Keep a vector and a noncommutative expression live across a spill,
    ;; a call and a conditional. The scalar result is 50 - (1+...+8+18).
    v128.const i32x4 1 2 3 4 local.tee $pair
    i32.const 50 i32.const 1 i32.const 2 i32.const 3 i32.const 4
    i32.const 5 i32.const 6 i32.const 7 i32.const 8 i32.const 9
    call $double
    i32.add i32.add i32.add i32.add i32.add i32.add i32.add i32.add
    i32.sub local.tee $saved
    i32.const -4 i32.ne if unreachable end
    local.get $pair v128.xor v128.any_true if unreachable end
    i64.const 9 i64.const 5 i64.const 2 i64.rotl i64.sub
    i64.const -11 i64.ne if unreachable end
    local.get $saved i32.const 2 i32.div_s i32.const -2 i32.ne if unreachable end))

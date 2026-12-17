(module
  (memory 1)
  (global $mode (mut i64) (i64.const 0))
  (table 1 funcref)
  (type $binary (func (param i32 i32) (result i32)))
  (elem (i32.const 0) $guarded)
  (func $guarded (type $binary) (local i64)
    block
      loop
        global.get $mode local.set 2
        loop
          local.get 2 i64.eqz br_if 2
          local.get 0 local.get 1 i32.sub local.set 0
          br 2
        end
      end
    end
    local.get 0)
  (func $combine (param i32 i32 i32) (result i32)
    local.get 0 local.get 1 i32.sub local.get 2 i32.add)
  (func $double (param i32) (result i32)
    local.get 0 i32.const 2 i32.mul)
  (func (export "_start") (local $saved i32) (local $pair v128)
    ;; Re-read a mutable global on every fast entry, including calls
    ;; through the stack adapter. Keep another value below the arguments.
    i32.const 99 i32.const 24 i32.const 3 call $guarded
    i32.const 24 i32.ne if unreachable end
    i64.const 1 global.set $mode
    i32.const 24 i32.const 3 call $guarded
    i32.const 21 i32.ne if unreachable end
    i64.const 0 global.set $mode
    i32.const 24 i32.const 3 i32.const 0 call_indirect (type $binary)
    i32.const 24 i32.ne if unreachable end
    i32.const 99 i32.ne if unreachable end

    ;; One argument on the stack, two in registers. Older values survive
    ;; a nonzero register offset and overlapping argument moves.
    i32.const 12 block end i32.const 5 i32.const 6 call $combine
    i32.const 13 i32.ne if unreachable end
    i32.const 4 i32.const 12 i32.const 5 i32.const 6 call $combine
    i32.sub i32.const -9 i32.ne if unreachable end

    ;; Unaligned access, signed extension and overlapping 16-byte chunks
    ;; with an odd remainder ending at the last byte of linear memory.
    i32.const 65496 local.tee $saved i32.const 255 i32.const 40 memory.fill
    local.get $saved i32.const 0x12345678 i32.store offset=1
    local.get $saved i32.load offset=1
    local.get $saved i32.load8_s i32.add i32.const 0x12345677 i32.ne if unreachable end
    i32.const 65499 local.get $saved i32.const 37 memory.copy
    local.get $saved i32.const 65499 i32.const 37 memory.copy
    local.get $saved i32.load offset=1 i32.const 0x12345678 i32.ne if unreachable end
    i32.const 65535 i32.load8_u i32.const 255 i32.ne if unreachable end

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

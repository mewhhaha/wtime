;; The locked simd_memory-multi script has no invocations. Check that the
;; descriptor selected by each access agrees with the exported memory.
(module
  (memory (export "first") 1 1)
  (memory (export "second") 1 2)
  (data (memory 0) (i32.const 0) "\09")
  (data (memory 1) (i32.const 0) "\11")
  (data $d "\33")
  (func (export "write") (param v128)
    (v128.store8_lane 1 2 (i32.const 1) (local.get 0))
    (memory.init 1 $d (i32.const 2) (i32.const 0) (i32.const 1))
    (memory.fill 1 (i32.const 3) (i32.const 68) (i32.const 1))
    (memory.copy 0 1 (i32.const 8) (i32.const 0) (i32.const 4)))
  (func (export "read") (result v128)
    (v128.load8_lane 1 15 (i32.const 1) (v128.load 0 (i32.const 0))))
  (func (export "grow") (result i32 i32 i32)
    (memory.grow 1 (i32.const 1)) (memory.size 0) (memory.size 1))
  (func (export "tail") (result i32)
    (i32.store8 1 (i32.const 131071) (i32.const 23))
    (i32.load8_u 1 (i32.const 131071))))
(assert_return (invoke "write" (v128.const i32x4 0x00220000 0 0 0)))
(assert_return (invoke "read") (v128.const i32x4 9 0 0x44332211 0x22000000))
(assert_trap (invoke "tail") "out of bounds memory access")
(assert_return (invoke "grow") (i32.const 1) (i32.const 1) (i32.const 2))
(assert_return (invoke "tail") (i32.const 23))
(assert_return (invoke "grow") (i32.const -1) (i32.const 1) (i32.const 2))

;; Overflow both XMM register sequences with a scalar before a vector.
;; Flat export buffers are packed, but spills must be 16-byte aligned.
(module
  (func $id (export "spill")
    (param i64 v128 f64 v128 f64 v128 f64 v128 f64 f32 v128 i32)
    (result i64 v128 f64 v128 f64 v128 f64 v128 f64 f32 v128 i32)
    local.get 0 local.get 1 local.get 2 local.get 3 local.get 4 local.get 5
    local.get 6 local.get 7 local.get 8 local.get 9 local.get 10 local.get 11)
  (type $pair (func (param v128 i32) (result v128 i32)))
  (func (export "pair") (param v128 i32) (result v128 i32)
    local.get 0 local.get 1
    block (type $pair)
      v128.const i32x4 1 2 3 4 drop
      br 0
    end))
(assert_return
  (invoke "spill" (i64.const -1) (v128.const i64x2 1 -2) (f64.const -0)
    (v128.const i64x2 3 -4) (f64.const 2) (v128.const i64x2 5 -6)
    (f64.const 3) (v128.const i64x2 7 -8) (f64.const 4)
    (f32.const 5) (v128.const i64x2 -9 10) (i32.const 11))
  (i64.const -1) (v128.const i64x2 1 -2) (f64.const -0)
  (v128.const i64x2 3 -4) (f64.const 2) (v128.const i64x2 5 -6)
  (f64.const 3) (v128.const i64x2 7 -8) (f64.const 4)
  (f32.const 5) (v128.const i64x2 -9 10) (i32.const 11))
(assert_return (invoke "pair" (v128.const i64x2 -100 231) (i32.const 3))
  (v128.const i64x2 -100 231) (i32.const 3))

;; The locked truncation script only declares its exports.
(module
  (func (export "f32-s") (param v128) (result v128)
    (i32x4.relaxed_trunc_f32x4_s (local.get 0)))
  (func (export "f32-u") (param v128) (result v128)
    (i32x4.relaxed_trunc_f32x4_u (local.get 0)))
  (func (export "f64-s") (param v128) (result v128)
    (i32x4.relaxed_trunc_f64x2_s_zero (local.get 0)))
  (func (export "f64-u") (param v128) (result v128)
    (i32x4.relaxed_trunc_f64x2_u_zero (local.get 0))))
(assert_return (invoke "f32-s" (v128.const f32x4 -1.5 2.5 3.75 -4.25))
  (v128.const i32x4 -1 2 3 -4))
(assert_return (invoke "f32-u" (v128.const f32x4 1.5 2.5 3.75 2147483648))
  (v128.const i32x4 1 2 3 2147483648))
(assert_return (invoke "f64-s" (v128.const f64x2 -2147483647.9 2147483647.9))
  (v128.const i32x4 -2147483647 2147483647 0 0))
(assert_return (invoke "f64-u" (v128.const f64x2 4294967295.9 1.5))
  (v128.const i32x4 4294967295 1 0 0))

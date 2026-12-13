;; Comprehensive Core 3.0 + Phase 3-5 conformance suite for Goose wtime

(module
  (memory 1 4)
  (table 4 8 funcref)
  (global $g (mut i32) (i32.const 10))

  (func (export "i32_arith") (param $a i32) (param $b i32) (result i32)
    (i32.add
      (i32.mul (local.get $a) (local.get $b))
      (i32.sub (local.get $a) (local.get $b))))

  (func (export "i32_div_s") (param i32 i32) (result i32)
    (i32.div_s (local.get 0) (local.get 1)))

  (func (export "i64_mul") (param i64 i64) (result i64)
    (i64.mul (local.get 0) (local.get 1)))

  (func (export "f64_ops") (param f64 f64) (result f64)
    (f64.add (f64.sqrt (local.get 0)) (f64.abs (local.get 1))))

  (func (export "sign_ext") (param i32) (result i32)
    (i32.extend8_s (local.get 0)))

  (func (export "sat_trunc") (param f64) (result i32)
    (i32.trunc_sat_f64_s (local.get 0)))

  (func (export "loop_sum") (param $n i32) (result i32)
    (local $acc i32)
    (block $done
      (loop $lp
        (br_if $done (i32.le_s (local.get $n) (i32.const 0)))
        (local.set $acc (i32.add (local.get $acc) (local.get $n)))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (br $lp)))
    (local.get $acc))

  (func $fact_tail (param $n i64) (param $acc i64) (result i64)
    (if (result i64) (i64.le_s (local.get $n) (i64.const 1))
      (then (local.get $acc))
      (else (return_call $fact_tail
        (i64.sub (local.get $n) (i64.const 1))
        (i64.mul (local.get $acc) (local.get $n))))))

  (func (export "fact") (param i64) (result i64)
    (call $fact_tail (local.get 0) (i64.const 1)))

  (func (export "mem_bulk") (result i32)
    (memory.fill (i32.const 0) (i32.const 7) (i32.const 16))
    (memory.copy (i32.const 32) (i32.const 0) (i32.const 16))
    (i32.add (i32.load8_u (i32.const 32)) (i32.load8_u (i32.const 47))))

  (func (export "global_inc") (result i32)
    (global.set $g (i32.add (global.get $g) (i32.const 1)))
    (global.get $g))

  (func (export "wide_add") (param i64 i64 i64 i64) (result i64 i64)
    (local.get 0)
    (local.get 1)
    (local.get 2)
    (local.get 3)
    i64.add128)

  (func (export "trap_oob") (result i32)
    (i32.load (i32.const 65536)))
)

(assert_return (invoke "i32_arith" (i32.const 7) (i32.const 5)) (i32.const 37))
(assert_return (invoke "i32_div_s" (i32.const -7) (i32.const 2)) (i32.const -3))
(assert_trap (invoke "i32_div_s" (i32.const 1) (i32.const 0)) "integer divide by zero")
(assert_trap (invoke "i32_div_s" (i32.const -2147483648) (i32.const -1)) "integer overflow")
(assert_return (invoke "i64_mul" (i64.const 1000000) (i64.const 1000000)) (i64.const 1000000000000))
(assert_return (invoke "f64_ops" (f64.const 9.0) (f64.const -2.5)) (f64.const 5.5))
(assert_return (invoke "sign_ext" (i32.const 255)) (i32.const -1))
(assert_return (invoke "sat_trunc" (f64.const 1e30)) (i32.const 2147483647))
(assert_return (invoke "sat_trunc" (f64.const nan)) (i32.const 0))
(assert_return (invoke "loop_sum" (i32.const 100)) (i32.const 5050))
(assert_return (invoke "fact" (i64.const 10)) (i64.const 3628800))
(assert_return (invoke "mem_bulk") (i32.const 14))
(assert_return (invoke "global_inc") (i32.const 11))
(assert_return (invoke "global_inc") (i32.const 12))
(assert_return (invoke "wide_add" (i64.const -1) (i64.const 0) (i64.const 1) (i64.const 0)) (i64.const 0) (i64.const 1))
(assert_trap (invoke "trap_oob") "out of bounds memory access")

;; Cross-module registration and linking
(module
  (func (export "double") (param i32) (result i32)
    (i32.add (local.get 0) (local.get 0))))
(register "math_mod")

(module
  (import "math_mod" "double" (func $dbl (param i32) (result i32)))
  (func (export "quad") (param i32) (result i32)
    (call $dbl (call $dbl (local.get 0)))))
(assert_return (invoke "quad" (i32.const 11)) (i32.const 44))

;; Validation & binary malformation checks
(assert_invalid
  (module (func (result i32) (i64.const 0)))
  "type mismatch")

(assert_malformed
  (module binary "\00asm\02\00\00\00")
  "unknown binary version")

(assert_unlinkable
  (module (import "missing" "fn" (func)))
  "unknown import")

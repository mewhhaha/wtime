;; Based on the protocol cases in aarch64/tests_aarch64/cdylib_abi.rs.
(module
  (import "env" "cb" (func $cb (param i32) (result i32)))
  (memory (export "wtime:memory") 1 4)
  (global $g (export "g_mut") (mut i32) (i32.const 100))
  (global (export "g_neg") i32 (i32.const -5))
  (global (export "g_i64") (mut i64) (i64.const 0x1122334455667788))
  (func (export "wtime:allocate") (param i32) (result i32)
    global.get $g local.get 0 i32.add global.set $g global.get $g)
  (func (export "wtime:reset") (param i32) (result i32)
    local.get 0 global.set $g local.get 0 i32.const 1 i32.add)
  (func (export "wtime:finish_invocation") (result i32) global.get $g)
  (func (export "call_cb") (param i32) (result i32)
    global.get $g i32.const 1 i32.add global.set $g
    local.get 0 call $cb)
  (func (export "div_trap") (param i32) (result i32)
    i32.const 100 local.get 0 i32.div_s)
  (func (export "choose") (param i32) (result i32)
    block (result i32)
      i32.const 77
      block (result i32)
        i32.const 5 local.get 0 br_table 0 1 2
      end
      i32.add
    end
    i32.const 1 i32.add)
  (data $d "A")
  (func (export "init") (result i32)
    i32.const 0 i32.const 0 i32.const 1 memory.init $d
    data.drop $d i32.const 0 i32.load8_u)
  (func (export "load\00byte") (param i32) (result i32)
    local.get 0 i32.load8_u))

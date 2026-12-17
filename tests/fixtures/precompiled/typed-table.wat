(module
  (type $f (func (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (table 1 (ref null $f))
  (elem (table 0) (i32.const 0) (ref null $f) (ref.func $answer))
  (func $answer (type $f) i32.const 42)
  (func $read (result (ref null $f)) i32.const 0 table.get)
  (func (export "_start")
    call $read ref.as_non_null call_ref $f call $exit))

(module
  (type $bytes (array (mut i8)))
  (type $item (struct (field i32)))
  (tag $value (param v128 (ref $item)))
  (tag $empty)
  (global $scratch (mut (ref null $bytes)) (ref.null $bytes))
  (func $churn (local $i i32)
    ;; Fill another exception slab, then force multiple heap collections.
    (loop $again
      (block $caught
        (try_table (catch $empty $caught) (throw $empty)))
      (br_if $again (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 5000))))
    (local.set $i (i32.const 0))
    (loop $allocate
      (global.set $scratch (array.new_default $bytes (i32.const 64000)))
      (br_if $allocate (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 600)))))
  ;; The Wasm start section needs a walk boundary even before exports run.
  (start $churn)
  (func (export "oversized")
    (global.set $scratch (array.new_default $bytes (i32.const -1))))
  (func (export "_start")
    (global.set $scratch (array.new_default $bytes (i32.const 64000)))
    (block $payload (result v128 (ref $item))
      (try_table (catch $value $payload)
        (block $save (result exnref)
          (try_table (catch_all_ref $save)
            (throw $value (v128.const i64x2 33 44) (struct.new $item (i32.const 123))))
          unreachable)
        (call $churn)
        throw_ref)
      unreachable)
    struct.get $item 0
    i32.const 123 i32.ne if unreachable end
    i64x2.extract_lane 1
    i64.const 44 i64.ne if unreachable end))

(module
  (type $raise (func))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (tag $wrong (param i32 v128 i64))
  (tag $oops (param i32 v128 i64))
  (global $saved (mut exnref) (ref.null exn))
  (table 1 funcref)
  (elem (i32.const 0) $raise)
  (func $raise (type $raise)
    i32.const 11 v128.const i32x4 123 17 89 99 i64.const 14 throw $oops)
  (func $inner
    block $capture (result (ref exn))
      try_table (catch_all_ref $capture)
        i32.const 0 call_indirect (type $raise)
      end
      unreachable
    end
    global.set $saved)
  (func $rethrow global.get $saved throw_ref)
  (func (export "_start") (local i32)
    call $inner
    block $good (result i32 v128 i64)
      block $bad (result i32 v128 i64)
        try_table (catch $wrong $bad) (catch $oops $good)
          call $rethrow
        end
        unreachable
      end
      unreachable
    end
    i32.wrap_i64 local.set 0
    i32x4.extract_lane 1 i32.add local.get 0 i32.add call $exit))

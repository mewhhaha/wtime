(module
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (tag $oops (param i32))
  (func $bounce (param $v i32) (result i32)
    block $done (result i32)
      try_table (catch $oops $done)
        local.get $v throw $oops
      end
      unreachable
    end)
  (func (export "_start") (local $i i32)
    loop
      local.get $i call $bounce i32.const 1 i32.add local.tee $i
      i32.const 10000 i32.lt_u br_if 0
    end
    local.get $i i32.const 9958 i32.sub call $exit))

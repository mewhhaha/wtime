(module
  (type $box (struct (field i32)))
  (type $data (array (mut i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (tag $oops (param (ref $box)))
  (global $saved (mut exnref) (ref.null exn))
  (global $last (mut (ref null $data)) (ref.null $data))
  (func $keep
    block $save (result (ref $box) (ref exn))
      try_table (catch_ref $oops $save)
        i32.const 37 struct.new $box throw $oops
      end
      unreachable
    end
    global.set $saved drop)
  (func (export "_start") (local $i i32)
    i32.const 16384 array.new_default $data global.set $last
    call $keep
    loop
      local.get $i i32.const 16384 array.new $data global.set $last
      local.get $i i32.const 1 i32.add local.tee $i
      i32.const 1024 i32.lt_u br_if 0
    end
    block $caught (result (ref $box))
      try_table (catch $oops $caught)
        global.get $saved throw_ref
      end
      unreachable
    end
    struct.get $box 0
    global.get $last i32.const 0 array.get $data i32.const 1018 i32.sub
    i32.add call $exit))

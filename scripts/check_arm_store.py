"""Run original Store interruption and recovery assertions on Rust and Goose images."""
import argparse
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile

CASES = (
    ("wave2_runtime", "debug_info_emits_eh_frame_and_debug_line_and_executes"),
    ("store_suite", "host_import_preserves_callee_saved_xmm8_13_across_c_abi"),
    ("store_suite", "wide_dynamic_callbacks_keep_simd_words_and_recover_after_a_trap"),
    ("store_suite", "local_indirect_tail_calls_reuse_frames_and_stack_arguments"),
    ("store_suite", "snapshot_restore_preserves_grown_imports_without_replaying_start"),
    ("store_suite", "interrupt_finite_compute_and_reuse_store"),
    ("store_suite", "interrupt_handle_preempts_infinite_wasm_loop_and_recovers"),
    ("security_host_boundary", "epoch_interruption_preempts_live_native_loop_and_blocks_until_raised"),
    ("security_host_boundary", "stack_guard_overflow_recovers_with_single_frame_fault_pc_backtrace"),
    ("short_trap_guards", "short_guards_keep_the_first_trap_and_resume_cleanly"),
)


MANAGED = (
    "tail_argument_area_can_grow_on_each_trip_through_a_cycle",
    "reentrant_host_wasm_gc_stack_walking_and_cycles",
    "recoverable_gc_oom_and_bulk_i8_array_copy",
    "check_cross_module_exceptions",
    "generational_minor_gc_write_barriers_preserve_old_to_young_edges",
    "store_snapshot_roundtrips_gc_heap_funcrefs_globals_memory_and_weak_state",
    "callee_saved_gc_regs_relocate_across_calls_reentry_and_tail_calls",
    "edge_alloc_fold_stub_dedup_minor_root_skips_and_warm_restore",
    "single_local_gc_alloc_loop_and_spilled_folded_batch_survive_minor_gc",
    "minor_gc_preserves_nursery_headroom_for_large_array_alloc",
    "dynamic_array_traps_and_nullable_join_recover",
    "dynamic_array_segment_initializers_return_the_array_base",
    "store_snapshot_with_externs_roundtrips_host_payloads_and_weak_handles_across_engines",
)


def managed_modules(root):
    source = (root / "store_suite.rs").read_text()
    for name in MANAGED:
        start = source.index(f"fn {name}(")
        body = source[start:source.index("\n}", start)+2]
        wat, = re.findall(r'r#"(.*?)"#', body, re.S)
        # Keep the original calls, callbacks, collector config and checks.
        # The two runs consume the same WAT through different producers.
        if name == "check_cross_module_exceptions":
            body = f"fn {name}() {{" + body[body.index("{")+1:]
        body = re.sub(r'    let (?:r_wasm|wasm|wat) = [^;]*?r#".*?"#.*?;\n', '', body, count=1, flags=re.S)
        if name.startswith("store_snapshot_with_externs"):
            original = 'let mod_a = Module::new(&engine_a, &wasm).expect("compile");'
            assert original in body
            body = body.replace(original, f'let mod_a = load(&engine_a, "{name}");')
            yield name, body, wat
            continue
        var = "r_mod" if name.startswith("reentrant_") else "module"
        body, count = re.subn(rf'let {var} = Module::new.*?\.(?:unwrap|expect)\(.*?\);',
                             f'let {var} = load(&engine, "{name}");', body, count=1, flags=re.S)
        assert count == 1, name
        yield name, body, wat


def descriptor_case(root):
    source = (root / "store_suite.rs").read_text()
    start = source.index("fn custom_descriptors_gc_relocation_snapshot_and_feature_gate()")
    return source[start:source.index("\n}",start)+2]


def descriptor_guests(reference, folder):
    # The descriptor test constructs two binary modules, including a plain
    # type with the same physical layout as the described type.
    body = descriptor_case(reference / "tools/wtime-aot/host/tests")
    a = body[body.index("fn sec("):body.index("let mut cfg_off")]
    b = body[body.index("let mut plain_type_sec"):body.index("let plain_mod =")]
    with tempfile.TemporaryDirectory() as td:
        builder = Path(td) / "descriptor.rs"
        builder.write_text("fn main() {\n" + a + b +
                           'std::fs::write("described.wasm", wasm).unwrap();\n'
                           'std::fs::write("plain.wasm", plain_wasm).unwrap();\n}\n')
        subprocess.run(["rustc", "--edition=2024", builder, "-o", builder.with_suffix("")], check=True)
        subprocess.run([builder.with_suffix("")], cwd=folder, check=True)


def extra_managed(root):
    body = descriptor_case(root)
    for var, module, name in (("module","wasm","described"), ("plain_mod","plain_wasm","plain")):
        old = f"let {var} = Module::new(&engine, &{module}).expect("
        start = body.index(old)
        body = body[:start]+f'let {var} = load(&engine,"{name}");'+body[body.index(";",start)+1:]
    yield "described", body, ""
    yield "plain", "", ""
    yield "indirect_gc", """fn indirect_gc() {
        let engine = default_engine();
        let module = load(&engine, "indirect_gc");
        let mut store = Store::new(&engine,());
        let mut linker = Linker::new(&engine);
        linker.func_wrap("host", "collect", |mut c: Caller<'_, ()>| -> wtime_aot_host::Result<()> {
            c.gc(None)?;
            Ok(())
        }).unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let call = inst.get_typed_func::<(i32,i32),i32>(&mut store,"call").unwrap();
        for n in 0..12 {
            assert_eq!(call.call(&mut store,(n % 3, n*17)).unwrap(), n*17 + 27);
        }
    }""", r"""(module
        (type $sig (func))
        (type $cell (struct (field i32)))
        (import "host" "collect" (func $collect (type $sig)))
        (func $inner (type $sig) call $collect)
        (table 2 funcref)
        (elem (i32.const 0) $collect $inner)
        (func (export "call") (param i32 i32) (result i32) (local $saved (ref null $cell))
          (local.set $saved (struct.new $cell (local.get 1)))
          (struct.new $cell (i32.const 27))
          (if (i32.eq (local.get 0) (i32.const 2))
            (then (call_ref $sig (ref.func $collect)))
            (else (call_indirect (type $sig) (local.get 0))))
          struct.get $cell 0
          (struct.get $cell 0 (local.get $saved))
          i32.add))"""
    yield "indirect_subtype", """fn indirect_subtype() {
        let engine = default_engine();
        let module = load(&engine, "indirect_subtype");
        let mut store = Store::new(&engine,());
        let inst = Instance::new(&mut store,&module,&[]).unwrap();
        let call = inst.get_typed_func::<i32,i32>(&mut store,"call").unwrap();
        assert_eq!(call.call(&mut store,0).unwrap(),123);
        assert!(call.call(&mut store,1).is_err());
        assert_eq!(call.call(&mut store,2).unwrap(),456);
    }""", r"""(module
        (type $base (sub (func (result i32))))
        (type $child (sub final $base (func (result i32))))
        (type $other (func (result i32)))
        (func $a (type $child) (i32.const 123))
        (func $b (type $other) (i32.const 789))
        (func $c (type $base) (i32.const 456))
        (table 3 funcref)
        (elem (i32.const 0) $a $b $c)
        (func (export "call") (param i32) (result i32)
          (call_indirect (type $base) (local.get 0))))"""
    # Cross the unscaled 4 KiB add, 32 KiB X-register load, and 64 KiB
    # Q-register save ranges in a single guest -> host -> guest round trip.
    count = 2049
    types = " ".join(["v128"] * count)
    gets = " ".join(f"local.get {i}" for i in range(count))
    yield "large_signature", """fn large_signature() {
        use wtime_aot_host::{Func, FuncType, Error};
        let engine = default_engine();
        let module = load(&engine, "large_signature");
        let mut store = Store::new(&engine, ());
        let n = COUNT;
        let ty = FuncType::new(&engine, (0..n).map(|_| ValType::V128), (0..n).map(|_| ValType::V128));
        let callback = Func::new(&mut store, ty, |_, args, results| {
            if matches!(args[0], Val::V128(0)) { return Err(Error::msg("host trap")); }
            results.copy_from_slice(args);
            results.reverse();
            Ok(())
        });
        let mut linker = Linker::new(&engine);
        linker.define(&store, "host", "reverse", callback).unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let f = inst.get_func(&mut store, "reverse").unwrap();
        let mut results = vec![Val::V128(0); n];
        let mut args = vec![Val::V128(0); n];
        assert!(f.call(&mut store, &args, &mut results).is_err());
        let bits = |i| ((i as u128 + 1) << 72) | (i as u128);
        for (i, v) in args.iter_mut().enumerate() { *v = Val::V128(bits(i)); }
        f.call(&mut store, &args, &mut results).unwrap();
        for (i, v) in results.into_iter().rev().enumerate() {
            assert!(matches!(v, Val::V128(b) if b == bits(i)), "slot {}", i);
        }
    }""".replace("COUNT", str(count)), f"""(module
        (type $sig (func (param {types}) (result {types})))
        (import "host" "reverse" (func $reverse (type $sig)))
        (func (export "reverse") (type $sig) {gets} call $reverse))"""
    # Keep the canonical function type beyond the 12-bit slot range and
    # put the trap landings beyond the reach of a conditional branch.
    yield "large_indices", """fn large_indices() {
        let engine = default_engine();
        let module = load(&engine, "large_indices");
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let first = inst.get_typed_func::<i32,i32>(&mut store,"first").unwrap();
        assert!(first.call(&mut store,1).is_err());
        assert_eq!(first.call(&mut store,0).unwrap(),77);
    }""", f"""(module
        (rec {"(type (struct))" * 4096})
        (type $sig (func (result i32)))
        (type $big (struct {"(field i32)" * 4096}))
        (table 1 funcref)
        (elem (i32.const 0) $end)
        (func (export "first") (param i32) (result i32)
          local.get 0 return_call_indirect (type $sig))
        {"(func)" * 8192}
        (func $end (type $sig)
          (i32.add (i32.const 77) (struct.get $big 4095 (struct.new_default $big)))))"""
    n = 4097
    yield "large_continuation", """fn large_continuation() {
        let engine = default_engine();
        let module = load(&engine, "large_continuation");
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let f = inst.get_typed_func::<(), i64>(&mut store, "f").unwrap();
        assert_eq!(f.call(&mut store, ()).unwrap(), 4098);
    }""", f"""(module
        (type $signature (func (param {"i64 " * n}) (result i64)))
        (type $k (cont $signature))
        (func $work (type $signature) local.get 0 local.get {n-1} i64.add)
        (elem declare func $work)
        (func (export "f") (result i64)
          {" ".join(f"i64.const {i+1}" for i in range(n))}
          ref.func $work cont.new $k resume $k))"""
    # Operand depth and instruction count diverge in opposite directions.
    # The long expression needs just two slots. The array needs both
    # halves of each vector to stay live across its entire initializer.
    for name, result, wat in [
        ("open_continuation", 77, """(module
            (type $sig (func (result i32)))
            (type $base (sub (cont $sig)))
            (type $child (sub $base (cont $sig)))
            (func $work (type $sig) i32.const 77)
            (elem declare func $work)
            (func (export "f") (result i32)
              ref.func $work cont.new $child resume $base))"""),
        ("long_initializer", 8203, f"""(module
            (global $n i32 i32.const 10 {"i32.const 1 i32.add " * 8193})
            (func (export "f") (result i32) global.get $n))"""),
        ("vector_initializer", 42, f"""(module
            (type $a (array v128))
            (global $v v128 v128.const i32x4 7 11 13 19)
            (global $values (ref $a) v128.const i32x4 23 0 0 0
              {"global.get $v " * 4096} array.new_fixed $a 4097)
            (func (export "f") (result i32)
              global.get $values i32.const 0 array.get $a i32x4.extract_lane 0
              global.get $values i32.const 4096 array.get $a i32x4.extract_lane 3 i32.add))"""),
    ]:
        yield name, f"""fn {name}() {{
            let engine = default_engine();
            let module = load(&engine, "{name}");
            let mut store = Store::new(&engine, ());
            let inst = Instance::new(&mut store, &module, &[]).unwrap();
            let f = inst.get_typed_func::<(), i32>(&mut store, "f").unwrap();
            assert_eq!(f.call(&mut store, ()).unwrap(), {result});
        }}""", wat
    yield "numeric_edges", """fn numeric_edges() {
        let engine = default_engine();
        let module = load(&engine, "numeric_edges");
        let mut store = Store::new(&engine, ());
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        macro_rules! saturate {
            ($name:literal, $float:ty, $int:ty, $lo:expr, $hi:expr) => {{
                let f = inst.get_typed_func::<$float, $int>(&mut store, $name).unwrap();
                for (n, expected) in [(<$float>::NAN, 0), (<$float>::NEG_INFINITY, $lo),
                                      (<$float>::INFINITY, $hi), (32.75, 32)] {
                    assert_eq!(f.call(&mut store, n).unwrap(), expected, "{}", $name);
                }
            }}
        }
        saturate!("ss", f32, i32, i32::MIN, i32::MAX);
        saturate!("su", f32, i32, 0, -1);
        saturate!("ds", f64, i32, i32::MIN, i32::MAX);
        saturate!("du", f64, i32, 0, -1);
        saturate!("sls", f32, i64, i64::MIN, i64::MAX);
        saturate!("slu", f32, i64, 0, -1);
        saturate!("dls", f64, i64, i64::MIN, i64::MAX);
        saturate!("dlu", f64, i64, 0, -1);
        let add = inst.get_typed_func::<(i64,i64,i64,i64),(i64,i64)>(&mut store,"add").unwrap();
        let sub = inst.get_typed_func::<(i64,i64,i64,i64),(i64,i64)>(&mut store,"sub").unwrap();
        let mul_s = inst.get_typed_func::<(i64,i64),(i64,i64)>(&mut store,"mul_s").unwrap();
        let mul_u = inst.get_typed_func::<(i64,i64),(i64,i64)>(&mut store,"mul_u").unwrap();
        assert_eq!(add.call(&mut store,(-1,4,1,7)).unwrap(), (0,12));
        assert_eq!(sub.call(&mut store,(0,4,1,7)).unwrap(), (-1,-4));
        assert_eq!(mul_s.call(&mut store,(-3,4)).unwrap(), (-12,-1));
        assert_eq!(mul_u.call(&mut store,(-3,4)).unwrap(), (-12,3));
    }""", r"""(module
        (func (export "ss") (param f32) (result i32) local.get 0 i32.trunc_sat_f32_s)
        (func (export "su") (param f32) (result i32) local.get 0 i32.trunc_sat_f32_u)
        (func (export "ds") (param f64) (result i32) local.get 0 i32.trunc_sat_f64_s)
        (func (export "du") (param f64) (result i32) local.get 0 i32.trunc_sat_f64_u)
        (func (export "sls") (param f32) (result i64) local.get 0 i64.trunc_sat_f32_s)
        (func (export "slu") (param f32) (result i64) local.get 0 i64.trunc_sat_f32_u)
        (func (export "dls") (param f64) (result i64) local.get 0 i64.trunc_sat_f64_s)
        (func (export "dlu") (param f64) (result i64) local.get 0 i64.trunc_sat_f64_u)
        (func (export "add") (param i64 i64 i64 i64) (result i64 i64)
          local.get 0 local.get 1 local.get 2 local.get 3 i64.add128)
        (func (export "sub") (param i64 i64 i64 i64) (result i64 i64)
          local.get 0 local.get 1 local.get 2 local.get 3 i64.sub128)
        (func (export "mul_s") (param i64 i64) (result i64 i64) local.get 0 local.get 1 i64.mul_wide_s)
        (func (export "mul_u") (param i64 i64) (result i64 i64) local.get 0 local.get 1 i64.mul_wide_u))"""
    yield "init_segments", """fn init_segments() {
        let engine = default_engine();
        let module = load(&engine,"init_segments");
        let mut store = Store::new(&engine,());
        let inst = Instance::new(&mut store,&module,&[]).unwrap();
        let init = inst.get_typed_func::<(i32,i32,i32),()>(&mut store,"init").unwrap();
        let get = inst.get_typed_func::<i32,i32>(&mut store,"get").unwrap();
        let refs = inst.get_typed_func::<i32,i32>(&mut store,"refs").unwrap();
        let drop = inst.get_typed_func::<(),()>(&mut store,"drop").unwrap();
        let roundtrip = inst.get_typed_func::<i32,i32>(&mut store,"roundtrip").unwrap();
        init.call(&mut store,(1,1,2)).unwrap();
        for args in [(0,2,2),(2,0,2),(1,0,-1),(-1,0,0)] {
            assert!(init.call(&mut store,args).is_err());
        }
        assert_eq!(get.call(&mut store,0).unwrap(),0);
        assert_eq!(get.call(&mut store,1).unwrap(),0xfedc);
        assert_eq!(get.call(&mut store,2).unwrap(),0xca01);
        init.call(&mut store,(3,5,0)).unwrap();
        store.gc(None).unwrap();
        assert_eq!(refs.call(&mut store,0).unwrap(),173);
        store.gc(None).unwrap();
        assert_eq!(refs.call(&mut store,1).unwrap(),-7);
        assert!(refs.call(&mut store,2).is_err());
        for v in [0, -1, 0x40000000, i32::MAX, i32::MIN] {
            assert_eq!(roundtrip.call(&mut store,v).unwrap(),v & i32::MAX);
        }
        drop.call(&mut store,()).unwrap();
        init.call(&mut store,(3,0,0)).unwrap();
        assert!(init.call(&mut store,(0,0,1)).is_err());
        assert!(refs.call(&mut store,0).is_err());
        assert_eq!(get.call(&mut store,1).unwrap(),0xfedc);
    }""", r"""(module
        (type $h (array (mut i16)))
        (type $r (array (mut anyref)))
        (type $s (struct (field i32)))
        (data $d "\00\dc\fe\01\ca")
        (elem $e anyref (struct.new $s (i32.const 173)) (ref.i31 (i32.const -7)))
        (global $bytes (ref $h) (array.new_default $h (i32.const 3)))
        (global $refs (ref $r) (array.new_default $r (i32.const 1)))
        (func (export "init") (param i32 i32 i32)
          (array.init_data $h $d (global.get $bytes) (local.get 0) (local.get 1) (local.get 2)))
        (func (export "get") (param i32) (result i32)
          (array.get_u $h (global.get $bytes) (local.get 0)))
        (func (export "refs") (param i32) (result i32) (local $v anyref)
          (array.init_elem $r $e (global.get $refs) (i32.const 0) (local.get 0) (i32.const 1))
          (local.set $v (array.get $r (global.get $refs) (i32.const 0)))
          (if (result i32) (ref.test (ref i31) (local.get $v))
            (then (i31.get_s (ref.cast (ref i31) (local.get $v))))
            (else (struct.get $s 0 (ref.cast (ref $s) (local.get $v))))))
        (func (export "roundtrip") (param i32) (result i32)
          (i31.get_u (ref.cast (ref i31)
            (any.convert_extern (extern.convert_any (ref.i31 (local.get 0)))))))
        (func (export "drop") (data.drop $d) (elem.drop $e)))"""


def functions(reference):
    root = reference / "tools/wtime-aot/host/tests"
    yield from managed_modules(root)
    yield from extra_managed(root)
    for source, name in CASES:
        text = (root / f"{source}.rs").read_text()
        start = text.index(f"fn {name}()")
        body = text[start:text.index("\n}", start)+2]
        if name.startswith("wide_dynamic"):
            # Wrap the original host callback in a real guest call. The ninth
            # vector arrives on the stack, after the eight argument registers.
            params = " ".join(["v128"]*9)
            results = " ".join(["v128"]*5)
            loads = " ".join(f"local.get {i}" for i in range(9))
            wat = f"""(module
              (type $sig (func (param {params}) (result {results})))
              (import "host" "wide" (func $callback (type $sig)))
              (func (export "wide") (type $sig) {loads} call $callback))"""
            yield name, body, wat
            continue
        wat, = re.findall(r'r#"(.*?)"#', body, re.S)
        if source == "short_trap_guards":
            # Use its execution assertions on ARM. The JNE check is x64-only.
            step, = re.findall(r'let step =\s*"([^"]+)";', body)
            count = int(re.search(r'const STEPS: usize = (\d+);', body)[1])
            wat = wat.replace("{}", step * count)
        yield name, body, wat
        if name.startswith("stack_guard_"):
            # Keep the original assertion on the faulting PC and post-trap
            # recovery. Exercise an additional 20 KiB frame in the compiler.
            expanded = wat.replace("(type $fn1)\n", "(type $fn1) (local " + "i64 " * 2500 + ")\n", 1)
            assert expanded != wat
            yield name + "_large_frame", body.replace(name, name + "_large_frame"), expanded


    # The budget test constructs three modules in the same Store. Keep the
    # original assertions, using a distinct compiled image for each module.
    text = (root / "store_suite.rs").read_text()
    name = "aggregate_linear_memory_budget_tracks_guest_growth_and_last_owner"
    start = text.index(f"fn {name}()")
    body = text[start:text.index("\n}", start)+2]
    modules = re.findall(r'let (\w+) = Module::new\(.*?parse_wat\(\s*(?:r#)?"(.*?)"#?\s*,?\s*\),\s*\)\s*.unwrap\(\);', body, re.S)
    assert [key for key, _ in modules] == ["failed", "owner", "guest"]
    for key, wat in modules:
        body = re.sub(rf'let {key} = Module::new\(.*?\.unwrap\(\);',
                      f'let {key} = load(&engine, "{name}_{key}");', body, count=1, flags=re.S)
        yield name + "_" + key, body if key == "guest" else "", wat

    yield "second_memory", """fn second_memory() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "second_memory");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let grow = inst.get_typed_func::<i32, i32>(&mut store, "grow").unwrap();
        assert_eq!(grow.call(&mut store, 1).unwrap(), 1);
        assert_eq!(grow.call(&mut store, 1).unwrap(), -1);
        let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), 44);
    }""", """(module (memory $a 1) (memory $b 1 2)
        (data (memory $b) (i32.const 0) "*")
        (func (export "grow") (param i32) (result i32) local.get 0 memory.grow $b)
        (func (export "run") (result i32)
          (memory.copy $a $b (i32.const 0) (i32.const 0) (i32.const 1))
          (i32.store $b (i32.const 65536) (memory.size $b))
          (i32.add (i32.load $a (i32.const 0)) (i32.load $b (i32.const 65536)))))"""

    yield "global_owner", "", """(module
        (global $n (export "n") (mut i64) (i64.const 2))
        (global $v (export "v") (mut v128) (v128.const i64x2 7 11))
        (table (export "table") 1 funcref) (elem (i32.const 0) $read)
        (func $read (result i64)
          (i64.add (global.get $n) (i64x2.extract_lane 1 (global.get $v))))
        (func (export "init") (global.set $n (i64.add (global.get $n) (i64.const 1)))))"""
    yield "global_peer", """fn global_peer() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let owner = load(&engine, "global_owner");
        let peer = load(&engine, "global_peer");
        let inst = Instance::new(&mut store, &owner, &[]).unwrap();
        let imports = ["n", "v", "table", "init"].map(|name| inst.get_export(&mut store, name).unwrap());
        let client = Instance::new(&mut store, &peer, &imports).unwrap();
        let run = client.get_typed_func::<(), i64>(&mut store, "run").unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), 14);
        assert_eq!(run.call(&mut store, ()).unwrap(), 18);
        let tail = client.get_typed_func::<(), i64>(&mut store, "tail").unwrap();
        assert_eq!(tail.call(&mut store, ()).unwrap(), 23);
        assert_eq!(run.call(&mut store, ()).unwrap(), 23);
    }""", """(module
        (type $read (func (result i64)))
        (import "o" "n" (global $n (mut i64)))
        (import "o" "v" (global $v (mut v128)))
        (import "o" "table" (table 1 funcref))
        (import "o" "init" (func $start))
        (start $start)
        (func $inc return_call $start)
        (func $read_peer (result i64) i32.const 0 return_call_indirect (type $read))
        (func (export "tail") (result i64)
          call $inc call $read_peer
          global.get $n i64.const 6 i64.ne if unreachable end)
        (func (export "run") (result i64)
          (call_indirect (type $read) (i32.const 0))
          (global.set $n (i64.add (global.get $n) (i64.const 1)))
          (global.set $v (i64x2.add (global.get $v) (v128.const i64x2 0 3)))))"""

    kinds = ["i32", "f32", "v128", "i64", "f64"] * 5
    types = " ".join(kinds)
    loads = " ".join(f"local.get {i}" for i in range(len(kinds)))
    wat = f"""(module
       (type $sig (func (param {types}) (result {types})))
       (table 1 funcref) (elem (i32.const 0) $echo)
       (func $echo (type $sig) {loads})
       (func (export "run") (type $sig) {loads} i32.const 0 call_indirect (type $sig)))"""
    yield "mixed_spills", """fn mixed_spills() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "mixed_spills");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let f = inst.get_func(&mut store, "run").unwrap();
        let mut inputs = Vec::new();
        for n in 1..=5 {
            inputs.extend([Val::I32(-n), Val::F32(0x7fc00000 + n as u32),
                Val::V128(u128::MAX / 7 + n as u128), Val::I64(-(n as i64) << 45),
                Val::F64(0x8000000000000000 + n as u64)]);
        }
        let mut out = vec![Val::I32(0); inputs.len()];
        f.call(&mut store, &inputs, &mut out).unwrap();
        assert_eq!(format!("{inputs:?}"), format!("{out:?}"));
    }""", wat

    yield "expressions", """fn expressions() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "expressions");
        let client = Instance::new(&mut store, &module, &[]).unwrap();
        let call = client.get_typed_func::<(), i64>(&mut store, "read").unwrap();
        assert_eq!(call.call(&mut store, ()).unwrap(), 42);
    }""", """(module
        (type $f (func (result i64)))
        (memory 1)
        (table 8 funcref)
        (global $pos i32 (i32.sub (i32.mul (i32.const 5) (i32.const 3)) (i32.const 2)))
        (global $v i64 (i64.add (i64.const -1) (i64.mul (i64.const 2) (i64.sub (i64.const 8) (i64.const 5)))))
        (data (i32.add (i32.const -3) (i32.mul (i32.const 4) (i32.const 4))) "%")
        (elem (i32.add (i32.const -1) (i32.const 6)) $answer)
        (func $answer (type $f) global.get $pos i64.load8_u global.get $v i64.add)
        (func (export "read") (result i64) i32.const 5 call_indirect (type $f)))"""

    # Scalar payload analogue of store_suite::cross_module_exceptions_wasm_and_host_thrown.
    # Also exercise a scalar-only payload with mismatched and matching tags.
    yield "linked_exception", """fn linked_exception() {
        use wtime_aot_host::{ExnRef, ExnRefPre, ExnType, ExternType, Tag};
        let engine = default_engine();
        let module = load(&engine, "linked_exception");
        let ExternType::Tag(ty) = module.imports().find(|i| i.name() == "err").unwrap().ty()
            else { panic!("missing tag") };
        let mut store = Store::new(&engine, ());
        let other = Tag::new(&mut store, &ty).unwrap();
        let tag = Tag::new(&mut store, &ty).unwrap();
        let pre = ExnRefPre::new(&store, ExnType::from_tag_type(&ty).unwrap());
        let mut linker = Linker::new(&engine);
        linker.define(&store, "host", "err", tag).unwrap();
        linker.define(&store, "host", "other", other).unwrap();
        linker.func_wrap("host", "raise",
            move |mut caller: Caller<'_, ()>, code: i32| -> wtime_aot_host::Result<()> {
                let exn = ExnRef::new(&mut caller, &pre, &tag, &[Val::I32(code)])?;
                caller.throw(exn)
            }).unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let catch = inst.get_typed_func::<i32, i32>(&mut store, "catch").unwrap();
        let throw = inst.get_typed_func::<i32, ()>(&mut store, "throw").unwrap();
        assert_eq!(catch.call(&mut store, 42).unwrap(), 42);
        assert!(throw.call(&mut store, 19).is_err());
        let exn = store.take_pending_exception().unwrap();
        assert!(Tag::eq(&exn.tag(&store).unwrap(), &tag, &store));
        assert_eq!(exn.field(&mut store, 0).unwrap().unwrap_i32(), 19);
        assert_eq!(catch.call(&mut store, 23).unwrap(), 23);
    }""", """(module
      (import "host" "err" (tag $err (param i32)))
      (import "host" "other" (tag $other (param i32)))
      (import "host" "raise" (func $raise (param i32)))
      (func (export "throw") (param i32) local.get 0 throw $err)
      (func (export "catch") (param i32) (result i32)
        block $good (result i32)
          block $bad (result i32)
            try_table (catch $other $bad) (catch $err $good)
              local.get 0 call $raise
            end
            unreachable
          end
          unreachable
        end))"""

    yield "typed", """fn typed() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "typed");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        for (name, value) in [("when_set", 23), ("when_null", 17)] {
            let call = inst.get_typed_func::<i32, i32>(&mut store, name).unwrap();
            assert_eq!(call.call(&mut store, 0).unwrap(), value);
            assert_eq!(call.call(&mut store, 1).unwrap(), 42);
        }
        let call = inst.get_typed_func::<i32, i32>(&mut store, "test").unwrap();
        let err = call.call(&mut store, 0).unwrap_err();
        assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::BadSignature));
        assert_eq!(call.call(&mut store, 1).unwrap(), 42);
    }""", """(module
          (type $f (func (result i32)))
          (global $answer_ref (ref $f) (ref.func $answer))
          (global $pending (mut (ref null $f)) (ref.null $f))
          (table 1 (ref null $f))
          (elem (table 0) (i32.const 0) (ref null $f) (ref.func $answer))
          (func $answer (type $f) i32.const 42)
          (func $get (param i32) (result (ref null $f))
            local.get 0 if
              i32.const 0 table.get global.set $pending
              i32.const 0 global.get $answer_ref table.set
            else
              ref.null $f global.set $pending
            end
            global.get $pending)
          (func (export "test") (param i32) (result i32)
            local.get 0 call $get ref.as_non_null call_ref $f)
          (func (export "when_null") (param i32) (result i32)
            block
              local.get 0 call $get br_on_null 0 call_ref $f return
            end i32.const 17)
          (func (export "when_set") (param i32) (result i32)
            block (result (ref $f))
              local.get 0 call $get br_on_non_null 0 i32.const 23 return
            end call_ref $f))"""

    yield "func_values", """fn func_values() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "func_values");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let call = inst.get_typed_func::<i32, i32>(&mut store, "read").unwrap();
        assert!(call.call(&mut store, 0).is_err());
        assert_eq!(call.call(&mut store, 1).unwrap(), 42);
    }""", """(module
        (type $f (func (result i32)))
        (table 1 funcref) (elem declare func $answer)
        (func $answer (type $f) i32.const 42)
        (func $choose (param funcref i32) (result funcref)
          local.get 0 ref.null func local.get 1 select (result funcref))
        (func (export "read") (param i32) (result i32)
          i32.const 0 ref.func $answer local.get 0 call $choose table.set
          i32.const 0 call_indirect (type $f)))"""

    yield "passive", """fn passive() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "passive");
        let first = Instance::new(&mut store, &module, &[]).unwrap();
        let other = Instance::new(&mut store, &module, &[]).unwrap();
        for inst in [first, other] {
            let init = inst.get_typed_func::<i32, i32>(&mut store, "init").unwrap();
            let drop = inst.get_typed_func::<(), ()>(&mut store, "drop").unwrap();
            let table = inst.get_typed_func::<i32, i32>(&mut store, "table").unwrap();
            assert!(init.call(&mut store, 4).is_err());
            assert_eq!(init.call(&mut store, 2).unwrap(), 0x6362);
            assert!(table.call(&mut store, 3).is_err());
            drop.call(&mut store, ()).unwrap();
            drop.call(&mut store, ()).unwrap();
            assert!(init.call(&mut store, 1).is_err());
            assert_eq!(init.call(&mut store, 0).unwrap(), 0x6362);
            assert_eq!(table.call(&mut store, 2).unwrap(), 42);
            assert!(table.call(&mut store, 1).is_err());
            assert_eq!(table.call(&mut store, 0).unwrap(), 42);
        }
    }""", """(module
        (type $t (func (result i32)))
        (memory 1) (memory $m 1)
        (table 1 funcref) (table $t1 3 funcref)
        (global i32 (i32.const 5))
        (data $d "abc")
        (func $f (type $t) i32.const 42)
        (elem $e funcref (ref.null func) (ref.func $f))
        (func (export "drop") data.drop $d)
        (func (export "init") (param i32) (result i32)
          i32.const 65534 local.get 0 i32.const 0 i32.ne local.get 0 memory.init $m $d
          i32.const 65536 i32.const 0 i32.const 0 memory.init $m $d
          i32.const 65534 i32.load16_u $m)
        (func (export "table") (param i32) (result i32)
          i32.const 1 i32.const 0 local.get 0 table.init $t1 $e
          elem.drop $e
          i32.const 1 table.get $t1 ref.is_null i32.eqz if unreachable end
          i32.const 2 call_indirect $t1 (type $t)))"""

    yield "grow_table", """fn grow_table() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "grow_table");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), 42);
    }""", """(module
        (type $t (func (result i32)))
        (table $a 2 4 funcref) (table $b 3 funcref)
        (func $f (type $t) i32.const 42)
        (elem (table $b) (i32.const 1) func $f)
        (func (export "run") (result i32)
          ref.func $f i32.const 2 table.grow $a i32.const 2 i32.ne if unreachable end
          ref.null func i32.const -1 table.grow $a i32.const -1 i32.ne if unreachable end
          table.size $a i32.const 4 i32.ne if unreachable end
          i32.const 0 i32.const 1 table.get $b table.set $a
          i32.const 1 i32.const 0 i32.const 3 table.copy $a $a
          i32.const 1 i32.const 1 i32.const 2 table.copy $b $a
          i32.const 0 ref.null func i32.const 4 table.fill $a
          i32.const 2 table.get $b ref.is_null i32.eqz if unreachable end
          i32.const 1 call_indirect $b (type $t)))"""

    # A caller with only one argument must leave room for the wider
    # signature reached through a tail transfer. Keep an older value live.
    wide = " ".join(["i32"] * 20)
    extra = " ".join(f"i32.const {i}" for i in range(1, 20))
    yield "tail_chain", """fn tail_chain() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "tail_chain");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<i32, i32>(&mut store, "run").unwrap();
        let via = inst.get_typed_func::<i32, i32>(&mut store, "via").unwrap();
        assert_eq!(run.call(&mut store, 100000).unwrap(), 42);
        for bad in [1, 2, 3] {
            assert!(via.call(&mut store, bad).is_err());
            assert_eq!(via.call(&mut store, 0).unwrap(), 19);
        }
    }""", f"""(module
        (type $one (func (param i32) (result i32)))
        (type $wide (func (param {wide}) (result i32)))
        (table 3 funcref)
        (elem (i32.const 0) $a $b)
        (elem declare func $c)
        (func $a (type $one)
          local.get 0 {extra} return_call $b)
        (func $b (type $wide)
          local.get 0 i32.eqz if local.get 19 return end
          local.get 0 i32.const 1 i32.sub ref.func $c return_call_ref $one)
        (func $c (type $one)
          local.get 0 i32.const 0 return_call_indirect (type $one))
        (func (export "via") (type $one)
          i32.const 1 local.get 0 return_call_indirect (type $one))
        (func (export "run") (type $one)
          i32.const 23 local.get 0 call $a i32.add))"""

    yield "table64", """fn table64() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "table64");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let via = inst.get_typed_func::<i64, i32>(&mut store, "via").unwrap();
        let run = inst.get_typed_func::<(), i32>(&mut store, "run").unwrap();
        assert_eq!(via.call(&mut store, 0).unwrap(), 42);
        assert!(via.call(&mut store, 1 << 32).is_err());
        assert!(via.call(&mut store, 1).is_err());
        assert_eq!(run.call(&mut store, ()).unwrap(), 84);
        assert_eq!(via.call(&mut store, 1).unwrap(), 42);
    }""", """(module
        (type $t (func (result i32)))
        (table $a i64 1 4 funcref)
        (table $b i64 1 funcref (ref.func $f))
        (func $f (type $t) i32.const 42)
        (elem (table $a) (i64.const 0) func $f)
        (func (export "via") (param i64) (result i32) local.get 0 call_indirect $a (type $t))
        (func (export "run") (result i32)
          ref.func $f i64.const 1 table.grow $a i64.const 1 i64.ne if unreachable end
          ref.null func i64.const 4294967296 table.grow $a i64.const -1 i64.ne if unreachable end
          i64.const 0 call_indirect $b (type $t) ref.func $f call_ref $t i32.add))"""

    yield "atomic_ops", """fn atomic_ops() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "atomic_ops");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<(i32,i32), i32>(&mut store, "atomic_ops").unwrap();
        assert_eq!(run.call(&mut store, (0,5)).unwrap(), 70);
        assert!(run.call(&mut store, (1,5)).is_err());
        assert!(run.call(&mut store, (65528,5)).is_err());
        assert_eq!(run.call(&mut store, (32,5)).unwrap(), 70);
    }""", None


    yield "atomic_widths", """fn atomic_widths() {
        let engine = default_engine();
        let mut store = Store::new(&engine, ());
        let module = load(&engine, "atomic_widths");
        let inst = Instance::new(&mut store, &module, &[]).unwrap();
        let run = inst.get_typed_func::<(), ()>(&mut store, "run").unwrap();
        run.call(&mut store, ()).unwrap();
    }""", atomic_widths()


def atomic_widths():
    # Keep sentinel bytes above each narrow access and check truncation of
    # both the replacement and expected operands of compare-exchange.
    ops = ("add", "sub", "and", "or", "xor", "xchg", "cmpxchg")
    results = (0x102, 0x78, 0x05, 0xfd, 0xf8, 0x45, 0x45)
    lines = ['(module (memory 1 1 shared) (func (export "run")']
    for bits in (32, 64):
        for width in (8, 16, 32, 64):
            if width > bits:
                continue
            mask = (1 << width) - 1
            base = 0xbd
            suffix = "" if width == bits else str(width)
            for op, new in zip(ops, results):
                name = f"i{bits}.atomic.rmw{suffix}.{op}" + ("_u" if suffix else "")
                initial = (0x5a5a5a5a5a5a5a5a & ~mask) | base
                expected = (initial & ~mask) | (new & mask)
                lines.append(f"i32.const 0 i64.const {initial} i64.store")
                lines.append("i32.const 0")
                if op == "cmpxchg":
                    lines.append(f"i{bits}.const {base + (1 << width if suffix else 0)}")
                lines.append(f"i{bits}.const {0x45 + (1 << width if suffix else 0)} {name} i{bits}.const {base} i{bits}.ne if unreachable end")
                lines.append(f"i32.const 0 i64.load i64.const {expected} i64.ne if unreachable end")
    return " ".join(lines) + "))"


def atomic_guest(reference, folder):
    """Reuse the original ARM64 Store module builder, including all offsets."""
    src = reference / "tools/wtime-aot/src"
    helpers = (src / "x64/tests_unit/helpers.rs").read_text().split("pub(crate)", 1)[0]
    suite = (src / "aarch64/tests_aarch64/store_gc.rs").read_text()
    case = suite.split("fn aarch64_store_cdylib_threads_atomics_and_disasm()", 1)[1]
    fixture = case[case.index("let mem_sec ="):case.index("let img = compile_wasm_to_aarch64_for_test")]
    with tempfile.TemporaryDirectory() as td:
        builder = Path(td) / "atomic.rs"
        builder.write_text(helpers + "fn main() {\n" + fixture +
                           'std::fs::write("atomic_ops.wasm", wasm).unwrap();\n}\n')
        subprocess.run(["rustc", "--edition=2024", builder, "-o", builder.with_suffix("")], check=True)
        subprocess.run([builder.with_suffix("")], cwd=folder, check=True)


def check_debug_addresses(image):
    # The compact file has a 64 KiB virtual gap before text. Both DWARF
    # tables must use the loaded addresses, even if section names match.
    def dump(flag):
        return subprocess.check_output(["readelf", "-W", flag, image], text=True,
                                       env=dict(os.environ, LC_ALL="C"))

    text = re.search(r"\.text\s+PROGBITS\s+(\w+)\s+(\w+)\s+(\w+)", dump("-S"))
    start, offset, size = (int(value, 16) for value in text.groups())
    assert start - offset == 65536, image
    frames = [(int(a, 16), int(b, 16)) for a, b in
              re.findall(r"FDE .*pc=([\da-f]+)\.\.([\da-f]+)", dump("-wF"))]
    assert len(frames) == 2, frames
    lines = [int(pc, 16) for pc in re.findall(r"module\.wasm\s+\d+\s+0x([\da-f]+)", dump("-wL"))]
    assert lines and all(any(a <= pc < b for a, b in frames) for pc in lines), lines
    for a, b in frames:
        assert start <= a < b <= start + size and a in lines, (image, a, b)


def prepare(compiler, reference, folder, conf):
    folder.mkdir(exist_ok=True, parents=True)
    flags = ["--enable-threads", "--enable-function-references"]
    if "--enable-multi-memory" in subprocess.check_output(["wat2wasm", "--help"], text=True):
        flags.append("--enable-multi-memory")
    for name, _, wat in functions(reference):
        src = folder / f"{name}.wasm"
        if name == "described":
            descriptor_guests(reference,folder)
        elif name == "plain":
            assert src.is_file()
        elif name in MANAGED or name in ("init_segments", "indirect_gc", "indirect_subtype", "numeric_edges", "large_indices", "large_continuation",
                                         "open_continuation", "long_initializer", "vector_initializer"):
            wat_file = src.with_suffix(".wat")
            wat_file.write_text(wat)
            subprocess.run([conf, "encode", wat_file, "-o", src], check=True)
        elif name == "atomic_ops":
            atomic_guest(reference, folder)
        else:
            subprocess.run(["wat2wasm", *flags, "-", "-o", src], input=wat.encode(), check=True)
        for target in ("aarch64-linux", "aarch64-macos"):
            image = folder / f"{name}.{target}.cwasm"
            option = "epoch" if name.startswith("epoch_") else "default"
            if name.startswith("debug_info_"):
                option = "debug"
            subprocess.run([compiler, "--allow-files", "/", "--", src, image, target, option], check=True)
            if option == "debug":
                check_debug_addresses(image)
            if name == "atomic_ops":
                disasm = subprocess.check_output(["llvm-objdump", "--triple=aarch64", "-d", image], text=True)
                for mnemonic in ("dmb", "ldar", "stlr", "ldaxr", "stlxr", "clrex"):
                    assert mnemonic in disasm, (name, target, mnemonic)


def adapter(reference):
    text = (reference / "tools/wtime-aot/host/tests/store_suite.rs").read_text()
    result = """#![allow(unused_imports)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wtime_aot_host::{Engine, Config, Instance, Caller, Collector, Store, Memory, MemoryType, OptLevel, Module, Trap, Linker, Extern, Val, ValType, StoreLimitsBuilder, Rooted, EqRef};

fn load(engine: &Engine, name: &str) -> Module {
    let dir = std::path::PathBuf::from(std::env::var_os("IMAGE_DIR").unwrap());
    if std::env::var("EXT").unwrap() == "wasm" {
        return Module::new(engine, std::fs::read(dir.join(format!("{name}.wasm"))).unwrap()).unwrap();
    }
    let os = std::env::consts::OS;
    let bytes = std::fs::read(dir.join(format!("{name}.aarch64-{os}.cwasm"))).unwrap();
    // Only the companion compiler job in this workflow supplies images.
    unsafe { Module::deserialize(engine, &bytes) }.unwrap()
}
"""
    result += """use wtime_aot_host::{AnyRef, ArrayRef, ArrayRefPre, ArrayType, ExnRef, ExnRefPre, ExnType,
        ExternRef, FieldType, GcEphemeron, GcHeapOutOfMemory, I31, Mutability, RootScope, StorageType, StructRef,
        StructRefPre, StructType, Tag, WeakAnyRef, StoreContextRestore, StoreLimits};
    use std::sync::atomic::AtomicUsize;
    """
    start = text.index("fn default_engine()")
    result += text[start:text.index("\n}", start)+2]
    for name, body, _ in functions(reference):
        if not body:
            continue
        load = f'let module = load(&engine, "{name}");'
        if name in MANAGED or name in ("described", "init_segments"):
            pass
        elif name.startswith("debug_info_"):
            body = body[:body.index("let bytes = wasm(")] + load + body[body.index("\n    let serialized ="):]
        elif name.startswith("wide_dynamic"):
            body = body.replace("    let args =", f"""
    {load}
    let mut linker = Linker::new(&engine);
    linker.define(&store, "host", "wide", callback).unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let callback = inst.get_func(&mut store, "wide").unwrap();
    let args =""")
        elif "let module = load(" in body or name.startswith("aggregate_linear_") or name == "global_peer":
            pass
        elif name.startswith("short_guards"):
            body = body[:body.index("let step =")] + body[body.index("let mut config"):]
            body = body[:body.index("let module =")] + load + "\n    " + body[body.index("#[derive(Default)]"):]
        elif "let wasm = parse_wat(" in body:
            body = body[:body.index("let wasm = parse_wat(")] + load + body.split("Module::new(&engine, &wasm).unwrap();", 1)[1]
        else:
            start = body.index("let module = Module::new(")
            end = body.index(".unwrap();", start)+len(".unwrap();")
            body = body[:start] + load + body[end:]
        result += "\n#[test]\n" + body + "\n"
    return result


def execute(deps, reference, folder):
    assert platform.machine().lower() in {"aarch64", "arm64"}
    with tempfile.TemporaryDirectory() as td:
        src = Path(td) / "original.rs"
        src.write_text(adapter(reference))
        binary = src.with_suffix("")
        lib, = deps.glob("libwtime_aot_host-*.rlib")
        subprocess.run(["rustc", "+1.99.0", "--edition=2024", "--test", src, "-o", binary,
                        "-L", f"dependency={deps}", "--extern", f"wtime_aot_host={lib}"], check=True)
        for ext in ("wasm", "cwasm"):
            subprocess.run([binary, "--test-threads=1"], timeout=60, check=True,
                           env=dict(os.environ, IMAGE_DIR=str(folder.resolve()), EXT=ext))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--conformance", type=Path, default=Path("build/wtime-conformance"))
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", type=Path, help="Goose test_arm_store compiler")
    mode.add_argument("--execute", type=Path, help="Rust debug/deps for the native ARM64 runner")
    parser.add_argument("reference", type=Path)
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    if args.prepare:
        prepare(args.prepare.resolve(), args.reference, args.folder, args.conformance)
    else:
        execute(args.execute.resolve(), args.reference, args.folder)

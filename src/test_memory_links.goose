// Feed fresh native images to the same core linker used by wtime-run.
// Commands are tab separated so export names may contain spaces.
import std;
import binary;
import wasi.store_machine;
import wasi.native;
import aot.store_metadata;
import aot.store_layout;
import aot.store_elf;
import os;
import types.error;
import types.features;
import decode.module;
import runtime.store;
import component.resource;
import component.error;
import component.linker;
import component.native;
import types.types;
import aot.serialized;
import component.scope;

fn word(line: const u8[:], at: i64&) -> const u8[:] {
    let start = at;
    while at < line.len && line[at] != '\t' { at += 1; }
    let end = at;
    at += 1;
    return line[start..end];
}

fn number(text: const u8[:]) -> u64 {
    var n: u64 = 0;
    for ch in text {
        if ch < '0' || ch > '9' { exit(3); }
        n = n*10+(ch-'0');
    }
    return n;
}

fn first_line(text: const u8[:]) -> const u8[:] {
    for ch,i in text { if ch == '\n' { return text[..i]; } }
    return text;
}

fn reject(kind: u32, addr: u32) -> wtype::Error {
    return wtype::err_new(wtype::ErrorKind.Host,"unexpected callback");
}

// A test-only native peer can inspect a managed result before the next
// allocation. No raw address is returned to the caller or the interpreter.
fn show_reference(inst: const wcomp::ComponentInstance&, value: u64, func: bool) {
    if func {
        if value == 0 { print("ok funcref:null"); }
        else { print("ok funcref:nonnull"); }
        return;
    }
    if value == 0 { print("ok anyref:null"); return; }
    var header: u32[1] = [0];
    if inst.native_heap == 0 || value < (inst.native_heap as u64) || (value&7) != 0 ||
        value >= inst.native_cursor || wwasi::native_store_sync(header,value as i64,0) != 0 { exit(13); }
    if (header[0]&7) == 0 { print("ok structref:nonnull"); }
    else if (header[0]&7) == 2 { print("ok arrayref:nonnull"); }
    else { exit(14); }
}

fn invoke_reference(s: wrt::Store&, inst: wcomp::ComponentInstance&, id: u32, arg: const u8[:]) {
    let ex = inst.native_funcs[id];
    let entry = inst.native_modules[ex.module_id-1];
    let desc = inst.native_data[entry.start..entry.start+96];
    let raw = inst.native_data[entry.start+96..entry.start+96+entry.length];
    var m = wdec::Module {};
    var meta = waot::StoreMeta {};
    var code = waot::StoreCode {};
    if !waot::store_descriptor(raw,entry.elf,entry.base as u64,desc,m,meta,code) { exit(15); }
    let ty = m.subtypes[meta.func_types[ex.func_index]];
    let pinned = arg == "pinned";
    if ty.len2 != 1 || m.val_types[ty.start2].kind != (if pinned { wtype::ValKind.I32 } else { wtype::ValKind.Ref }) { exit(16); }
    var external: u64 = 0;
    if pinned {
        if ty.len1 != 1 || m.val_types[ty.start1].kind != wtype::ValKind.Ref || inst.native_pins.len != 1 { exit(17); }
        external = inst.native_pins[0];
    } else if arg == "pin" {
        if ty.len1 != 0 || inst.native_pins.len != 0 { exit(17); }
    } else if arg.len > 10 && arg[..10] == "externref:" {
        if ty.len1 != 1 || m.val_types[ty.start1].ref_type.heap.kind != wtype::HeapKind.Extern ||
            m.val_types[ty.start2].ref_type.heap.kind != wtype::HeapKind.Extern { exit(17); }
        external = number(arg[10..])+1;
    } else if arg == "anyref:null" {
        if ty.len1 != 1 || m.val_types[ty.start1].kind != wtype::ValKind.Ref ||
            !m.val_types[ty.start1].ref_type.nullable { exit(17); }
    } else if arg.len != 0 || ty.len1 != 0 { exit(18); }
    var trampoline: u64 = 0;
    for item,i in m.exports {
        if item.kind == wtype::ExternalKind.Func && item.index == ex.func_index {
            trampoline = code.exports[meta.export_slots[i]];
        }
    }
    if trampoline == 0 { exit(19); }
    let at = inst.native_offsets[ex.index];
    let layout = inst.native_layouts[ex.index];
    let offset = inst.native_offsets[ex.index+1]-at-65536;
    wwasi::put64(inst.native_frames,at+320,layout.base+(offset as u64));
    wwasi::put64(inst.native_frames,at+328,layout.base+(offset as u64)+512);
    wwasi::put64(inst.native_frames,at+offset,external);
    wcomp::activate_native(inst,ex.index);
    fn get_fibers() -> wwasi::FiberStore { return wcomp::native_fibers(inst); }
    var trace = wcomp::native_trace(inst);
    let status = wwasi::native_call(inst.native_frames,at,at+layout.floor+wcomp::ROOT_STACK,s,inst.native_memories,
        trampoline,ex.code,wrt::HOST_COMPONENT,trace,get_fibers,reject);
    wcomp::activate_native(inst,-1);
    if status != 0 { print("trap ",wwasi::native_trap(status)); return; }
    let value = binary::u64le(inst.native_frames,at+offset+512);
    if pinned {
        print("ok i32:",value as! u32);
        return;
    }
    if arg == "pin" { inst.native_pins.push(value); }
    if external != 0 {
        if value == 0 { print("ok externref:null"); }
        else { print("ok externref:",value-1); }
        return;
    }
    show_reference(inst,value,waot::store_function_ref(m,m.val_types[ty.start2].ref_type.heap));
}

fn append_value(result: u8[>..]&, v: wtype::Value) {
    if v.kind == wtype::ValKind.V128 {
        format(result," v128:",v.lo,":",v.hi);
        return;
    }
    if v.kind == wtype::ValKind.Ref {
        if v.ref_val.kind == wtype::RefKind.Null { result.append(" funcref:null"); }
        else if v.ref_val.kind == wtype::RefKind.Func { result.append(" funcref:nonnull"); }
        else { exit(12); }
        return;
    }
    let kind = if v.kind == wtype::ValKind.I32 { "i32" } else if v.kind == wtype::ValKind.I64 { "i64" }
        else if v.kind == wtype::ValKind.F32 { "f32" } else { "f64" };
    format(result," ",kind,":",v.lo);
}

// The seeded differential suite observes exports even after a trap. Read
// the current mapping, including custom-sized pages grown during the call.
fn export_state(s: const wrt::Store&, inst: wcomp::ComponentInstance&, group: i64) {
    let ex,pending = wcomp::take_pending_exception(inst);
    if pending {
        let tag,valid = wcomp::native_exception_tag(inst,ex);
        assert(valid);
        let start = if tag == 0 { 0 } else { inst.native_tag_ends[tag-1] };
        var line: u8[>..] = [];
        line.append("exception");
        for i in inst.native_tag_ends[tag]-start {
            let v,ok = wcomp::native_exception_field(inst,ex,i);
            assert(ok);
            append_value(line,v);
        }
        print(line);
    }
    var buf: u8[4096] = [0;4096];
    for b,i in inst.bindings.members {
        if b.group != group { continue; }
        let name = wcomp::member_name(inst.bindings,i);
        if b.sort == wcomp::CORE_MEMORY {
            let mem = inst.native_memories[b.index];
            let size = s.mems[b.index].byte_len as i64;
            var hash: u64 = 0xcbf29ce484222325;
            var at: i64 = 0;
            while at < size {
                let n = if size-at > buf.len { buf.len } else { size-at };
                assert(wwasi::native_store_sync_page(buf[..n],mem.base+at,0) == 0);
                for byte in buf[..n] { hash = (hash ^ (byte as u64))*1099511628211; }
                at += n;
            }
            print("memory ",name," ",size," ",hash);
        } else if b.sort == wcomp::CORE_GLOBAL {
            let g = inst.native_globals[b.index];
            let kind = g.ty.value.kind;
            assert(kind != wtype::ValKind.Ref);
            let width = if kind == wtype::ValKind.V128 { 16 } else { 8 };
            assert(wwasi::heap_copy(buf[..width],g.cell,0));
            var line: u8[>..] = [];
            format(line,"global ",name);
            append_value(line,wwasi::read_native_value(buf,0,kind));
            print(line);
        }
    }
}

// Adapt the weak target and reverse ephemeron chain from the Rust
// Store suite to scoped native host roots. Run while a guest is parked.
fn check_weak(inst: wcomp::ComponentInstance&, ty: i64, owner: i64) {
    var weak = wcomp::NativeWeakHandle {};
    var first = wcomp::NativeWeakHandle {};
    var second = wcomp::NativeWeakHandle {};
    let av: wtype::Value[1] = [wtype::val_i32(10)];
    let bv: wtype::Value[1] = [wtype::val_i32(20)];
    let cv: wtype::Value[1] = [wtype::val_i32(30)];
    let done = wcomp::with_native_struct(inst,ty,av) { a =>
        let pair = wcomp::with_native_struct(inst,ty,bv) { b =>
            wcomp::with_native_struct(inst,ty,cv) { c =>
                let e2,r2 = wcomp::native_weak_edge(inst,owner,b,c);
                let e1,r1 = wcomp::native_weak_edge(inst,owner,a,b);
                let target,r3 = wcomp::native_weak_edge(inst,owner,c);
                assert(wtype::err_is_ok(r1) && wtype::err_is_ok(r2) && wtype::err_is_ok(r3));
                first = e1;
                second = e2;
                weak = target;
                wtype::err_ok()
            }
        };
        assert(wtype::err_is_ok(pair));
        for i in 6 {
            let status = wcomp::collect_native_caller(inst); assert(wtype::err_is_ok(status));
            assert(wcomp::native_weak_live(inst,first) && wcomp::native_weak_live(inst,second));
            let found,err = wcomp::with_native_weak(inst,weak) { root =>
                let value,ok = wcomp::native_struct_field(inst,root,0);
                assert(ok && value.lo == 30);
                wtype::err_ok()
            };
            assert(found && wtype::err_is_ok(err));
        }
        wtype::err_ok()
    };
    assert(wtype::err_is_ok(done));
    let status = wcomp::collect_native_caller(inst); assert(wtype::err_is_ok(status));
    assert(!wcomp::native_weak_live(inst,first) && !wcomp::native_weak_live(inst,second));
    assert(!wcomp::native_weak_live(inst,weak));
    let reused,err = wcomp::native_weak_edge(inst,owner,owner);
    assert(wtype::err_is_ok(err) && reused.slot == second.slot);
    assert(!wcomp::native_weak_live(inst,second));
    wcomp::remove_native_weak(inst,reused);
    assert(!wcomp::native_weak_live(inst,reused));
}

fn main() {
    let argv = args();
    if argv.len < 3 || argv[1] != "--allow-precompiled" { exit(2); }
    // Large scripts exceed the process argument limit. Retain the same
    // command boundaries in both input modes.
    var commands: u8[>..] = [];
    var lines: wtype::Span[>..] = [];
    if argv.len == 4 && argv[2] == "--script" {
        if !read_file(argv[3],commands) { exit(4); }
        var start: i64 = 0;
        for ch,i in commands {
            if ch == '\n' { lines.push(wtype::Span { start,i }); start = i+1; }
        }
        if start < commands.len { lines.push(wtype::Span { start,commands.len }); }
    } else {
        for arg in argv[2..] {
            let start = commands.len;
            commands.append(arg);
            lines.push(wtype::Span { start,commands.len });
        }
    }
    var bytes: u8[>..] = [];
    var version: u8[>..] = [];
    waot::store_version(waot::StoreProfile {},version);
    var images: waot::ModuleImage[>..] = [];
    for span in lines {
        let line = commands[span.start..span.end];
        var at: i64 = 0;
        if word(line,at) != "instantiate" { continue; }
        var raw: u8[>..] = [];
        if !read_file(word(line,at),raw) { exit(4); }
        var image = waot::ModuleImage {};
        let e = waot::module_envelope(raw,version,image);
        if e.len != 0 { write_stderr(e); exit(5); }
        image.start += bytes.len;
        images.push(image);
        bytes.append(raw);
    }
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng,wtype::config_all_phase3());
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings,resources: table, .. };
    var order: i64[>..] = [];
    for i in images.len { order.push(i); }
    let mapped = wcomp::native_modules(eng,inst,bytes,images,order);
    if mapped.kind != wcomp::ComponentErrorKind.None { write_stderr(mapped.message); exit(6); }
    var groups: i64[>..] = [];
    var group: i64 = -1;
    var raiser: u32 = 0;
    var host_tag: u32 = 0;
    fn callback(kind: u32, addr: u32) -> wtype::Error {
        if kind != wrt::HOST_COMPONENT { return reject(kind,addr); }
        if addr == 7 { return wtype::err_new(wtype::ErrorKind.Host,"expected failure"); }
        if addr == 0 { return wcomp::collect_native_caller(inst); }
        if addr == 2 {
            // Enter another native export on behalf of the host, take
            // its record, collect while the caller is parked, and throw
            // the same managed payload through the host trampoline.
            let thrown = wcomp::native_export(s,inst,raiser,reject);
            assert(!wtype::err_is_ok(thrown));
            let ex,found = wcomp::take_pending_exception(inst);
            assert(found);
            let collected = wcomp::collect_native_caller(inst);
            assert(wtype::err_is_ok(collected));
            print("host rethrow");
            return wcomp::throw_native_exception(inst,ex);
        }
        if addr == 4 {
            let code = s.stack[s.stack.len-1];
            let ty = wcomp::native_tag_struct_type(inst,host_tag,1);
            let fields: wtype::Value[1] = [wtype::val_i32(wtype::val_as_i32(code)*100)];
            // Leave an unreachable object ahead of the live box so
            // compaction must update the root before we throw it.
            let discarded = wcomp::with_native_struct(inst,ty,fields) { slot => wtype::err_ok() };
            assert(wtype::err_is_ok(discarded));
            let result = wcomp::with_native_struct(inst,ty,fields) { slot =>
                let old = inst.native_pins[slot];
                let collected = wcomp::collect_native_caller(inst);
                assert(wtype::err_is_ok(collected) && old != inst.native_pins[slot]);
                let v,ok = wcomp::native_struct_field(inst,slot,0);
                assert(ok && v.kind == wtype::ValKind.I32 && v.lo == fields[0].lo);
                check_weak(inst,ty,slot);
                print("host boxed throw");
                let roots: i64[1] = [slot];
                let values: wtype::Value[1] = [code];
                wcomp::throw_native_values(inst,host_tag,values,roots)
            };
            assert(inst.native_pins.len == 0);
            return result;
        }
        if addr == 3 {
            let code = s.stack[s.stack.len-1];
            let mismatch = wcomp::throw_native_values(inst,host_tag,[code,code,code]);
            assert(!wtype::err_is_ok(mismatch));
            let payload: wtype::Value[3] = [wtype::val_i64(40),wtype::val_v128(8589934593,17179869187),code];
            print("host throw");
            return wcomp::throw_native_values(inst,host_tag,payload);
        }
        if addr == 6 {
            // Echo a mixed signature from a continuation, including the
            // vector which starts eight bytes before the window boundary.
            assert(s.stack.len == 34 && s.stack[0] == wtype::val_i64(99));
            for i in 33 {
                assert(s.stack[i+1] == wtype::val_v128(i as u64,(i+100) as u64));
            }
            return wtype::err_ok();
        }
        if addr == 5 {
            // Same signature and recovery contract as the Rust wide callback.
            assert(s.stack.len == 9);
            if s.stack[0] == wtype::val_v128(0,0) {
                return wtype::err_new(wtype::ErrorKind.Host,"test host trap");
            }
            for i in 5 { s.stack[i] = s.stack[i+4]; }
            s.stack.resize(5,wtype::Value {});
            return wtype::err_ok();
        }
        if addr != 1 || s.stack.len != 2 { return reject(kind,addr); }
        let result = wtype::val_as_i32(s.stack[0])*10+wtype::val_as_i32(s.stack[1]);
        s.stack.clear();
        s.stack.push(wtype::val_i32(result));
        return wtype::err_ok();
    }
    var held = wcomp::NativeException {};
    for span in lines {
        let line = commands[span.start..span.end];
        var at: i64 = 0;
        let op = word(line,at);
        if op == "trace-imports" {
            let t: wtype::ValType[1] = [wtype::vt_i32()];
            let e1 = wrt::store_add_host_func(eng,s,"env","arm_interrupt",wrt::HOST_COMPONENT,7,[],t);
            let e2 = wrt::store_add_host_func(eng,s,"env","fail",wrt::HOST_COMPONENT,7,[],t);
            assert(wtype::err_is_ok(e1) && wtype::err_is_ok(e2));
        } else if op == "gc-import" {
            let err = wrt::store_add_host_func(eng,s,"env",word(line,at),wrt::HOST_COMPONENT,0,[],[]);
            if !wtype::err_is_ok(err) { exit(21); }
        } else if op == "window-import" {
            var types: wtype::ValType[34] = [wtype::vt_v128();34];
            types[0] = wtype::vt_i64();
            let err = wrt::store_add_host_func(eng,s,"host","echo",wrt::HOST_COMPONENT,6,types,types);
            assert(wtype::err_is_ok(err));
        } else if op == "wide-import" {
            let types: wtype::ValType[9] = [wtype::vt_v128();9];
            let err = wrt::store_add_host_func(eng,s,"host","wide",wrt::HOST_COMPONENT,5,types,types[..5]);
            assert(wtype::err_is_ok(err));
        } else if op == "new-tag" {
            let item = word(line,at);
            let name = word(line,at);
            let _,wrong = wcomp::new_native_tag(inst,groups.len,1);
            assert(wrong.kind != wcomp::ComponentErrorKind.None);
            let tag,err = wcomp::new_native_tag(inst,groups.len,0);
            assert(err.kind == wcomp::ComponentErrorKind.None);
            wrt::store_define_link(s,item,name,wrt::ExternVal { wtype::ExternalKind.Tag,tag });
            print("new tag ",tag);
        } else if op == "vector-import" {
            let item,ok = wrt::store_lookup_link(s,"peer","value");
            assert(ok && item.kind == wtype::ExternalKind.Tag);
            host_tag = item.addr;
            let types: wtype::ValType[1] = [wtype::vt_i32()];
            let err = wrt::store_add_host_func(eng,s,"peer","raise",wrt::HOST_COMPONENT,3,types,[]);
            assert(wtype::err_is_ok(err));
        } else if op == "boxed-import" {
            let item,ok = wrt::store_lookup_link(s,"host","err_tag");
            assert(ok && item.kind == wtype::ExternalKind.Tag);
            host_tag = item.addr;
            let types: wtype::ValType[1] = [wtype::vt_i32()];
            let err = wrt::store_add_host_func(eng,s,"host","throw_from_host",wrt::HOST_COMPONENT,4,types,[]);
            assert(wtype::err_is_ok(err));
        } else if op == "throw-import" {
            let item,ok = wrt::store_lookup_link(s,"host","throw_from_host");
            assert(ok && item.kind == wtype::ExternalKind.Func);
            raiser = s.funcs[item.addr].host_id;
            let types: wtype::ValType[1] = [wtype::vt_i32()];
            let err = wrt::store_add_host_func(eng,s,"host","throw_from_host",wrt::HOST_COMPONENT,2,types,[]);
            assert(wtype::err_is_ok(err));
        } else if op == "add-import" {
            let types: wtype::ValType[2] = [wtype::vt_i32();2];
            let err = wrt::store_add_host_func(eng,s,"env","host_add",wrt::HOST_COMPONENT,1,types,types[..1]);
            if !wtype::err_is_ok(err) { exit(22); }
        } else if op == "weak-table" {
            assert(inst.native_pins.len == 1);
            // Register twice to check that registration is idempotent.
            for i in 2 {
                let err = wcomp::register_native_weak_table(inst,0);
                assert(wtype::err_is_ok(err));
            }
            inst.native_pins.clear();
        } else if op == "collect" {
            let err = wcomp::collect_native_store(inst);
            if !wtype::err_is_ok(err) { print("error ",err.msg); continue; }
        } else if op == "stack-budget" {
            inst.fiber_pool.limit = number(word(line,at)) as i64;
        } else if op == "stack-size" {
            inst.fiber_pool.bytes = number(word(line,at)) as i64;
        } else if op == "warm-stacks" {
            // Inspect the free mapping, excluding its two link words.
            let pool = inst.fiber_pool;
            if pool.warm != 1 || pool.head == 0 { exit(24); }
            var data: u8[>..] = [];
            data.resize(pool.bytes+wwasi::FIBER_BUFFERS,0);
            if !wwasi::heap_copy(data,pool.head,0) || binary::u64le(data,0) != 0 ||
                binary::u64le(data,8) != (data.len as u64) { exit(25); }
            for byte in data[16..] { if byte != 0 { exit(26); } }
            print("warm ",inst.fiber_pool.warm);
        } else if op == "stacks" {
            var n: i64 = 0;
            for stack in inst.fiber_stacks { if stack.floor != 0 { n += 1; } }
            if n != inst.fiber_pool.active { exit(23); }
            print("stacks ",n);
        } else if op == "gc-count" {
            var count: u64 = 0;
            for i in inst.native_layouts.len { count += binary::u64le(inst.native_frames,inst.native_offsets[i]+56); }
            print("collections ",count);
        } else if op == "memory-budget" {
            s.limits.max_store_memory_bytes = number(word(line,at));
        } else if op == "instantiate" {
            group = wcomp::new_bag(inst.bindings);
            let e = wcomp::bind_native(eng,s,inst,groups.len,group,reject);
            groups.push(group);
            if e.kind == wcomp::ComponentErrorKind.None { print("ok"); }
            else { print("error ",first_line(e.message)); }
        } else if op == "select" {
            group = groups[number(word(line,at)) as i64];
        } else if op == "register" {
            let name = word(line,at);
            for b,i in inst.bindings.members {
                if b.group == group {
                    wrt::store_define_link(s,name,wcomp::member_name(inst.bindings,i),wcomp::core_external(b));
                }
            }
        } else if op == "take" {
            let ex,found = wcomp::take_pending_exception(inst);
            if !found { print("none"); continue; }
            let tag,valid = wcomp::native_exception_tag(inst,ex);
            assert(valid);
            let _,again = wcomp::take_pending_exception(inst);
            assert(!again);
            let _,foreign = wcomp::native_exception_tag(inst,wcomp::NativeException { ex.owner+1,ex.slot });
            assert(!foreign);
            held = ex;
            print("tag ",tag);
        } else if op == "field" {
            let v,ok = wcomp::native_exception_field(inst,held,number(word(line,at)) as i64);
            if !ok { print("absent"); continue; }
            if v.kind == wtype::ValKind.V128 { print("v128:",v.lo,":",v.hi); }
            else if v.kind == wtype::ValKind.I32 { print("i32:",v.lo); }
            else if v.kind == wtype::ValKind.I64 { print("i64:",v.lo); }
            else if v.kind == wtype::ValKind.F32 { print("f32:",v.lo); }
            else if v.kind == wtype::ValKind.F64 { print("f64:",v.lo); }
            else { exit(25); }
        } else if op == "inspect-field" {
            let index = number(word(line,at)) as i64;
            let name = word(line,at);
            let ok = wcomp::with_exception_reference(inst,held,index) { slot =>
                assert(slot == 0);
                let collected = wcomp::collect_native_store(inst);
                assert(wtype::err_is_ok(collected));
                let value,valid = wcomp::native_struct_field(inst,slot,0);
                assert(valid && value.kind == wtype::ValKind.I32 && value.lo == 90);
                if name.len == 0 { print("box ",value.lo); }
                else {
                    let pos = wcomp::binding_index(inst.bindings,group,name,wcomp::CORE_FUNC,false);
                    if pos < 0 { exit(26); }
                    let func = s.funcs[inst.bindings.members[pos].index];
                    invoke_reference(s,inst,func.host_id,"pinned");
                }
            };
            assert(ok && inst.native_pins.len == 0);
        } else if op == "export-state" {
            export_state(s,inst,group);
        } else if op == "get" {
            let pos = wcomp::binding_index(inst.bindings,group,word(line,at),wcomp::CORE_GLOBAL,false);
            if pos < 0 { exit(20); }
            let cell = inst.native_globals[inst.bindings.members[pos].index].cell;
            let offset = inst.native_offsets[0]+((cell-inst.native_layouts[0].base) as i64);
            show_reference(inst,binary::u64le(inst.native_frames,offset),false);
        } else if op == "invoke" || op == "inspect" {
            let field = word(line,at);
            let pos = wcomp::binding_index(inst.bindings,group,field,wcomp::CORE_FUNC,false);
            if pos < 0 { write_stderr(field); exit(7); }
            let func = s.funcs[inst.bindings.members[pos].index];
            let arity = word(line,at);
            if arity != "auto" && number(arity) != (func.host_results_len as u64) { exit(8); }
            if op == "inspect" {
                let arg = if at < line.len { word(line,at) } else { "" };
                invoke_reference(s,inst,func.host_id,arg);
                if arg == "pinned" { inst.native_pins.clear(); }
                continue;
            }
            s.stack.clear();
            while at < line.len {
                let arg = word(line,at);
                if arg.len > 5 && arg[..5] == "v128:" {
                    let sep = find(arg[5..],":")+5;
                    if sep < 6 { exit(9); }
                    s.stack.push(wtype::val_v128(number(arg[5..sep]),number(arg[sep+1..])));
                    continue;
                }
                let bits = number(arg[4..]);
                if arg[..4] == "i32:" { s.stack.push(wtype::val_u32(bits as u32)); }
                else if arg[..4] == "i64:" { s.stack.push(wtype::val_u64(bits)); }
                else if arg[..4] == "f32:" { s.stack.push(wtype::val_f32_bits(bits as u32)); }
                else if arg[..4] == "f64:" { s.stack.push(wtype::val_f64_bits(bits)); }
                else { exit(9); }
            }
            if s.stack.len != func.host_params_len { exit(10); }
            let err = wcomp::native_export(s,inst,func.host_id,callback);
            if !wtype::err_is_ok(err) {
                if err.msg == "test host trap" { assert(s.stack.len == 0); }
                print("trap ",first_line(err.msg));
                if err.msg == "expected failure" { write_stdout(wcomp::native_callback_backtrace(inst)); }
                continue;
            }
            assert(inst.native_callers.len == 0);
            var result: u8[>..] = [];
            result.append("ok");
            for v in s.stack { append_value(result,v); }
            print(result);
        } else { exit(11); }
    }
    wcomp::release_native(inst);
    let _,live = wcomp::native_exception_tag(inst,held);
    assert(!live);
}

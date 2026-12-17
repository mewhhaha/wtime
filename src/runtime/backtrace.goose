namespace wrt;

import std;
import types.error;
import types.types;
import decode.reader;
import runtime.store;

// Resolve optional names only for a trapped invocation. Use module-relative
// spans into the original binary and ignore malformed name subsections.
fn resolve_names(eng: const Engine&, mod_id: i64, names: wtype::Span[>..]&) -> wtype::Span {
    let me = eng.modules[mod_id];
    let absent = wtype::Span { start: -1, end: -1 };
    var module_name = absent;
    names.resize(0, absent);
    names.resize(me.functions_len + me.imported_funcs, absent);
    for i in me.customs_start..me.customs_start + me.customs_len {
        let custom = eng.pool.customs[i];
        if eng_mod_slice(eng, mod_id, custom.name) != "name" { continue; }
        var r = wdec::reader_new(eng_mod_slice(eng, mod_id, custom.data), eng.config.features);
        r.base = custom.data.start;
        while wdec::r_remaining(r) > 0 {
            let kind, _ = wdec::r_byte(r);
            let size, e = wdec::r_u32(r);
            if !wtype::err_is_ok(e) { break; }
            var sub, es = wdec::r_child(r, size);
            if !wtype::err_is_ok(es) { break; }
            if kind == 0 && module_name.start < 0 {
                let name, en = wdec::r_name_span(sub);
                if wtype::err_is_ok(en) { module_name = name; }
            } else if kind == 1 {
                let count, ec = wdec::r_u32(sub);
                if !wtype::err_is_ok(ec) { continue; }
                for j in count {
                    if j >= 1000000 { break; }
                    let f, ef = wdec::r_u32(sub);
                    if !wtype::err_is_ok(ef) { break; }
                    let name, en = wdec::r_name_span(sub);
                    if !wtype::err_is_ok(en) { break; }
                    if f < names.len && names[f].start < 0 { names[f] = name; }
                }
            }
        }
    }
    for i in me.exports_start..me.exports_start + me.exports_len {
        let ex = eng.pool.exports[i];
        if ex.kind == wtype::ExternalKind.Func && names[ex.index].start < 0 { names[ex.index] = ex.name; }
    }
    return module_name;
}

// Frame names borrow the module bytes from the Engine. The caller owns
// the frame list, so another invocation cannot overwrite a captured trace.
fn capture_backtrace(eng: const Engine&, s: const Store&, frames: wtype::BacktraceFrame[>..]&) {
    frames.clear();
    if eng.engine_id != s.engine_id { return; }
    append_backtrace(eng,s,frames);
}

fn append_backtrace(eng: const Engine&, s: const Store&, frames: wtype::BacktraceFrame[>..]&) {
    var prev: i64 = -1;
    var module_name = wtype::Span {};
    var names: wtype::Span[>..] = [];
    for i in s.trap_funcs.len {
        let f = s.trap_funcs[i];
        let mid = f.mod_id;
        if prev != mid {
            module_name = resolve_names(eng, mid, names);
            prev = mid;
        }
        let idx = f.local_idx + eng.modules[mid].imported_funcs;
        frames.push(wtype::BacktraceFrame {
            func_index: idx as u32,
            instance: f.inst_id,
            func_name: if names[idx].start >= 0 { eng_mod_slice(eng, mid, names[idx]) } else { "" },
            module_name: if module_name.start >= 0 { eng_mod_slice(eng, mid, module_name) } else { "" },
            has_func_name: names[idx].start >= 0,
            has_module_name: module_name.start >= 0,
        });
    }
}

fn format_backtrace(eng: const Engine&, s: const Store&, out: u8[>..]&) {
    if s.trap_funcs.len == 0 || eng.engine_id != s.engine_id { return; }
    var frames: wtype::BacktraceFrame[>..] = [];
    capture_backtrace(eng, s, frames);
    out.append("\nwasm backtrace:");
    for i in frames.len { wtype::format_frame(out, i, frames[i]); }
}

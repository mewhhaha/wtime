namespace wbind;

import std;
import component.wit;
import bindgen.ident;
import bindgen.world;

// Text emitted into the user's Rust guest, independent of the selected world.
let GUEST_RUNTIME = embed_file("guest_runtime.txt");

let GUEST_ALLOW = "#[allow(unused_parens, unused_mut, unused_variables, clippy::all)]\n";

fn core_type(ty: const u8[:]) -> const u8[:] {
    if ty == "f32" || ty == "f64" { return ty; }
    if ty == "u64" || ty == "s64" { return "i64"; }
    return "i32";
}

fn guest_signature(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, params: Names&) {
    out.push('(');
    for j in f.params_len {
        if j != 0 { out.append(", "); }
        let p = doc.params[f.params_start+j];
        var base: u8[>..] = [];
        rust_ident(base, wcomp::wit_str(doc, p.name));
        let id = unique(params, base);
        format(out, at_name(params, id), ": ");
        rust_type(out, wcomp::wit_str(doc, p.ty));
    }
    out.push(')');
    if f.has_result {
        out.append(" -> ");
        rust_type(out, wcomp::wit_str(doc, f.result_ty));
    }
}

// String parameters flatten to a pointer and a byte length. An indirect
// result adds an argument to imports, but becomes the result of exports.
fn guest_core_signature(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc,
    prefix: const u8[:], importing: bool, err: u8[>..]&) -> i64 {
    out.push('(');
    var n: i64 = 0;
    for i in f.params_start..f.params_start+f.params_len {
        let ty = wcomp::wit_str(doc, doc.params[i].ty);
        let width: i64 = if ty == "string" { 2 } else { 1 };
        for j in width {
            if n != 0 { out.append(", "); }
            format(out, prefix, n, ": ", core_type(ty));
            n += 1;
        }
    }
    if n > 16 && err.len == 0 { err.append("unsupported WIT feature: spilled guest parameters"); }
    let ret = wcomp::wit_str(doc, f.result_ty);
    if importing && ret == "string" {
        if n > 0 { out.append(", "); }
        format(out, prefix, n, ": i32");
        n += 1;
    }
    out.push(')');
    if f.has_result && !(importing && ret == "string") { format(out, " -> ", core_type(ret)); }
    return n;
}

fn guest_lift(out: u8[>..]&, rt: const u8[:], ty: const u8[:], raw: const u8[:]) {
    if ty == "s32" || ty == "s64" || ty == "f32" || ty == "f64" { out.append(raw); }
    else if ty == "bool" { format(out, "(", raw, ") != 0"); }
    else if ty == "char" { format(out, rt, "::char_from_i32(", raw, ")"); }
    else {
        format(out, "(", raw, ") as ");
        rust_type(out, ty);
    }
}

fn guest_lower(out: u8[>..]&, ty: const u8[:], value: const u8[:]) {
    if ty == "f32" || ty == "f64" { out.append(value); }
    else if ty == "bool" { format(out, "i32::from(", value, ")"); }
    else if ty == "char" { format(out, "(", value, ") as u32 as i32"); }
    else { format(out, "(", value, ") as ", core_type(ty)); }
}

fn guest_import(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, link: const u8[:],
    method: const u8[:], rt: const u8[:], err: u8[>..]&) {
    let name = wcomp::wit_str(doc, f.name);
    let ret = wcomp::wit_str(doc, f.result_ty);
    var params = Names {};
    format(out, "/// Safe guest wrapper for imported WIT function \x60", name, "\x60.\n", GUEST_ALLOW, "pub fn ", method);
    guest_signature(out, doc, f, params);
    format(out, " {\n    #[link(wasm_import_module = \"", link, "\")]\n    unsafe extern \"C\" {\n        #[link_name = \"", name, "\"]\n        fn __wtime_imp");
    guest_core_signature(out, doc, f, "a", true, err);
    out.append(";\n    }\n    let mut __wtime_cleanup: ::std::vec::Vec<(*mut u8, usize, usize)> = ::std::vec::Vec::new();\n");
    var args: u8[>..] = [];
    var temp: i64 = 0;
    for i in f.params_len {
        let ty = wcomp::wit_str(doc, doc.params[f.params_start+i].ty);
        let value = at_name(params, i);
        if i > 0 { args.append(", "); }
        if ty == "string" {
            format(out, "    let __wtime_sv_", temp, " = ", value, ";\n    let (__wtime_sl_", temp, ", _) = ", rt,
                "::checked_list_byte_len(__wtime_sv_", temp, ".len(), 1, 1);\n    let __wtime_sp_", temp,
                " = __wtime_sv_", temp, ".as_ptr() as usize as i32;\n");
            format(args, "__wtime_sp_", temp, ", __wtime_sl_", temp);
            temp += 1;
        } else { guest_lower(args, ty, value); }
    }
    if ret == "string" {
        format(out, "    let mut __wtime_ret_area = ", rt, "::RetArea::<8>([0u8; 8]);\n");
        if args.len > 0 { args.append(", "); }
        args.append("__wtime_ret_area.0.as_mut_ptr() as usize as i32");
    }
    out.append("    // SAFETY: All Canonical ABI arguments and return area pointers are valid for this call.\n    ");
    if f.has_result && ret != "string" { out.append("let __wtime_raw_ret = "); }
    format(out, "unsafe { __wtime_imp(", args, ") };\n    for (__wtime_ptr, __wtime_sz, __wtime_al) in __wtime_cleanup {\n");
    format(out, "        // SAFETY: Buffer was allocated by \x60", rt, "::alloc_bytes\x60 for this call.\n        unsafe { ", rt, "::dealloc_bytes(__wtime_ptr, __wtime_sz, __wtime_al) };\n    }\n");
    if ret == "string" {
        format(out, "    let __wtime_src_", temp, ": *const u8 = __wtime_ret_area.0.as_ptr();\n    unsafe { ", rt,
            "::lift_string(", rt, "::read_u32(__wtime_src_", temp, ") as i32, ", rt, "::read_u32(__wtime_src_", temp, ".add(4)) as i32) }\n");
    } else if f.has_result {
        out.append("    ");
        guest_lift(out, rt, ret, "__wtime_raw_ret");
        out.push('\n');
    }
    out.append("}\n\n");
}

fn guest_export(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, method: const u8[:],
    helper: const u8[:], trait_name: const u8[:], rt: const u8[:], err: u8[>..]&) {
    format(out, "#[doc(hidden)]\n", GUEST_ALLOW, "pub unsafe fn _export_", helper, "<__WtimeT: ", trait_name, ">");
    guest_core_signature(out, doc, f, "__wtime_arg", false, err);
    out.append(" {\n");
    var slot: i64 = 0;
    for i in f.params_len {
        let ty = wcomp::wit_str(doc, doc.params[f.params_start+i].ty);
        format(out, "    let __wtime_param_", i, " = ");
        if ty == "string" {
            format(out, "unsafe { ", rt, "::lift_string(__wtime_arg", slot, ", __wtime_arg", slot+1, ") }");
            slot += 2;
        } else {
            var raw: u8[>..] = [];
            format(raw, "__wtime_arg", slot);
            guest_lift(out, rt, ty, raw);
            slot += 1;
        }
        out.append(";\n");
    }
    out.append("    ");
    if f.has_result { out.append("let __wtime_res = "); }
    format(out, "<__WtimeT as ", trait_name, ">::", method, "(");
    for i in f.params_len {
        if i > 0 { out.append(", "); }
        format(out, "__wtime_param_", i);
    }
    out.append(");\n");
    let ret = wcomp::wit_str(doc, f.result_ty);
    if ret == "string" {
        let t = f.params_len;
        format(out, "    static __WTIME_RET: ", rt, "::SyncRetArea<8> = ", rt, "::SyncRetArea::new();\n    let __wtime_rptr = __WTIME_RET.as_mut_ptr();\n");
        format(out, "    let __wtime_dst_", t, ": *mut u8 = __wtime_rptr;\n    let (__wtime_msp_", t+1, ", __wtime_msl_", t+1, ") = ", rt, "::leak_string(__wtime_res);\n");
        format(out, "    unsafe { ", rt, "::write_u32(__wtime_dst_", t, ", __wtime_msp_", t+1, " as u32); ", rt, "::write_u32(__wtime_dst_", t, ".add(4), __wtime_msl_", t+1, " as u32); }\n    __wtime_rptr as usize as i32\n}\n\n");
        format(out, "#[doc(hidden)]\n", GUEST_ALLOW, "pub unsafe fn _post_return_", helper, "(__wtime_ret_ptr: i32) {\n");
        out.append("    let __wtime_ptr = __wtime_ret_ptr as u32 as usize as *const u8;\n    let __wtime_pp_0: *const u8 = __wtime_ptr;\n");
        format(out, "    unsafe { ", rt, "::dealloc_bytes(", rt, "::read_u32(__wtime_pp_0) as usize as *mut u8, ", rt, "::read_u32(__wtime_pp_0.add(4)) as usize, 1) };\n");
    } else if f.has_result {
        out.append("    ");
        guest_lower(out, ret, "__wtime_res");
        out.push('\n');
    }
    out.append("}\n\n");
}

fn guest_shim(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, helper: const u8[:],
    module_name: const u8[:], link: const u8[:], err: u8[>..]&) {
    var symbol: u8[>..] = [];
    var export_name: u8[>..] = [];
    var path: u8[>..] = [];
    if module_name.len > 0 {
        format(path, module_name, "::");
        format(export_name, link, "#");
    }
    export_name.append(wcomp::wit_str(doc, f.name));
    format(symbol, "__wtime_exp_", if module_name.len > 0 { plain(module_name) } else { "root" }, "_", helper);
    let extern_decl = "\")]\n        #[allow(clippy::missing_safety_doc)]\n        pub unsafe extern \"C\" fn ";
    format(out, "        #[unsafe(export_name = \"", export_name, extern_decl, symbol);
    let count = guest_core_signature(out, doc, f, "arg", false, err);
    out.append(" {\n            // SAFETY: Host invokes this Canonical ABI export with valid core arguments.\n");
    format(out, "            unsafe { $($path)*::", path, "_export_", helper, "::<$ty>(");
    for j in count {
        if j != 0 { out.append(", "); }
        format(out, "arg", j);
    }
    out.append(") }\n        }\n");
    if wcomp::wit_str(doc, f.result_ty) == "string" {
        format(out, "        #[unsafe(export_name = \"cabi_post_", export_name, extern_decl, symbol, "_post(ret_ptr: i32) {\n");
        out.append("            // SAFETY: Host invokes \x60cabi_post_*\x60 with the pointer returned by the export.\n");
        format(out, "            unsafe { $($path)*::", path, "_post_return_", helper, "(ret_ptr) }\n        }\n");
    }
}

fn guest_macro(out: u8[>..]&, world: const u8[:], primary: bool, shims: const u8[:]) {
    var alias: u8[>..] = [];
    format(alias, "export_", plain(world));
    let name = if primary { "export" } else { alias[..] };
    out.append("/// Exports a guest implementation type \x60$ty\x60 using Component Model Canonical ABI shims\n/// (\x60cabi_realloc\x60, exported entry points, and \x60cabi_post_*\x60 cleanup shims).\n#[allow(unused_macros)]\n");
    format(out, "macro_rules! ", name, " {\n    ($ty:ty) => {\n        ", name, "!($ty, with_types_in self);\n    };\n    ($ty:ty, with_types_in $($path:tt)*) => {\n");
    out.append("        #[unsafe(export_name = \"cabi_realloc\")]\n        #[allow(clippy::missing_safety_doc)]\n        pub unsafe extern \"C\" fn __wtime_cabi_realloc(\n");
    out.append("            old_ptr: *mut u8,\n            old_size: usize,\n            align: usize,\n            new_size: usize,\n        ) -> *mut u8 {\n");
    out.append("            // SAFETY: Delegates to generated Canonical ABI allocator helper.\n            unsafe { $($path)*::_rt::cabi_realloc(old_ptr, old_size, align, new_size) }\n        }\n");
    format(out, shims, "    };\n}\n#[allow(unused_imports)]\npub(crate) use ", name, ";\n\n");
    if primary && world.len > 0 {
        format(out, "/// World-specific alias for [\x60export!\x60].\n#[allow(unused_macros)]\nmacro_rules! ", alias,
            " {\n    ($($t:tt)*) => { export!($($t)*); };\n}\n#[allow(unused_imports)]\npub(crate) use ", alias, ";\n\n");
    }
}

fn guest_functions(out: u8[>..]&, shims: u8[>..]&, doc: const wcomp::WitDoc&, imports: const i64[:], exports: const i64[:],
    link: const u8[:], module_name: const u8[:], primary: bool, err: u8[>..]&) {
    let iface = module_name.len > 0;
    let rt = if iface { "super::_rt" } else { "_rt" };
    var used = Names {};
    for id in imports {
        let f = doc.funcs[id];
        var base: u8[>..] = [];
        if !primary {
            var combined: u8[>..] = [];
            format(combined, link, "-", wcomp::wit_str(doc, f.name));
            rust_ident(base, combined);
        } else { method_ident(base, wcomp::wit_str(doc, f.name)); }
        let idx = unique(used, base);
        guest_import(out, doc, f, if iface { link } else { "$root" }, at_name(used, idx), rt, err);
    }
    if exports.len == 0 { return; }
    var trait_name: u8[>..] = [];
    var prefix: u8[>..] = [];
    if !primary {
        rust_ident(trait_name, link, IdentCase.Camel);
        var snake: u8[>..] = [];
        rust_ident(snake, link);
        format(prefix, plain(snake), "_");
    }
    trait_name.append("Guest");
    format(out, "/// Guest implementation trait for ", if iface { "exported WIT interface" } else { "direct exports of WIT world" },
        " \x60", link, "\x60.\npub trait ", trait_name, " {\n");
    var methods = Names {};
    for id in exports {
        let f = doc.funcs[id];
        let name = wcomp::wit_str(doc, f.name);
        var base: u8[>..] = [];
        method_ident(base, name);
        let idx = unique(methods, base);
        format(out, "    /// Exported WIT function \x60", name, "\x60.\n    fn ", at_name(methods, idx));
        var params = Names {};
        guest_signature(out, doc, f, params);
        out.append(";\n");
    }
    out.append("}\n\n");
    for i in exports.len {
        let f = doc.funcs[exports[i]];
        let method = at_name(methods, i);
        var helper: u8[>..] = [];
        format(helper, prefix, plain(method));
        guest_export(out, doc, f, method, helper, trait_name, rt, err);
        guest_shim(shims, doc, f, helper, module_name, link, err);
    }
}

// Named interfaces share a module across worlds. An inline interface belongs
// to one world and direction even when other items use the same local name.
struct GuestModule {
    name: i64 = -1,
    imports: bool = false,
    exports: bool = false,
    start: i64 = 0,
    end: i64 = 0,
}

fn guest_module_name(names: Names&, name: const u8[:], world: const u8[:], importing: bool) -> i64 {
    var base: u8[>..] = [];
    module_ident(base, name);
    for attempt in 2 {
        var found = false;
        for i in names.ends.len {
            if at_name(names, i) == base { found = true; break; }
        }
        if !found { break; }
        var qualified: u8[>..] = [];
        format(qualified, world, "-", name);
        if attempt == 1 { qualified.append(if importing { "-import" } else { "-export" }); }
        base.clear();
        rust_ident(base, qualified);
    }
    return unique(names, base);
}

fn guest_modules(doc: const wcomp::WitDoc&, order: const i64[:], names: Names&, modules: GuestModule[>..]&, sorted: i64[>..]&) {
    for iface in doc.interfaces {
        var m = GuestModule {};
        if !iface.inline_item && wcomp::wit_str(doc, iface.package_name) == wcomp::wit_str(doc, doc.package_name) {
            m.name = guest_module_name(names, wcomp::wit_str(doc, iface.name), "", false);
            m.imports = order.len == 0;
            m.exports = order.len == 0;
        }
        modules.push(m);
    }
    for idx in order {
        let w = doc.worlds[idx];
        for i in w.imports_start..w.exports_start+w.exports_len {
            let item = doc.world_items[i];
            if item.iface < 0 { continue; }
            var m = modules[item.iface];
            if m.name < 0 {
                m.name = guest_module_name(names, wcomp::wit_str(doc, item.name), wcomp::wit_str(doc, w.name), i < w.exports_start);
            }
            if i < w.exports_start { m.imports = true; }
            else { m.exports = true; }
            modules[item.iface] = m;
        }
    }
    for i in modules.len {
        if modules[i].name < 0 { continue; }
        var j = sorted.len;
        sorted.push(i);
        while j > 0 && earlier(at_name(names, modules[i].name), at_name(names, modules[sorted[j-1]].name)) {
            sorted[j] = sorted[j-1];
            j -= 1;
        }
        sorted[j] = i;
    }
}

fn generate_guest(doc: const wcomp::WitDoc&, order: const i64[:], out: u8[>..]&, err: u8[>..]&) {
    out.append("// @generated by wtime-bindgen v0.15.0 (guest bindings)\n");
    if doc.has_package { format(out, "// WIT package: ", wcomp::wit_str(doc, doc.package_name), "\n"); }
    out.append("// Do not edit by hand.\n\n");
    out.append(GUEST_RUNTIME);
    out.push('\n');
    var names = Names {};
    var modules: GuestModule[>..] = [];
    var sorted: i64[>..] = [];
    var interface_shims: u8[>..] = [];
    guest_modules(doc, order, names, modules, sorted);
    for idx in sorted {
        let iface = doc.interfaces[idx];
        let m = modules[idx];
        let module_name = at_name(names, m.name);
        var link: u8[>..] = [];
        interface_id(doc, iface, link);
        format(out, "/// Generated guest bindings for WIT interface \x60", link, "\x60.\n#[allow(dead_code, unused_imports, unused_variables, clippy::all)]\npub mod ", module_name, " {\n");
        format(out, "    /// Canonical WIT interface identifier used during component linking.\n    pub const INTERFACE_NAME: &str = \"", link, "\";\n\n");
        if iface.types_len > 0 || iface.uses_len > 0 { err.append("unsupported WIT feature: guest interface types"); return; }
        var imports: i64[>..] = [];
        var exports: i64[>..] = [];
        if m.imports { interface_functions(doc, iface, imports, err); }
        if m.exports { interface_functions(doc, iface, exports, err); }
        if err.len > 0 { return; }
        var body: u8[>..] = [];
        modules[idx].start = interface_shims.len;
        guest_functions(body, interface_shims, doc, imports, exports, link, module_name, true, err);
        modules[idx].end = interface_shims.len;
        if err.len > 0 { return; }
        for i in body.len {
            if body[i] != '\n' && (i == 0 || body[i-1] == '\n') { out.append("    "); }
            out.push(body[i]);
        }
        out.append("}\n\n");
    }
    if order.len == 0 && interface_shims.len > 0 { guest_macro(out, "", true, interface_shims); }
    for i in order.len {
        let w = doc.worlds[order[i]];
        let name = wcomp::wit_str(doc, w.name);
        var imports: i64[>..] = [];
        var exports: i64[>..] = [];
        collect_functions(doc, w.imports_start, w.imports_len, imports, err);
        collect_functions(doc, w.exports_start, w.exports_len, exports, err);
        if err.len > 0 { return; }
        var shims: u8[>..] = [];
        guest_functions(out, shims, doc, imports, exports, name, "", i == 0, err);
        if err.len > 0 { return; }
        for j in w.exports_start..w.exports_start+w.exports_len {
            let item = doc.world_items[j];
            if item.iface < 0 { continue; }
            let m = modules[item.iface];
            shims.append(interface_shims[m.start..m.end]);
        }
        var snake: u8[>..] = [];
        rust_ident(snake, name);
        guest_macro(out, snake, i == 0, shims);
    }
}

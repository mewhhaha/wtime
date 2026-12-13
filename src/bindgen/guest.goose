namespace wbind;

import std;
import component.wit;
import bindgen.ident;
import bindgen.world;
import bindgen.guest_types;
import bindgen.flags;
import component.layout;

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
        guest_type(out, doc, f.scope, wcomp::wit_str(doc, p.ty));
    }
    out.push(')');
    if f.has_result {
        out.append(" -> ");
        guest_type(out, doc, f.scope, wcomp::wit_str(doc, f.result_ty));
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
        let layout = guest_layout(doc, f.scope, ty);
        if layout.flat == 0 { err.append("unsupported WIT feature: guest parameter type"); return 0; }
        if layout.optional {
            for j in layout.flat {
                if n != 0 { out.append(", "); }
                format(out, prefix, n, ": ", if j == 0 { "i32" } else { core_type(ty[7..ty.len-1]) });
                n += 1;
            }
            continue;
        }
        let count = if layout.definition < 0 || layout.flags { 1 } else { doc.typedefs[layout.definition].fields_len };
        for j in count {
            let field = guest_field(doc, layout, ty, j);
            let width = guest_leaf(doc, f.scope, field).flat;
            for k in width {
                if n != 0 { out.append(", "); }
                format(out, prefix, n, ": ", core_type(field));
                n += 1;
            }
        }
    }
    if n > 16 && err.len == 0 { err.append("unsupported WIT feature: spilled guest parameters"); }
    let ret = wcomp::wit_str(doc, f.result_ty);
    let result = guest_layout(doc, f.scope, ret);
    if f.has_result && result.flat == 0 { err.append("unsupported WIT feature: guest result type"); return 0; }
    if importing && result.flat > 1 {
        if n > 0 { out.append(", "); }
        format(out, prefix, n, ": i32");
        n += 1;
    }
    out.push(')');
    if result.flat == 1 { format(out, " -> ", core_type(guest_field(doc, result, ret, 0))); }
    else if !importing && result.flat > 1 { out.append(" -> i32"); }
    return n;
}

fn guest_lift(out: u8[>..]&, rt: const u8[:], ty: const u8[:], raw: const u8[:]) {
    if guest_handle(ty) {
        out.push('<');
        guest_scalar_type(out, ty, rt != "_rt");
        format(out, ">::new((", raw, ") as u32)");
    } else if ty == "s32" || ty == "s64" || ty == "f32" || ty == "f64" { out.append(raw); }
    else if ty == "bool" { format(out, "(", raw, ") != 0"); }
    else if ty == "char" { format(out, rt, "::char_from_i32(", raw, ")"); }
    else {
        format(out, "(", raw, ") as ");
        rust_type(out, ty);
    }
}

fn guest_lower(out: u8[>..]&, ty: const u8[:], value: const u8[:]) {
    if guest_handle(ty) { format(out, "(", value, ").raw() as i32"); }
    else if ty == "f32" || ty == "f64" { out.append(value); }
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
    if err.len > 0 { return; }
    var args: u8[>..] = [];
    var temp: i64 = 0;
    for i in f.params_len {
        let ty = wcomp::wit_str(doc, doc.params[f.params_start+i].ty);
        guest_lower_flat(out, args, doc, f.scope, ty, at_name(params, i), rt, temp, true);
    }
    let result = guest_layout(doc, f.scope, ret);
    if result.flat > 1 {
        format(out, "    let mut __wtime_ret_area = ", rt, "::RetArea::<", result.size, ">([0u8; ", result.size, "]);\n");
        if args.len > 0 { args.append(", "); }
        args.append("__wtime_ret_area.0.as_mut_ptr() as usize as i32");
    }
    out.append("    // SAFETY: All Canonical ABI arguments and return area pointers are valid for this call.\n    ");
    if result.flat == 1 { out.append("let __wtime_raw_ret = "); }
    format(out, "unsafe { __wtime_imp(", args, ") };\n    for (__wtime_ptr, __wtime_sz, __wtime_al) in __wtime_cleanup {\n");
    format(out, "        // SAFETY: Buffer was allocated by \x60", rt, "::alloc_bytes\x60 for this call.\n        unsafe { ", rt, "::dealloc_bytes(__wtime_ptr, __wtime_sz, __wtime_al) };\n    }\n");
    if f.has_result {
        var expr: u8[>..] = [];
        var slot: i64 = 0;
        guest_decode(out, expr, doc, f.scope, ret, rt, slot, temp, true);
        format(out, "    ", expr, "\n");
    }
    out.append("}\n\n");
}

fn guest_export(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, method: const u8[:],
    helper: const u8[:], trait_name: const u8[:], rt: const u8[:], err: u8[>..]&) {
    format(out, "#[doc(hidden)]\n", GUEST_ALLOW, "pub unsafe fn _export_", helper, "<__WtimeT: ", trait_name, ">");
    guest_core_signature(out, doc, f, "__wtime_arg", false, err);
    out.append(" {\n");
    if err.len > 0 { return; }
    var slot: i64 = 0;
    var temp: i64 = 0;
    var args: u8[>..] = [];
    for i in f.params_len {
        let ty = wcomp::wit_str(doc, doc.params[f.params_start+i].ty);
        var expr: u8[>..] = [];
        guest_decode(out, expr, doc, f.scope, ty, rt, slot, temp, false);
        format(out, "    let __wtime_param_", temp, " = ", expr, ";\n");
        if i > 0 { args.append(", "); }
        format(args, "__wtime_param_", temp);
        temp += 1;
    }
    out.append("    ");
    if f.has_result { out.append("let __wtime_res = "); }
    format(out, "<__WtimeT as ", trait_name, ">::", method, "(", args, ");\n");
    let ret = wcomp::wit_str(doc, f.result_ty);
    let result = guest_layout(doc, f.scope, ret);
    if result.flat > 1 {
        format(out, "    static __WTIME_RET: ", rt, "::SyncRetArea<", result.size, "> = ", rt, "::SyncRetArea::new();\n    let __wtime_rptr = __WTIME_RET.as_mut_ptr();\n");
        guest_store_result(out, doc, f.scope, result, ret, rt, temp);
        out.append("    __wtime_rptr as usize as i32\n}\n\n");
        format(out, "#[doc(hidden)]\n", GUEST_ALLOW, "pub unsafe fn _post_return_", helper, "(__wtime_ret_ptr: i32) {\n");
        guest_post_return(out, doc, f.scope, result, rt);
    } else if f.has_result {
        var expr: u8[>..] = [];
        guest_lower_flat(out, expr, doc, f.scope, ret, "__wtime_res", rt, temp, false);
        format(out, "    ", expr, "\n");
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
    if guest_layout(doc, f.scope, wcomp::wit_str(doc, f.result_ty)).flat > 1 {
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
        if err.len > 0 { return; }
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
        if err.len > 0 { return; }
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

fn generate_guest(doc: const wcomp::WitDoc&, opts: Options, order: const i64[:], out: u8[>..]&, err: u8[>..]&) {
    out.append("// @generated by wtime-bindgen v0.15.0 (guest bindings)\n");
    if doc.has_package { format(out, "// WIT package: ", wcomp::wit_str(doc, doc.package_name), "\n"); }
    out.append("// Do not edit by hand.\n\n");
    out.append(GUEST_RUNTIME);
    out.push('\n');
    guest_handles(out, doc, order);
    guest_world_types(out, doc, order, err);
    if err.len > 0 { return; }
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
        guest_types(out, doc, idx, opts.serde, err);
        if err.len > 0 { return; }
        var imports: i64[>..] = [];
        var exports: i64[>..] = [];
        if m.imports { interface_functions(doc, iface, imports, err, true); }
        if m.exports { interface_functions(doc, iface, exports, err, true); }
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
        collect_functions(doc, w.imports_start, w.imports_len, imports, err, true);
        collect_functions(doc, w.exports_start, w.exports_len, exports, err, true);
        if err.len > 0 { return; }
        var shims: u8[>..] = [];
        guest_functions(out, shims, doc, imports, exports, name, "", i == 0, err);
        if err.len > 0 { return; }
        var ordered: i64[>..] = [];
        for j in w.exports_start..w.exports_start+w.exports_len {
            let item = doc.world_items[j];
            if item.iface < 0 { continue; }
            var key: u8[>..] = [];
            interface_id(doc, doc.interfaces[item.iface], key);
            var k = ordered.len;
            ordered.push(item.iface);
            while k > 0 {
                var prev: u8[>..] = [];
                interface_id(doc, doc.interfaces[ordered[k-1]], prev);
                if !earlier(key, prev) { break; }
                ordered[k] = ordered[k-1];
                k -= 1;
            }
            ordered[k] = item.iface;
        }
        for id in ordered {
            let m = modules[id];
            shims.append(interface_shims[m.start..m.end]);
        }
        var snake: u8[>..] = [];
        rust_ident(snake, name);
        guest_macro(out, snake, i == 0, shims);
    }
}

fn guest_field(doc: const wcomp::WitDoc&, layout: GuestLayout, ty: const u8[:], i: i64) -> const u8[:] {
    if layout.definition < 0 || layout.flags { return ty; }
    return wcomp::wit_str(doc, doc.params[doc.typedefs[layout.definition].fields_start+i].ty);
}

fn guest_field_name(out: u8[>..]&, doc: const wcomp::WitDoc&, layout: GuestLayout, i: i64) {
    rust_ident(out, wcomp::wit_str(doc, doc.params[doc.typedefs[layout.definition].fields_start+i].name));
}

fn guest_lower_flat(out: u8[>..]&, args: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:],
    value: const u8[:], rt: const u8[:], temp: i64&, importing: bool) {
    let layout = guest_layout(doc, scope, ty);
    if layout.optional {
        let inner = ty[7..ty.len-1];
        let core = core_type(inner);
        var tuple: u8[>..] = [];
        for i in layout.flat {
            if i > 0 { tuple.append(", "); }
            format(tuple, "__wtime_opt_", temp, "_", i);
        }
        temp += 1;
        if args.len > 0 { args.append(", "); }
        args.append(tuple);
        format(out, "    let (", tuple, ") = match &(", value, ") {\n        ::core::option::Option::None => (0i32, ");
        if inner == "string" { out.append("0i32, 0i32"); }
        else { format(out, if core[0] == 'f' { "0.0" } else { "0" }, core); }
        out.append("),\n        ::core::option::Option::Some(__wtime_inner) => {\n");
        if inner == "string" {
            format(out, "            let __wtime_sv_", temp, " = __wtime_inner;\n            let (__wtime_sl_", temp, ", _) = ", rt,
                "::checked_list_byte_len(__wtime_sv_", temp, ".len(), 1, 1);\n            let __wtime_sp_", temp,
                " = __wtime_sv_", temp, ".as_ptr() as usize as i32;\n            (1i32, __wtime_sp_", temp, ", __wtime_sl_", temp, ")");
            temp += 1;
        } else {
            out.append("            (1i32, ");
            guest_lower(out, inner, "*__wtime_inner");
            out.push(')');
        }
        out.append("\n        }\n    };\n");
        return;
    }
    let record = layout.definition >= 0 && !layout.flags;
    let count = if record { doc.typedefs[layout.definition].fields_len } else { 1 };
    let rec = temp;
    if record {
        format(out, "    let __wtime_rec_", rec, " = ", if importing { "&" } else { "" }, "(", value, ");\n");
        temp += 1;
    }
    for i in count {
        if args.len > 0 { args.append(", "); }
        let field = guest_field(doc, layout, ty, i);
        let leaf = guest_leaf(doc, scope, field);
        var raw: u8[>..] = [];
        if record {
            if field == "string" { raw.append("(&"); }
            format(raw, "__wtime_rec_", rec, ".");
            guest_field_name(raw, doc, layout, i);
            if field == "string" { raw.push(')'); }
        } else { raw.append(value); }
        if field == "string" {
            format(out, "    let __wtime_sv_", temp, " = ", raw, ";\n    let (__wtime_sl_", temp, ", _) = ", rt,
                "::checked_list_byte_len(__wtime_sv_", temp, ".len(), 1, 1);\n    let __wtime_sp_", temp,
                " = __wtime_sv_", temp, ".as_ptr() as usize as i32;\n");
            format(args, "__wtime_sp_", temp, ", __wtime_sl_", temp);
            temp += 1;
        } else if leaf.flags { flags_encode(out, args, rt, leaf.flat, leaf.size, raw, -1, temp); }
        else { guest_lower(args, field, raw); }
    }
}

fn guest_read(out: u8[>..]&, rt: const u8[:], ty: const u8[:], src: i64) {
    if ty == "string" {
        format(out, "unsafe { ", rt, "::lift_string(", rt, "::read_u32(__wtime_src_", src, ") as i32, ", rt, "::read_u32(__wtime_src_", src, ".add(4)) as i32) }");
        return;
    }
    let handle = guest_handle(ty);
    if handle {
        out.push('<');
        guest_scalar_type(out, ty, rt != "_rt");
        out.append(">::new(");
    } else if ty == "char" { format(out, rt, "::char_from_i32("); }
    else if ty[0] == 'f' { format(out, ty, "::from_bits("); }
    format(out, "unsafe { ", rt, "::read_u", wcomp::canon_prim_size(ty)*8, "(__wtime_src_", src, ") }");
    if handle || ty[0] == 'f' { out.push(')'); }
    else if ty == "char" { out.append(" as i32)"); }
    else if ty == "bool" { out.append(" != 0"); }
    else if ty[0] == 's' { format(out, " as i", ty[1..]); }
}

fn guest_decode(out: u8[>..]&, expr: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:],
    rt: const u8[:], slot: i64&, temp: i64&, importing: bool) {
    let layout = guest_layout(doc, scope, ty);
    let memory = importing && layout.flat > 1;
    let record = layout.definition >= 0 && !layout.flags;
    let count = if record { doc.typedefs[layout.definition].fields_len } else { 1 };
    let src = temp;
    if memory {
        format(out, "    let __wtime_src_", src, ": *const u8 = __wtime_ret_area.0.as_ptr();\n");
        temp += 1;
    }
    if layout.optional {
        let inner = ty[7..ty.len-1];
        format(expr, if memory { "__wtime_mlopt_" } else { "__wtime_lopt_" }, temp);
        temp += 1;
        format(out, "    let ", expr, " = match ");
        if memory { format(out, "unsafe { ", rt, "::read_u8(__wtime_src_", src, ") }"); }
        else { format(out, "(__wtime_arg", slot, ") as u32"); }
        out.append(" {\n        0 => ::core::option::Option::None,\n        1 => {\n");
        if memory {
            format(out, "            let __wtime_src_", temp, ": *const u8 = unsafe { __wtime_src_", src, ".add(", layout.align, ") };\n");
        }
        out.append("            ::core::option::Option::Some(");
        if memory { guest_read(out, rt, inner, temp); temp += 1; }
        else if inner == "string" { format(out, "unsafe { ", rt, "::lift_string(__wtime_arg", slot+1, ", __wtime_arg", slot+2, ") }"); }
        else {
            var raw: u8[>..] = [];
            format(raw, "__wtime_arg", slot+1);
            guest_lift(out, rt, inner, raw);
        }
        out.append(")\n        }\n        _ => ::core::panic!(\"invalid option discriminant\"),\n    };\n");
        slot += layout.flat;
        return;
    }
    if record {
        guest_type(expr, doc, scope, ty);
        expr.append(" { ");
    }
    var offset: i64 = 0;
    for i in count {
        let field = guest_field(doc, layout, ty, i);
        let leaf = guest_leaf(doc, scope, field);
        var val: u8[>..] = [];
        if memory {
            if record {
                offset = abi_align(offset, leaf.align);
                format(out, "    let __wtime_src_", temp, ": *const u8 = unsafe { __wtime_src_", src, ".add(", offset, ") };\n");
                temp += 1;
                offset += leaf.size;
            }
        }
        if leaf.flags {
            var label: u8[>..] = [];
            guest_type(label, doc, scope, field);
            flags_decode(val, rt, leaf.flat, leaf.size, label, memory, if memory { temp-1 } else { slot }, importing);
            slot += leaf.flat;
        } else if memory { guest_read(val, rt, field, temp-1);
        } else if field == "string" {
            format(val, "unsafe { ", rt, "::lift_string(__wtime_arg", slot, ", __wtime_arg", slot+1, ") }");
            slot += 2;
        } else {
            var raw: u8[>..] = [];
            if importing { raw.append("__wtime_raw_ret"); }
            else { format(raw, "__wtime_arg", slot); }
            guest_lift(val, rt, field, raw);
            slot += 1;
        }
        if record {
            let prefix = if memory { "__wtime_mrf_" } else { "__wtime_rf_" };
            format(out, "    let ", prefix, temp, " = ", val, ";\n");
            if i > 0 { expr.append(", "); }
            guest_field_name(expr, doc, layout, i);
            format(expr, ": ", prefix, temp);
            temp += 1;
        } else { expr.append(val); }
    }
    if record { expr.append(" }"); }
}

fn guest_write(out: u8[>..]&, rt: const u8[:], field: const u8[:], raw: const u8[:], t: i64, temp: i64&, indent: const u8[:]) {
    if field == "string" {
        format(out, indent, "let (__wtime_msp_", temp, ", __wtime_msl_", temp, ") = ", rt, "::leak_string(", raw, ");\n");
        format(out, indent, "unsafe { ", rt, "::write_u32(__wtime_dst_", t, ", __wtime_msp_", temp, " as u32); ", rt, "::write_u32(__wtime_dst_", t, ".add(4), __wtime_msl_", temp, " as u32); }\n");
        temp += 1;
    } else {
        let bits = wcomp::canon_prim_size(field)*8;
        format(out, indent, "unsafe { ", rt, "::write_u", bits, "(__wtime_dst_", t, ", ");
        if guest_handle(field) { format(out, "(", raw, ").raw()"); }
        else if field == "bool" { format(out, "u8::from(", raw, ")"); }
        else if field[0] == 'f' { format(out, field, "::to_bits(", raw, ")"); }
        else { format(out, "(", raw, ") as u", bits); }
        out.append(") };\n");
    }
}

fn guest_store_result(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, layout: GuestLayout, ty: const u8[:], rt: const u8[:], temp: i64&) {
    let record = layout.definition >= 0 && !layout.flags;
    let count = if record { doc.typedefs[layout.definition].fields_len } else { 1 };
    let dst = temp;
    format(out, "    let __wtime_dst_", dst, ": *mut u8 = __wtime_rptr;\n");
    temp += 1;
    if layout.optional {
        format(out, "    match __wtime_res {\n        ::core::option::Option::None => unsafe { ", rt, "::write_u8(__wtime_dst_", dst, ", 0) },\n");
        format(out, "        ::core::option::Option::Some(__wtime_p) => {\n            unsafe { ", rt, "::write_u8(__wtime_dst_", dst, ", 1) };\n");
        format(out, "            let __wtime_dst_", temp, ": *mut u8 = unsafe { __wtime_dst_", dst, ".add(", layout.align, ") };\n");
        temp += 1;
        guest_write(out, rt, ty[7..ty.len-1], "__wtime_p", temp-1, temp, "            ");
        out.append("        }\n    }\n");
        return;
    }
    let rec = temp;
    if record { format(out, "    let __wtime_mrec_", rec, " = (__wtime_res);\n"); temp += 1; }
    var offset: i64 = 0;
    for i in count {
        let field = guest_field(doc, layout, ty, i);
        let leaf = guest_leaf(doc, scope, field);
        var raw: u8[>..] = [];
        if record {
            format(raw, "__wtime_mrec_", rec, ".");
            guest_field_name(raw, doc, layout, i);
            offset = abi_align(offset, leaf.align);
            format(out, "    let __wtime_dst_", temp, ": *mut u8 = unsafe { __wtime_dst_", dst, ".add(", offset, ") };\n");
            temp += 1;
            offset += leaf.size;
        } else { raw.append("__wtime_res"); }
        let t = temp-1;
        if leaf.flags {
            var args: u8[>..] = [];
            flags_encode(out, args, rt, leaf.flat, leaf.size, raw, t, temp);
        } else { guest_write(out, rt, field, raw, t, temp, "    "); }
    }
}

fn guest_post_return(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, layout: GuestLayout, rt: const u8[:]) {
    if !layout.cleanup { out.append("    let _ = __wtime_ret_ptr;\n"); return; }
    out.append("    let __wtime_ptr = __wtime_ret_ptr as u32 as usize as *const u8;\n    let __wtime_pp_0: *const u8 = __wtime_ptr;\n");
    if layout.optional {
        format(out, "    if unsafe { ", rt, "::read_u8(__wtime_pp_0) } == 1 {\n        let __wtime_pp_1: *const u8 = unsafe { __wtime_pp_0.add(", layout.align, ") };\n");
        format(out, "        unsafe { ", rt, "::dealloc_bytes(", rt, "::read_u32(__wtime_pp_1) as usize as *mut u8, ", rt, "::read_u32(__wtime_pp_1.add(4)) as usize, 1) };\n    }\n");
        return;
    }
    let record = layout.definition >= 0 && !layout.flags;
    let count = if record { doc.typedefs[layout.definition].fields_len } else { 1 };
    var offset: i64 = 0;
    var n: i64 = 0;
    for i in count {
        let field = guest_field(doc, layout, "string", i);
        let leaf = guest_leaf(doc, scope, field);
        offset = abi_align(offset, leaf.align);
        if field == "string" {
            if record {
                n += 1;
                format(out, "    let __wtime_pp_", n, ": *const u8 = unsafe { __wtime_pp_0.add(", offset, ") };\n");
            }
            format(out, "    unsafe { ", rt, "::dealloc_bytes(", rt, "::read_u32(__wtime_pp_", n, ") as usize as *mut u8, ", rt, "::read_u32(__wtime_pp_", n, ".add(4)) as usize, 1) };\n");
        }
        offset += leaf.size;
    }
}

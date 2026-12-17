namespace wbind;

import std;
import bindgen.ident;
import bindgen.codegen;
import component.wit;
import bindgen.types;
import bindgen.host_values;
import bindgen.host_types;

fn signature(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc) {
    if f.params_len != 1 { out.push('('); }
    for i in f.params_len {
        if i > 0 { out.append(", "); }
        host_type(out, doc, host_scope(f, true), wcomp::wit_str(doc, doc.params[f.params_start + i].ty));
    }
    if f.params_len != 1 { out.push(')'); }
    out.append(", ");
    host_type(out, doc, host_scope(f, true), wcomp::wit_str(doc, f.result_ty));
}

fn typed(doc: const wcomp::WitDoc&, f: wcomp::WitFunc) -> bool {
    if f.asynchronous || f.params_len > 4 || !host_native(doc, f.scope, wcomp::wit_str(doc, f.result_ty)) { return false; }
    for i in f.params_start..f.params_start+f.params_len {
        if !host_native(doc, f.scope, wcomp::wit_str(doc, doc.params[i].ty)) { return false; }
    }
    return true;
}

fn emit_method(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, prefix: const u8[:],
    method: const u8[:], field: const u8[:], asynchronous: bool, iface: const u8[:] = "") {
    let name = wcomp::wit_str(doc, f.name);
    let call = if iface.len > 0 { "call_interface" } else { "call" };
    let wait = if asynchronous { ".await" } else { "" };
    format(out, "    /// Invokes exported WIT function \x60", name, "\x60 ");
    if asynchronous { out.append("asynchronously on a managed guest fiber.\n    pub async fn "); }
    else { out.append("synchronously.\n    pub fn "); }
    format(out, method, "(&self, store: &mut ", prefix, "::Store<T>");
    var params = Names {};
    unique(params, "self");
    unique(params, "store");
    for i in f.params_len {
        let p = doc.params[f.params_start + i];
        var base: u8[>..] = [];
        rust_ident(base, wcomp::wit_str(doc, p.name));
        let id = unique(params, base);
        format(out, ", ", at_name(params, id), ": ");
        host_type(out, doc, host_scope(f, true), wcomp::wit_str(doc, p.ty));
    }
    format(out, ") -> ", prefix, "::Result<");
    let result_ty = wcomp::wit_str(doc, f.result_ty);
    host_type(out, doc, host_scope(f, true), result_ty);
    out.append("> {\n");
    if typed(doc, f) {
        format(out, "        if let ::core::option::Option::Some(ref __wtime_tf) = self.", if iface.len > 0 { "funcs." } else { "" }, "fn_", field, " {\n");
        format(out, "            return __wtime_tf.", if asynchronous { "call_async" } else { "call" }, "(store, ");
        if f.params_len != 1 { out.push('('); }
        for i in f.params_len {
            if i > 0 { out.append(", "); }
            out.append(at_name(params, i + 2));
        }
        if f.params_len != 1 { out.push(')'); }
        format(out, ")", wait, ";\n        }\n");
    }
    if f.params_len == 0 {
        format(out, "        let __wtime_args: [", prefix, "::ComponentVal; 0] = [];\n");
    } else {
        out.append("        let __wtime_args = [\n");
        for i in f.params_len {
            let ty = wcomp::wit_str(doc, doc.params[f.params_start + i].ty);
            out.append("            ");
            host_lower(out, doc, f.scope, prefix, ty, at_name(params, i+2));
            out.append(",\n");
        }
        out.append("        ];\n");
    }
    format(out, "        let __wtime_raw_ret = self.instance.", call);
    if asynchronous { out.append("_async"); }
    out.append("(store, ");
    if iface.len > 0 { format(out, "\"", iface, "\", "); }
    format(out, "\"", name, "\", &__wtime_args)", wait, "?;\n");
    if f.has_result {
        format(out, "        let __wtime_raw_val = __wtime_raw_ret.ok_or_else(|| ", prefix, "::component_err(", prefix,
            "::ComponentError::canon(\"missing return value from '", name, "'\")))?;\n");
        out.append("        ");
        emit_value_lift(out, doc, host_scope(f, true), prefix, result_ty, "__wtime_raw_val");
        out.push(10);
    } else {
        out.append("        let _ = __wtime_raw_ret;\n        ::core::result::Result::Ok(())\n");
    }
    out.append("    }\n\n");
}

fn emit_world(out: u8[>..]&, doc: const wcomp::WitDoc&, w: wcomp::WitWorld, opts: Options, err: u8[>..]&) {
    let prefix = opts.prefix;
    let world_name = wcomp::wit_str(doc, w.name);
    var world: u8[>..] = [];
    rust_ident(world, world_name, IdentCase.Camel);
    var imports: i64[>..] = [];
    var functions: i64[>..] = [];
    collect_functions(doc, w.imports_start, w.imports_len, imports, err);
    collect_functions(doc, w.exports_start, w.exports_len, functions, err);
    if err.len != 0 { return; }
    if imports.len > 0 {
        var mod_name: u8[>..] = [];
        format(mod_name, world_name, "-imports");
        format(out, "/// World-level host imports for WIT world \x60", world_name, "\x60.\n#[allow(dead_code, unused_imports, unused_variables, clippy::all)]\npub mod ");
        rust_ident(out, mod_name);
        out.append(" {\n");
        emit_trait(out, doc, imports, prefix, false);
        var has_async = opts.async_imports;
        for id in imports { if doc.funcs[id].asynchronous { has_async = true; } }
        if has_async { emit_trait(out, doc, imports, prefix, true); }
        out.append("}\n\n");
    }
    var interface_fields: u8[>..] = [];
    var interface_init: u8[>..] = [];
    var interface_args: u8[>..] = [];
    var accessors: u8[>..] = [];
    var ordered: i64[>..] = [];
    export_order(doc, w, ordered);
    for id in ordered {
        emit_export_interface(doc, doc.interfaces[id], opts, world, out, interface_fields, interface_init, interface_args, accessors, err);
        if err.len > 0 { return; }
    }
    var methods = Names {};
    unique(methods, "instantiate");
    unique(methods, "instance");
    format(out, "/// Strongly-typed instantiated wrapper for WIT world \x60", world_name, "\x60.\n#[allow(dead_code, clippy::all)]\npub struct ", world, "<T> {\n");
    format(out, "    instance: ", prefix, "::NativeComponentInstance<T>,\n");
    for id in functions {
        let f = doc.funcs[id];
        var base: u8[>..] = [];
        method_ident(base, wcomp::wit_str(doc, f.name));
        let idx = unique(methods, base);
        if typed(doc, f) {
            format(out, "    fn_", plain(at_name(methods, idx)), ": ::core::option::Option<", prefix, "::TypedComponentFunc<");
            signature(out, doc, f);
            out.append(">>,\n");
        }
    }
    out.append(interface_fields);
    format(out, "}\n\n#[allow(dead_code, unused_variables, clippy::all)]\nimpl<T: ::core::marker::Send + 'static> ", world, "<T> {\n");
    out.append("    /// Instantiates \x60component\x60 using \x60linker\x60 and pre-binds all eligible zero-allocation \x60TypedComponentFunc\x60 handles.\n    pub fn instantiate(\n");
    format(out, "        store: &mut ", prefix, "::Store<T>,\n        component: &", prefix, "::NativeComponent,\n");
    format(out, "        linker: &", prefix, "::NativeComponentLinker<T>,\n    ) -> ", prefix, "::Result<Self> {\n");
    out.append("        let instance = linker.instantiate(&mut *store, component)?;\n");
    for i in functions.len {
        let f = doc.funcs[functions[i]];
        if !typed(doc, f) { continue; }
        format(out, "        let fn_", plain(at_name(methods, i + 2)), " = instance.get_typed_func::<");
        signature(out, doc, f);
        format(out, ">(&*store, \"", wcomp::wit_str(doc, f.name), "\").ok();\n");
    }
    out.append(interface_init);
    out.append("        ::core::result::Result::Ok(Self {\n            instance,\n");
    for i in functions.len {
        if typed(doc, doc.funcs[functions[i]]) { format(out, "            fn_", plain(at_name(methods, i + 2)), ",\n"); }
    }
    out.append(interface_args);
    out.append("        })\n    }\n\n");
    format(out, "    /// Returns the underlying [\x60", prefix, "::NativeComponentInstance\x60].\n    pub fn instance(&self) -> &", prefix, "::NativeComponentInstance<T> {\n        &self.instance\n    }\n\n");
    out.append(accessors);
    emit_methods(out, doc, functions, opts, methods, 2, "");
    out.append("}\n\n");
}

fn select_worlds(doc: const wcomp::WitDoc&, opts: Options, order: i64[>..]&, err: u8[>..]&) {
    if !opts.guest && opts.prefix.len == 0 { err.append("invalid bindgen option: module_prefix must not be empty"); return; }
    var found = false;
    for i in doc.worlds.len {
        if wcomp::wit_str(doc, doc.worlds[i].package_name) != wcomp::wit_str(doc, doc.package_name) { continue; }
        let name = wcomp::wit_str(doc, doc.worlds[i].name);
        if name == opts.world { found = true; }
        var j = order.len;
        order.push(i);
        while j > 0 && earlier(name, wcomp::wit_str(doc, doc.worlds[order[j-1]].name)) {
            order[j] = order[j-1];
            j -= 1;
        }
        order[j] = i;
    }
    if opts.selected && !found {
        format(err, "unknown WIT world '", opts.world, "' (");
        if order.len == 0 { err.append("document defines no worlds"); }
        else {
            err.append("available: ");
            for i in order.len {
                if i != 0 { err.append(", "); }
                err.append(wcomp::wit_str(doc, doc.worlds[order[i]].name));
            }
        }
        err.push(')');
        return;
    }
    if opts.selected {
        for idx in order {
            if wcomp::wit_str(doc, doc.worlds[idx].name) == opts.world {
                order[0] = idx;
                break;
            }
        }
        order.resize(1);
    }
    if opts.guest {
        for idx in order {
            let w = doc.worlds[idx];
            let name = wcomp::wit_str(doc, w.name);
            if opts.selected && opts.world != name { continue; }
            for i in w.imports_start..w.exports_start + w.exports_len {
                let item = doc.world_items[i];
                if item.func < 0 {
                    if item.iface >= 0 {
                        let iface = doc.interfaces[item.iface];
                        for fi in iface.funcs_start..iface.funcs_start + iface.funcs_len {
                            let f = doc.funcs[fi];
                            if f.asynchronous {
                                err.append("unsupported WIT feature: guest bindings do not yet support Component Model async function \x60");
                                interface_id(doc, iface, err);
                                format(err, "#", wcomp::wit_str(doc, f.name), "\x60 (\x60async func\x60)");
                                return;
                            }
                        }
                    }
                }
                if item.func >= 0 && doc.funcs[item.func].asynchronous {
                    format(err, "unsupported WIT feature: guest bindings do not yet support Component Model async function \x60",
                        if i < w.exports_start { "$root" } else { name }, "#", wcomp::wit_str(doc, item.name), "\x60 (\x60async func\x60)");
                    return;
                }
            }
        }
    }
}

fn generate_host(doc: const wcomp::WitDoc&, opts: Options, order: const i64[:], out: u8[>..]&, err: u8[>..]&) {
    out.append("// @generated by wtime-bindgen v0.17.1\n");
    if doc.has_package { format(out, "// WIT package: ", wcomp::wit_str(doc, doc.package_name), "\n"); }
    out.append("// Do not edit by hand.\n\n");
    async_handles(out, doc, order, opts.prefix);
    world_types(out, doc, order, err);
    if err.len > 0 { return; }
    var indices: i64[>..] = [];
    var names = Names {};
    for index in doc.interfaces.len {
        let iface = doc.interfaces[index];
        if iface.inline_item || wcomp::wit_str(doc, iface.package_name) != wcomp::wit_str(doc, doc.package_name) { continue; }
        var base: u8[>..] = [];
        module_ident(base, wcomp::wit_str(doc, iface.name));
        unique(names, base);
        indices.push(index);
    }
    for idx in order {
        let w = doc.worlds[idx];
        for i in w.imports_start..w.exports_start+w.exports_len {
            let item = doc.world_items[i];
            if item.iface < 0 { continue; }
            var key: u8[>..] = [];
            interface_id(doc, doc.interfaces[item.iface], key);
            var found = false;
            for k in indices {
                var other: u8[>..] = [];
                interface_id(doc, doc.interfaces[k], other);
                if key == other { found = true; break; }
            }
            if found { continue; }
            var base: u8[>..] = [];
            module_ident(base, key);
            for k in names.ends.len {
                if at_name(names, k) == base {
                    var combined: u8[>..] = [];
                    format(combined, wcomp::wit_str(doc, w.name), "-", key);
                    base.clear();
                    rust_ident(base, combined);
                    break;
                }
            }
            unique(names, base);
            indices.push(item.iface);
        }
    }
    var sorted: i64[>..] = [];
    for i in indices.len {
        var j = sorted.len;
        sorted.push(i);
        while j > 0 && earlier(at_name(names, i), at_name(names, sorted[j-1])) {
            sorted[j] = sorted[j-1];
            j -= 1;
        }
        sorted[j] = i;
    }
    for i in sorted {
        emit_interface(doc, indices[i], at_name(names, i), opts, out, err);
        if err.len > 0 { return; }
    }
    for idx in order {
        let w = doc.worlds[idx];
        if opts.selected && opts.world != wcomp::wit_str(doc, w.name) { continue; }
        emit_world(out, doc, w, opts, err);
        if err.len > 0 { return; }
    }
}

fn emit_value_lift(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, prefix: const u8[:], ty: const u8[:], raw: const u8[:]) {
    format(out, "(|| -> ::core::result::Result<_, ", prefix, "::ComponentError> { ::core::result::Result::Ok(");
    host_lift(out, doc, scope, prefix, ty, raw);
    format(out, ") })().map_err(", prefix, "::component_err)");
}

fn emit_func_type(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, prefix: const u8[:]) {
    format(out, prefix, "::ComponentFuncType::new");
    if f.asynchronous { out.append("_async"); }
    out.append("(::std::vec![");
    for i in f.params_len {
        if i != 0 { out.append(", "); }
        let p = doc.params[f.params_start + i];
        format(out, "(::std::string::String::from(\"", wcomp::wit_str(doc, p.name), "\"), ");
        host_valtype(out, doc, f.scope, prefix, wcomp::wit_str(doc, p.ty));
        out.push(')');
    }
    out.append("], ::core::option::Option::");
    if f.has_result {
        out.append("Some(");
        host_valtype(out, doc, f.scope, prefix, wcomp::wit_str(doc, f.result_ty));
        out.push(')');
    } else { out.append("None"); }
    out.push(')');
}

fn emit_callback(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, method: const u8[:],
    prefix: const u8[:], asynchronous: bool) {
    let name = wcomp::wit_str(doc, f.name);
    out.append("        {\n            let __wtime_get_host = ::core::clone::Clone::clone(&get_host);\n            __wtime_target.func");
    if asynchronous { out.append("_async"); }
    format(out, "(\n                \"", name, "\",\n                ");
    emit_func_type(out, doc, f, prefix);
    out.append(",\n                move |");
    if asynchronous { out.append("mut "); }
    out.append("__wtime_ctx, __wtime_args| {\n");
    if asynchronous {
        out.append("                    let __wtime_get_host = ::core::clone::Clone::clone(&__wtime_get_host);\n                    ::std::boxed::Box::pin(async move {\n");
    }
    let indent = if asynchronous { "                        " } else { "                    " };
    for i in f.params_len {
        var raw: u8[>..] = [];
        format(raw, "__wtime_raw_arg_", i);
        format(out, indent, "let ", raw, " = __wtime_args.get(", i, ").cloned().ok_or_else(|| ", prefix,
            "::component_err(", prefix, "::ComponentError::canon(\"missing argument ", i, " for '", name, "'\")))?;\n");
        format(out, indent, "let __wtime_arg_", i, " = ");
        emit_value_lift(out, doc, host_scope(f, false), prefix, wcomp::wit_str(doc, doc.params[f.params_start + i].ty), raw);
        out.append("?;\n");
    }
    if asynchronous {
        out.append(indent);
        if f.has_result { out.append("let __wtime_res = "); }
        out.append("{\n");
    }
    let inner = if asynchronous { "                            " } else { indent };
    format(out, inner, "let __wtime_host = __wtime_get_host(__wtime_ctx.data_mut());\n", inner);
    if !asynchronous && f.has_result { out.append("let __wtime_res = "); }
    format(out, "__wtime_host.", method, "(");
    for i in f.params_len {
        if i != 0 { out.append(", "); }
        format(out, "__wtime_arg_", i);
    }
    out.push(')');
    if asynchronous {
        out.append(".await");
        if !f.has_result { out.push(';'); }
        format(out, "\n", indent, "}");
        if f.has_result { out.push(';'); }
    } else { out.push(';'); }
    format(out, "\n", indent, "::core::result::Result::Ok(");
    if asynchronous { out.append("(__wtime_ctx, "); }
    out.append("::core::option::Option::");
    if f.has_result {
        out.append("Some(");
        host_lower(out, doc, f.scope, prefix, wcomp::wit_str(doc, f.result_ty), "__wtime_res");
        out.push(')');
    } else { out.append("None"); }
    if asynchronous { out.append("))\n                    })"); }
    else { out.push(')'); }
    out.append("\n                },\n            )?;\n        }\n");
}

fn emit_trait(out: u8[>..]&, doc: const wcomp::WitDoc&, functions: const i64[:], prefix: const u8[:], asynchronous: bool, iface: const u8[:] = "", registrations: const u8[:] = "") {
    let trait_name = if asynchronous { "AsyncHost" } else { "Host" };
    if asynchronous {
        out.append("    /// Asynchronous host implementation trait for imported functions.\n    pub trait AsyncHost: ::core::marker::Send {\n");
    } else { out.append("    /// Host implementation trait for imported functions.\n    pub trait Host {\n"); }
    var methods = Names {};
    for id in functions {
        let f = doc.funcs[id];
        let name = wcomp::wit_str(doc, f.name);
        var base: u8[>..] = [];
        method_ident(base, name);
        let idx = unique(methods, base);
        format(out, "        /// ", if asynchronous { "Async host" } else { "Host" }, " callback for WIT function \x60",
            name, "\x60.\n        fn ", at_name(methods, idx), if asynchronous { "<'a>(&'a mut self" } else { "(&mut self" });
        var params = Names {};
        unique(params, "self");
        for j in f.params_start..f.params_start + f.params_len {
            let p = doc.params[j];
            base.clear();
            rust_ident(base, wcomp::wit_str(doc, p.name));
            let pi = unique(params, base);
            format(out, ", ", at_name(params, pi), ": ");
            host_type(out, doc, host_scope(f, false), wcomp::wit_str(doc, p.ty));
        }
        out.append(") -> ");
        if asynchronous { out.append("::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = "); }
        host_type(out, doc, host_scope(f, false), wcomp::wit_str(doc, f.result_ty));
        if asynchronous { out.append("> + ::core::marker::Send + 'a>>"); }
        out.append(";\n");
    }
    format(out, "    }\n\n    /// Registers every imported type, resource, and function from [\x60", trait_name, "\x60] onto \x60linker\x60");
    if asynchronous { out.append(" using async host callbacks"); }
    out.append(".\n    pub fn add_to_linker");
    if asynchronous { out.append("_async"); }
    format(out, "<T, F>(\n        linker: &mut ", prefix, "::NativeComponentLinker<T>,\n        get_host: F,\n    ) -> ", prefix, "::Result<()>\n");
    format(out, "    where\n        T: ::core::marker::Send + 'static,\n        F: for<'h> Fn(&'h mut T) -> &'h mut (dyn ", trait_name,
        " + 'h) + ::core::marker::Send + ::core::marker::Sync + ::core::clone::Clone + 'static,\n    {\n        let __wtime_target = linker");
    if iface.len > 0 { format(out, ".instance(\"", iface, "\")"); }
    out.append(";\n");
    out.append(registrations);
    for i in functions.len {
        emit_callback(out, doc, doc.funcs[functions[i]], at_name(methods, i), prefix, asynchronous);
    }
    out.append("        ::core::result::Result::Ok(())\n    }\n\n");
}

fn collect_functions(doc: const wcomp::WitDoc&, start: i64, count: i64, functions: i64[>..]&, err: u8[>..]&, guest: bool = false) {
    for i in start..start + count {
        let id = doc.world_items[i].func;
        if id < 0 { continue; }
        add_function(doc, id, functions, err, guest);
        if err.len > 0 { return; }
    }
}

fn add_function(doc: const wcomp::WitDoc&, id: i64, functions: i64[>..]&, err: u8[>..]&, guest: bool = false) {
    let f = doc.funcs[id];
    for k in f.params_start..f.params_start + f.params_len {
        if !guest && !host_supported(doc, f.scope, wcomp::wit_str(doc, doc.params[k].ty)) { err.append("unsupported WIT feature: unresolved function parameter"); return; }
    }
    if !guest && f.has_result && !host_supported(doc, f.scope, wcomp::wit_str(doc, f.result_ty)) { err.append("unsupported WIT feature: unresolved function result"); return; }
    var j = functions.len;
    functions.push(id);
    while j > 0 && earlier(wcomp::wit_str(doc, f.name), wcomp::wit_str(doc, doc.funcs[functions[j-1]].name)) {
        functions[j] = functions[j-1];
        j -= 1;
    }
    functions[j] = id;
}

fn emit_methods(out: u8[>..]&, doc: const wcomp::WitDoc&, functions: const i64[:], opts: Options, methods: Names&, start: i64, iface: const u8[:]) {
    let prefix = opts.prefix;
    for i in functions.len {
        let f = doc.funcs[functions[i]];
        emit_method(out, doc, f, prefix, at_name(methods, i + start), plain(at_name(methods, i + start)), false, iface);
        if f.asynchronous || opts.async_exports {
            var base: u8[>..] = [];
            format(base, plain(at_name(methods, i + start)), "_async");
            let idx = unique(methods, base);
            emit_method(out, doc, f, prefix, at_name(methods, idx), plain(at_name(methods, i + start)), true, iface);
        }
    }
}

fn interface_id(doc: const wcomp::WitDoc&, iface: wcomp::WitInterface, out: u8[>..]&) {
    wcomp::wit_interface_id(doc, iface, out);
}

fn interface_functions(doc: const wcomp::WitDoc&, iface: wcomp::WitInterface, ids: i64[>..]&, err: u8[>..]&, guest: bool = false) {
    for id in iface.funcs_start..iface.funcs_start + iface.funcs_len {
        add_function(doc, id, ids, err, guest);
        if err.len != 0 { return; }
    }
}

fn emit_interface(doc: const wcomp::WitDoc&, index: i64, module_name: const u8[:], opts: Options, out: u8[>..]&, err: u8[>..]&) {
    let iface = doc.interfaces[index];
    var link: u8[>..] = [];
    interface_id(doc, iface, link);
    var ids: i64[>..] = [];
    interface_functions(doc, iface, ids, err);
    if err.len > 0 { return; }
    format(out, "/// Generated bindings for WIT interface \x60", link, "\x60.\n#[allow(dead_code, unused_imports, unused_variables, clippy::all)]\npub mod ");
    out.append(module_name);
    format(out, " {\n    /// Canonical WIT interface identifier used during component linking.\n    pub const INTERFACE_NAME: &str = \"", link, "\";\n\n");
    var registrations: u8[>..] = [];
    emit_host_types(out, registrations, doc, index, opts, err);
    if err.len > 0 { return; }
    if ids.len > 0 {
        emit_trait(out, doc, ids, opts.prefix, false, link, registrations);
        var need_async = opts.async_imports;
        for id in ids { if doc.funcs[id].asynchronous { need_async = true; } }
        if need_async { emit_trait(out, doc, ids, opts.prefix, true, link, registrations); }
    } else if registrations.len > 0 {
        out.append("    /// Registers all named types and resources from this interface onto \x60linker\x60.\n    pub fn add_to_linker<T: 'static>(\n");
        format(out, "        linker: &mut ", opts.prefix, "::NativeComponentLinker<T>,\n    ) -> ", opts.prefix, "::Result<()> {\n");
        format(out, "        let __wtime_target = linker.instance(\"", link, "\");\n", registrations, "        ::core::result::Result::Ok(())\n    }\n\n");
    }
    out.append("}\n\n");
}

fn emit_export_interface(doc: const wcomp::WitDoc&, iface: wcomp::WitInterface, opts: Options, world: const u8[:],
    out: u8[>..]&, fields: u8[>..]&, init: u8[>..]&, args_out: u8[>..]&, access: u8[>..]&, err: u8[>..]&) {
    var ids: i64[>..] = [];
    interface_functions(doc, iface, ids, err);
    if err.len > 0 { return; }
    var link: u8[>..] = [];
    var local: u8[>..] = [];
    var ty: u8[>..] = [];
    var field: u8[>..] = [];
    interface_id(doc, iface, link);
    module_ident(local, link);
    format(field, "exports_", plain(local));
    ty.append(world);
    rust_ident(ty, plain(local), IdentCase.Camel);
    ty.append("Exports");
    format(fields, "    ", field, ": ", ty, ",\n");
    format(args_out, "            ", field, ",\n");
    format(init, "        let ", field, " = ", ty, " {\n");
    format(out, "/// Pre-bound typed handles for exported interface \x60", link, "\x60 on \x60", world, "\x60.\n#[allow(dead_code, clippy::all)]\npub struct ", ty, " {\n");
    var methods = Names {};
    for id in ids {
        let f = doc.funcs[id];
        var base: u8[>..] = [];
        method_ident(base, wcomp::wit_str(doc, f.name));
        let idx = unique(methods, base);
        if !typed(doc, f) { continue; }
        let method = plain(at_name(methods, idx));
        format(out, "    fn_", method, ": ::core::option::Option<", opts.prefix, "::TypedComponentFunc<");
        signature(out, doc, f);
        out.append(">>,\n");
        format(init, "            fn_", method, ": instance.get_interface_typed_func::<");
        signature(init, doc, f);
        format(init, ">(&*store, \"", link, "\", \"", wcomp::wit_str(doc, f.name), "\").ok(),\n");
    }
    init.append("        };\n");
    format(out, "}\n\n/// Borrowed accessor for exported interface \x60", link, "\x60 on \x60", world, "\x60.\n#[allow(dead_code, clippy::all)]\npub struct ", ty, "Ref<'a, T> {\n");
    format(out, "    instance: &'a ", opts.prefix, "::NativeComponentInstance<T>,\n    funcs: &'a ", ty, ",\n}\n\n");
    format(out, "#[allow(dead_code, unused_variables, clippy::all)]\nimpl<'a, T: ::core::marker::Send + 'static> ", ty, "Ref<'a, T> {\n");
    emit_methods(out, doc, ids, opts, methods, 0, link);
    out.append("}\n\n");
    format(access, "    /// Returns a typed accessor for the exported interface \x60", link, "\x60.\n    pub fn ", local, "(&self) -> ", ty, "Ref<'_, T> {\n");
    format(access, "        ", ty, "Ref {\n            instance: &self.instance,\n            funcs: &self.", field, ",\n        }\n    }\n\n");
}

fn export_order(doc: const wcomp::WitDoc&, w: wcomp::WitWorld, ordered: i64[>..]&) {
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
}

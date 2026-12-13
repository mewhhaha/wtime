namespace wbind;

import std;
import bindgen.ident;
import bindgen.codegen;
import component.wit;

struct Options {
    prefix: const u8[:] = "wtime_component_host",
    world: const u8[:] = "",
    selected: bool = false,
    async_exports: bool = false,
    async_imports: bool = false,
    guest: bool = false,
    serde: bool = false,
}

fn earlier(a: const u8[:], b: const u8[:]) -> bool {
    for i in a.len {
        if i >= b.len { return false; }
        if a[i] != b[i] { return a[i] < b[i]; }
    }
    return a.len < b.len;
}

fn primitive(ty: const u8[:]) -> bool {
    return ty == "bool" || ty == "string" || ty == "char" || ty == "f32" || ty == "f64"
        || ty == "s8" || ty == "u8" || ty == "s16" || ty == "u16"
        || ty == "s32" || ty == "u32" || ty == "s64" || ty == "u64";
}

fn rust_type(out: u8[>..]&, ty: const u8[:]) {
    if ty == "string" { out.append("::std::string::String"); }
    else if ty.len == 0 { out.append("()"); }
    else { map_wit_type_rust(out, ty); }
}

fn signature(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc) {
    if f.params_len != 1 { out.push('('); }
    for i in f.params_len {
        if i > 0 { out.append(", "); }
        rust_type(out, wcomp::wit_str(doc, doc.params[f.params_start + i].ty));
    }
    if f.params_len != 1 { out.push(')'); }
    out.append(", ");
    rust_type(out, wcomp::wit_str(doc, f.result_ty));
}

fn typed(f: wcomp::WitFunc) -> bool { !f.asynchronous && f.params_len <= 4 }

fn emit_method(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, prefix: const u8[:],
    method: const u8[:], field: const u8[:], asynchronous: bool) {
    let name = wcomp::wit_str(doc, f.name);
    let call = if asynchronous { "call_async" } else { "call" };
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
        rust_type(out, wcomp::wit_str(doc, p.ty));
    }
    format(out, ") -> ", prefix, "::Result<");
    let result_ty = wcomp::wit_str(doc, f.result_ty);
    rust_type(out, result_ty);
    out.append("> {\n");
    if typed(f) {
        format(out, "        if let ::core::option::Option::Some(ref __wtime_tf) = self.fn_", field, " {\n");
        format(out, "            return __wtime_tf.", call, "(store, ");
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
            format(out, "            ", prefix, "::ComponentVal::");
            kebab_to_pascal(out, ty);
            format(out, "(", at_name(params, i + 2), "),\n");
        }
        out.append("        ];\n");
    }
    format(out, "        let __wtime_raw_ret = self.instance.", call, "(store, \"", name, "\", &__wtime_args)", wait, "?;\n");
    if f.has_result {
        format(out, "        let __wtime_raw_val = __wtime_raw_ret.ok_or_else(|| ", prefix, "::component_err(", prefix,
            "::ComponentError::canon(\"missing return value from '", name, "'\")))?;\n");
        out.append("        ");
        emit_value_lift(out, prefix, result_ty, "__wtime_raw_val");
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
        if typed(f) {
            format(out, "    fn_", plain(at_name(methods, idx)), ": ::core::option::Option<", prefix, "::TypedComponentFunc<");
            signature(out, doc, f);
            out.append(">>,\n");
        }
    }
    format(out, "}\n\n#[allow(dead_code, unused_variables, clippy::all)]\nimpl<T: ::core::marker::Send + 'static> ", world, "<T> {\n");
    out.append("    /// Instantiates \x60component\x60 using \x60linker\x60 and pre-binds all eligible zero-allocation \x60TypedComponentFunc\x60 handles.\n    pub fn instantiate(\n");
    format(out, "        store: &mut ", prefix, "::Store<T>,\n        component: &", prefix, "::NativeComponent,\n");
    format(out, "        linker: &", prefix, "::NativeComponentLinker<T>,\n    ) -> ", prefix, "::Result<Self> {\n");
    out.append("        let instance = linker.instantiate(&mut *store, component)?;\n");
    for i in functions.len {
        let f = doc.funcs[functions[i]];
        if !typed(f) { continue; }
        format(out, "        let fn_", plain(at_name(methods, i + 2)), " = instance.get_typed_func::<");
        signature(out, doc, f);
        format(out, ">(&*store, \"", wcomp::wit_str(doc, f.name), "\").ok();\n");
    }
    out.append("        ::core::result::Result::Ok(Self {\n            instance,\n");
    for i in functions.len {
        if typed(doc.funcs[functions[i]]) { format(out, "            fn_", plain(at_name(methods, i + 2)), ",\n"); }
    }
    out.append("        })\n    }\n\n");
    format(out, "    /// Returns the underlying [\x60", prefix, "::NativeComponentInstance\x60].\n    pub fn instance(&self) -> &", prefix, "::NativeComponentInstance<T> {\n        &self.instance\n    }\n\n");
    for i in functions.len {
        let f = doc.funcs[functions[i]];
        emit_method(out, doc, f, prefix, at_name(methods, i + 2), plain(at_name(methods, i + 2)), false);
        if f.asynchronous || opts.async_exports {
            var base: u8[>..] = [];
            format(base, plain(at_name(methods, i + 2)), "_async");
            let idx = unique(methods, base);
            emit_method(out, doc, f, prefix, at_name(methods, idx), plain(at_name(methods, i + 2)), true);
        }
    }
    out.append("}\n\n");
}

fn generate_host(doc: const wcomp::WitDoc&, opts: Options, out: u8[>..]&, err: u8[>..]&) {
    if !opts.guest && opts.prefix.len == 0 { err.append("invalid bindgen option: module_prefix must not be empty"); return; }
    var order: i64[>..] = [];
    var found = false;
    for i in doc.worlds.len {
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
    if opts.guest {
        for idx in order {
            let w = doc.worlds[idx];
            let name = wcomp::wit_str(doc, w.name);
            if opts.selected && opts.world != name { continue; }
            for i in w.imports_start..w.exports_start + w.exports_len {
                let item = doc.world_items[i];
                if item.func >= 0 && doc.funcs[item.func].asynchronous {
                    format(err, "unsupported WIT feature: guest bindings do not yet support Component Model async function \x60",
                        if i < w.exports_start { "$root" } else { name }, "#", wcomp::wit_str(doc, item.name), "\x60 (\x60async func\x60)");
                    return;
                }
            }
        }
        err.append("unsupported WIT feature: wasm32 guest bindings");
        return;
    }
    out.append("// @generated by wtime-bindgen v0.15.0\n");
    if doc.has_package { format(out, "// WIT package: ", wcomp::wit_str(doc, doc.package_name), "\n"); }
    out.append("// Do not edit by hand.\n\n");
    if doc.interfaces.len > 0 { generate_rust_bindings(doc, out); }
    for idx in order {
        let w = doc.worlds[idx];
        if opts.selected && opts.world != wcomp::wit_str(doc, w.name) { continue; }
        emit_world(out, doc, w, opts, err);
        if err.len > 0 { return; }
    }
}

fn emit_value_lift(out: u8[>..]&, prefix: const u8[:], ty: const u8[:], raw: const u8[:]) {
    format(out, "(|| -> ::core::result::Result<_, ", prefix, "::ComponentError> { ::core::result::Result::Ok(match ", raw, " { ", prefix, "::ComponentVal::");
    kebab_to_pascal(out, ty);
    format(out, "(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err(", prefix, "::ComponentError::canon(\"expected ", ty, "\")) }) })().map_err(", prefix, "::component_err)");
}

fn emit_func_type(out: u8[>..]&, doc: const wcomp::WitDoc&, f: wcomp::WitFunc, prefix: const u8[:]) {
    format(out, prefix, "::ComponentFuncType::new");
    if f.asynchronous { out.append("_async"); }
    out.append("(::std::vec![");
    for i in f.params_len {
        if i != 0 { out.append(", "); }
        let p = doc.params[f.params_start + i];
        format(out, "(::std::string::String::from(\"", wcomp::wit_str(doc, p.name), "\"), ", prefix, "::ValType::");
        kebab_to_pascal(out, wcomp::wit_str(doc, p.ty));
        out.push(')');
    }
    out.append("], ::core::option::Option::");
    if f.has_result {
        format(out, "Some(", prefix, "::ValType::");
        kebab_to_pascal(out, wcomp::wit_str(doc, f.result_ty));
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
        emit_value_lift(out, prefix, wcomp::wit_str(doc, doc.params[f.params_start + i].ty), raw);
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
        format(out, "Some(", prefix, "::ComponentVal::");
        kebab_to_pascal(out, wcomp::wit_str(doc, f.result_ty));
        out.append("(__wtime_res))");
    } else { out.append("None"); }
    if asynchronous { out.append("))\n                    })"); }
    else { out.push(')'); }
    out.append("\n                },\n            )?;\n        }\n");
}

fn emit_trait(out: u8[>..]&, doc: const wcomp::WitDoc&, functions: const i64[:], prefix: const u8[:], asynchronous: bool) {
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
            rust_type(out, wcomp::wit_str(doc, p.ty));
        }
        out.append(") -> ");
        if asynchronous { out.append("::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = "); }
        rust_type(out, wcomp::wit_str(doc, f.result_ty));
        if asynchronous { out.append("> + ::core::marker::Send + 'a>>"); }
        out.append(";\n");
    }
    format(out, "    }\n\n    /// Registers every imported type, resource, and function from [\x60", trait_name, "\x60] onto \x60linker\x60");
    if asynchronous { out.append(" using async host callbacks"); }
    out.append(".\n    pub fn add_to_linker");
    if asynchronous { out.append("_async"); }
    format(out, "<T, F>(\n        linker: &mut ", prefix, "::NativeComponentLinker<T>,\n        get_host: F,\n    ) -> ", prefix, "::Result<()>\n");
    format(out, "    where\n        T: ::core::marker::Send + 'static,\n        F: for<'h> Fn(&'h mut T) -> &'h mut (dyn ", trait_name,
        " + 'h) + ::core::marker::Send + ::core::marker::Sync + ::core::clone::Clone + 'static,\n    {\n        let __wtime_target = linker;\n");
    for i in functions.len {
        emit_callback(out, doc, doc.funcs[functions[i]], at_name(methods, i), prefix, asynchronous);
    }
    out.append("        ::core::result::Result::Ok(())\n    }\n\n");
}

fn collect_functions(doc: const wcomp::WitDoc&, start: i64, count: i64, functions: i64[>..]&, err: u8[>..]&) {
    for i in start..start + count {
        let id = doc.world_items[i].func;
        if id < 0 { continue; }
        let f = doc.funcs[id];
        for k in f.params_start..f.params_start + f.params_len {
            if !primitive(wcomp::wit_str(doc, doc.params[k].ty)) { err.append("unsupported WIT feature: non-scalar function parameter"); return; }
        }
        if f.has_result && !primitive(wcomp::wit_str(doc, f.result_ty)) { err.append("unsupported WIT feature: non-scalar function result"); return; }
        var j = functions.len;
        functions.push(id);
        while j > 0 && earlier(wcomp::wit_str(doc, f.name), wcomp::wit_str(doc, doc.funcs[functions[j-1]].name)) {
            functions[j] = functions[j-1];
            j -= 1;
        }
        functions[j] = id;
    }
}

namespace wbind;

import std;
import component.wit;
import bindgen.types;
import bindgen.codegen;
import bindgen.ident;

// A signature can name types in an interface while its wrapper lives at
// the root. Resolve using the declaration scope and render from the caller.
struct HostScope {
    source: i64,
    target: i64, // -1 at the root, -2 in a world import module, otherwise an interface
}

fn host_scope(f: wcomp::WitFunc, root: bool) -> HostScope {
    return HostScope { source: f.scope, target: if root { -1 } else if f.scope < 0 { -2 } else { f.scope } };
}

fn result_type(ty: const u8[:]) -> bool { ty == "result" || wit_generic(ty, "result") }

// An alias has a declaration of its own, but uses the underlying value's
// Rust type, conversions and ABI in every signature.
fn host_alias(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> i64 {
    if primitive(ty) || result_type(ty) || async_handle(ty) { return -1; }
    let id = resolve_type(doc, scope, ty);
    if id >= 0 && doc.typedefs[id].kind == wcomp::WitItemKind.TypeAlias { return id; }
    return -1;
}

fn alias_target(doc: const wcomp::WitDoc&, id: i64) -> const u8[:] {
    return wcomp::wit_str(doc, doc.params[doc.typedefs[id].fields_start].ty);
}

recursive fn host_native(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:]) -> bool {
    let alias = host_alias(doc, scope, ty);
    if alias >= 0 { return host_native(doc, definition_scope(doc, alias), alias_target(doc, alias)); }
    if primitive(ty) || ty == "list<u8>" || ty.len == 0 || ty == "_" { return true; }
    if wit_generic(ty, "option") { return host_native(doc, scope, type_arg(ty, 0)); }
    if result_type(ty) { return host_native(doc, scope, type_arg(ty, 0)) && host_native(doc, scope, type_arg(ty, 1)); }
    if wit_generic(ty, "tuple") {
        for i in 5 {
            let item = type_arg(ty, i);
            if item.len == 0 { return i > 0; }
            if !host_native(doc, scope, item) { return false; }
        }
    }
    return false;
}

recursive fn host_supported(doc: const wcomp::WitDoc&, scope: i64, ty: const u8[:], depth: i64 = 0) -> bool {
    if depth > 128 { return false; }
    if primitive(ty) { return true; }
    if async_handle(ty) {
        let inner = type_arg(ty, 0);
        return inner.len == 0 || host_supported(doc, scope, inner, depth+1);
    }
    if wit_generic(ty, "list") || wit_generic(ty, "option") { return host_supported(doc, scope, type_arg(ty, 0), depth+1); }
    if result_type(ty) {
        for i in 2 {
            let item = type_arg(ty, i);
            if item.len > 0 && item != "_" && !host_supported(doc, scope, item, depth+1) { return false; }
        }
        return true;
    }
    if wit_generic(ty, "tuple") {
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { return true; }
            if !host_supported(doc, scope, item, depth+1) { return false; }
            i += 1;
        }
    }
    if resource_type(doc, scope, ty) >= 0 { return true; }
    let id = resolve_type(doc, scope, ty);
    if id < 0 { return false; }
    let td = doc.typedefs[id];
    let source = definition_scope(doc, id);
    for j in td.fields_start..td.fields_start+td.fields_len {
        let field = wcomp::wit_str(doc, doc.params[j].ty);
        if field.len > 0 && !host_supported(doc, source, field, depth+1) { return false; }
    }
    return true;
}

recursive fn host_type(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, ty: const u8[:]) {
    let alias = host_alias(doc, scope.source, ty);
    if alias >= 0 {
        host_type(out, doc, HostScope { source: definition_scope(doc, alias), target: scope.target }, alias_target(doc, alias));
        return;
    }
    if ty.len == 0 || ty == "_" { out.append("()"); }
    else if primitive(ty) { rust_type(out, ty); }
    else if async_handle(ty) {
        if scope.target != -1 { out.append("super::"); }
        if ty == "error-context" { out.append("ErrorContextHandle"); return; }
        out.append(if ty[0] == 'f' { "FutureHandle<" } else { "StreamHandle<" });
        host_type(out, doc, scope, type_arg(ty, 0));
        out.push('>');
    }
    else if wit_generic(ty, "list") || wit_generic(ty, "option") {
        out.append(if ty[0] == 'l' { "::std::vec::Vec<" } else { "::core::option::Option<" });
        host_type(out, doc, scope, type_arg(ty, 0));
        out.push('>');
    } else if result_type(ty) {
        out.append("::core::result::Result<");
        host_type(out, doc, scope, type_arg(ty, 0));
        out.append(", ");
        host_type(out, doc, scope, type_arg(ty, 1));
        out.push('>');
    } else if wit_generic(ty, "tuple") {
        out.push('(');
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { break; }
            if i > 0 { out.append(", "); }
            host_type(out, doc, scope, item);
            i += 1;
        }
        if i == 1 { out.push(','); }
        out.push(')');
    } else {
        let resource = resource_type(doc, scope.source, ty);
        let origin = type_origin(doc, if resource >= 0 { resource } else { resolve_type(doc, scope.source, ty) });
        if origin.owner >= 0 {
            if scope.target == -2 { out.append("super::"); }
            type_path(out, doc, scope.target, origin);
        }
        else { rust_ident(out, ty, IdentCase.Camel); }
    }
}

fn host_kind(kind: wcomp::WitItemKind) -> const u8[:] {
    if kind == wcomp::WitItemKind.Record { return "Record"; }
    if kind == wcomp::WitItemKind.Enum { return "Enum"; }
    if kind == wcomp::WitItemKind.Flags { return "Flags"; }
    return "Variant";
}

recursive fn host_valtype(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, p: const u8[:], ty: const u8[:], depth: i64 = 0, explicit: i64 = -1) {
    let named = if explicit >= 0 { explicit } else { resolve_type(doc, scope, ty) };
    if named >= 0 && doc.typedefs[named].kind == wcomp::WitItemKind.TypeAlias && depth < 128 {
        host_valtype(out, doc, definition_scope(doc, named), p, alias_target(doc, named), depth+1);
        return;
    }
    format(out, p, "::ValType::");
    if explicit < 0 && async_handle(ty) {
        if ty == "error-context" { out.append("ErrorContext"); return; }
        out.append(if ty[0] == 'f' { "future(" } else { "stream(" });
        let item = type_arg(ty, 0);
        if item.len == 0 { out.append("::core::option::Option::None"); }
        else {
            out.append("::core::option::Option::Some(");
            host_valtype(out, doc, scope, p, item, depth+1);
            out.push(')');
        }
        out.push(')');
        return;
    }
    if explicit < 0 && primitive(ty) { kebab_to_pascal(out, ty); return; }
    let resource = resource_type(doc, scope, ty);
    if resource >= 0 {
        format(out, if wit_generic(ty, "borrow") { "Borrow(" } else { "Own(" }, p, "::ResourceTypeId(", resource_number(doc, resource), "))");
        return;
    }
    if wit_generic(ty, "list") || wit_generic(ty, "option") {
        out.append(if ty[0] == 'l' { "list(" } else { "option(" });
        host_valtype(out, doc, scope, p, type_arg(ty, 0), depth+1);
        out.push(')');
    } else if explicit < 0 && result_type(ty) {
        out.append("result(");
        for i in 2 {
            let item = type_arg(ty, i);
            if i != 0 { out.append(", "); }
            if item.len == 0 || item == "_" { out.append("::core::option::Option::None"); }
            else {
                out.append("::core::option::Option::Some(");
                host_valtype(out, doc, scope, p, item, depth+1);
                out.push(')');
            }
        }
        out.push(')');
    } else if wit_generic(ty, "tuple") {
        out.append("Tuple(::std::vec![");
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { break; }
            if i > 0 { out.append(", "); }
            host_valtype(out, doc, scope, p, item, depth+1);
            i += 1;
        }
        out.append("])");
    } else {
        let id = named;
        if id < 0 || depth > 128 { return; }
        let td = doc.typedefs[id];
        let source = definition_scope(doc, id);
        format(out, host_kind(td.kind), "(::std::vec![");
        for i in td.fields_len {
            if i != 0 { out.append(", "); }
            let f = doc.params[td.fields_start+i];
            if td.kind == wcomp::WitItemKind.Record { out.push('('); }
            if td.kind == wcomp::WitItemKind.Variant { format(out, p, "::VariantCase { name: "); }
            format(out, "::std::string::String::from(\"", wcomp::wit_str(doc, f.name), "\")");
            if td.kind == wcomp::WitItemKind.Record {
                out.append(", ");
                host_valtype(out, doc, source, p, wcomp::wit_str(doc, f.ty), depth+1);
                out.push(')');
            } else if td.kind == wcomp::WitItemKind.Variant {
                out.append(", ty: ::core::option::Option::");
                if f.ty.len == 0 { out.append("None"); }
                else {
                    out.append("Some(");
                    host_valtype(out, doc, source, p, wcomp::wit_str(doc, f.ty), depth+1);
                    out.push(')');
                }
                out.append(" }");
            }
        }
        out.append("])");
    }
}

recursive fn host_lift(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: HostScope, p: const u8[:], ty: const u8[:], raw: const u8[:]) {
    let alias = host_alias(doc, scope.source, ty);
    if alias >= 0 {
        host_lift(out, doc, HostScope { source: definition_scope(doc, alias), target: scope.target }, p, alias_target(doc, alias), raw);
        return;
    }
    if primitive(ty) {
        format(out, "match ", raw, " { ", p, "::ComponentVal::");
        kebab_to_pascal(out, ty);
        format(out, "(__wtime_v) => __wtime_v, _ => return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected ", ty, "\")) }");
    } else if ty == "list<u8>" { format(out, raw, ".as_bytes()?"); }
    else if wit_generic(ty, "list") {
        format(out, "{ let ", p, "::ComponentVal::List(__wtime_items) = ", raw, " else { return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected list\")); }; ");
        out.append("let mut __wtime_out = ::std::vec::Vec::with_capacity(__wtime_items.len()); for __wtime_item in __wtime_items { __wtime_out.push(");
        host_lift(out, doc, scope, p, type_arg(ty, 0), "__wtime_item");
        out.append("); } __wtime_out }");
    } else if wit_generic(ty, "option") {
        format(out, "match ", raw, " { ", p, "::ComponentVal::Option(::core::option::Option::None) => ::core::option::Option::None, ", p);
        out.append("::ComponentVal::Option(::core::option::Option::Some(__wtime_b)) => { let __wtime_inner = *__wtime_b; ::core::option::Option::Some(");
        host_lift(out, doc, scope, p, type_arg(ty, 0), "__wtime_inner");
        format(out, ") }, _ => return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected option\")) }");
    } else if result_type(ty) {
        format(out, "match ", raw, " { ");
        for i in 2 {
            let arm = if i == 0 { "Ok" } else { "Err" };
            let arg = if i == 0 { "__wtime_ok" } else { "__wtime_err" };
            let item = type_arg(ty, i);
            format(out, p, "::ComponentVal::Result(::core::result::Result::", arm, "(__wtime_b)) => { let _ = &__wtime_b; ");
            if item.len == 0 || item == "_" { format(out, "::core::result::Result::", arm, "(())"); }
            else {
                format(out, "{ let ", arg, " = *__wtime_b.ok_or_else(|| ", p, "::ComponentError::canon(\"missing ", if i == 0 { "ok" } else { "err" }, " payload\"))?; ::core::result::Result::", arm, "(");
                host_lift(out, doc, scope, p, item, arg);
                out.append(") }");
            }
            out.append(" }, ");
        }
        format(out, "_ => return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected result\")) }");
    } else if wit_generic(ty, "tuple") {
        format(out, "{ let ", p, "::ComponentVal::Tuple(__wtime_elems) = ", raw, " else { return ::core::result::Result::Err(", p, "::ComponentError::canon(\"expected tuple\")); }; let mut __wtime_iter = __wtime_elems.into_iter();");
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { break; }
            var arg: u8[..64] = "";
            format(arg, "__wtime_t_raw_", i);
            format(out, " let ", arg, " = __wtime_iter.next().ok_or_else(|| ", p, "::ComponentError::canon(\"tuple too short\"))?; let __wtime_t_", i, " = ");
            host_lift(out, doc, scope, p, item, arg);
            out.push(';');
            i += 1;
        }
        out.append(" (");
        for j in i {
            if j != 0 { out.append(", "); }
            format(out, "__wtime_t_", j);
        }
        if i == 1 { out.push(','); }
        out.append(") }");
    } else {
        out.push('<');
        host_type(out, doc, scope, ty);
        format(out, " as ::core::convert::TryFrom<", p, "::ComponentVal>>::try_from(", raw, ")?");
    }
}

recursive fn host_lower(out: u8[>..]&, doc: const wcomp::WitDoc&, scope: i64, p: const u8[:], ty: const u8[:], value: const u8[:]) {
    let alias = host_alias(doc, scope, ty);
    if alias >= 0 {
        host_lower(out, doc, definition_scope(doc, alias), p, alias_target(doc, alias), value);
        return;
    }
    if primitive(ty) {
        format(out, p, "::ComponentVal::");
        kebab_to_pascal(out, ty);
        format(out, "(", value, ")");
    } else if ty == "list<u8>" { format(out, p, "::ComponentVal::bytes(&", value, ")"); }
    else if wit_generic(ty, "list") {
        format(out, p, "::ComponentVal::List((", value, ").into_iter().map(|__wtime_item| ");
        host_lower(out, doc, scope, p, type_arg(ty, 0), "__wtime_item");
        out.append(").collect())");
    } else if wit_generic(ty, "option") {
        format(out, "match ", value, " { ::core::option::Option::None => ", p, "::ComponentVal::none(), ::core::option::Option::Some(__wtime_inner) => ", p, "::ComponentVal::some(");
        host_lower(out, doc, scope, p, type_arg(ty, 0), "__wtime_inner");
        out.append(") }");
    } else if result_type(ty) {
        format(out, "match ", value, " { ");
        for i in 2 {
            if i > 0 { out.append(", "); }
            let arg = if i == 0 { "__wtime_ok" } else { "__wtime_err" };
            let item = type_arg(ty, i);
            format(out, "::core::result::Result::", if i == 0 { "Ok" } else { "Err" }, "(", arg, ") => { let _ = &", arg, "; ", p, "::ComponentVal::", if i == 0 { "ok" } else { "err" }, "(::core::option::Option::");
            if item.len == 0 || item == "_" { out.append("None"); }
            else {
                out.append("Some(");
                host_lower(out, doc, scope, p, item, arg);
                out.push(')');
            }
            out.append(") }");
        }
        out.append(" }");
    } else if wit_generic(ty, "tuple") {
        format(out, "{ let __wtime_tup = ", value, "; ", p, "::ComponentVal::Tuple(::std::vec![");
        var i: i64 = 0;
        while true {
            let item = type_arg(ty, i);
            if item.len == 0 { break; }
            if i > 0 { out.append(", "); }
            var arg: u8[..64] = "";
            format(arg, "__wtime_tup.", i);
            host_lower(out, doc, scope, p, item, arg);
            i += 1;
        }
        out.append("]) }");
    } else if resource_type(doc, scope, ty) >= 0 {
        format(out, "(", value, if wit_generic(ty, "borrow") { ").into_borrow()" } else { ").into_own()" });
    } else { format(out, "<", p, "::ComponentVal as ::core::convert::From<_>>::from(", value, ")"); }
}

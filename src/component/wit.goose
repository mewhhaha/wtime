namespace wcomp;

import std;

enum WitItemKind {
    Interface,
    World,
    Record,
    Enum,
    Flags,
    Variant,
    Func,
    Import,
    Export,
    TypeAlias,
    Resource,
}

struct WitSpan {
    start: i64 = 0,
    len: i64 = 0,
}

struct WitParam {
    name: WitSpan = WitSpan {},
    ty: WitSpan = WitSpan {},
}

struct WitFunc {
    // Nonnegative indices denote an interface, -1-index denotes a world.
    scope: i64 = -1,
    asynchronous: bool = false,
    name: WitSpan = WitSpan {},
    params_start: i64 = 0,
    params_len: i64 = 0,
    has_result: bool = false,
    result_ty: WitSpan = WitSpan {},
}

struct WitTypeDef {
    kind: WitItemKind = WitItemKind.Record,
    name: WitSpan = WitSpan {},
    fields_start: i64 = 0,
    fields_len: i64 = 0,
}

struct WitUse {
    source: WitSpan,
    original: WitSpan,
    local: WitSpan,
    definition: i64 = -1,
}

struct WitInterface {
    inline_item: bool = false,
    package_name: WitSpan = WitSpan {},
    uses_start: i64 = 0,
    uses_len: i64 = 0,
    name: WitSpan = WitSpan {},
    funcs_start: i64 = 0,
    funcs_len: i64 = 0,
    types_start: i64 = 0,
    types_len: i64 = 0,
}

struct WitWorldItem {
    name: WitSpan = WitSpan {},
    func: i64 = -1,
    iface: i64 = -1,
}

struct WitWorld {
    uses_start: i64 = 0,
    uses_len: i64 = 0,
    name: WitSpan = WitSpan {},
    imports_start: i64 = 0,
    imports_len: i64 = 0,
    exports_start: i64 = 0,
    exports_len: i64 = 0,
}

root struct WitDoc {
    src: u8[>..] = [],
    has_package: bool = false,
    package_name: WitSpan = WitSpan {},
    interfaces: WitInterface[>..] = [],
    worlds: WitWorld[>..] = [],
    uses: WitUse[>..] = [],
    world_uses: WitUse[>..] = [],
    funcs: WitFunc[>..] = [],
    params: WitParam[>..] = [],
    typedefs: WitTypeDef[>..] = [],
    world_items: WitWorldItem[>..] = [],
}

fn wit_str(d: const WitDoc&, sp: WitSpan) -> const u8[:] {
    d.src[sp.start..sp.start + sp.len]
}

fn is_wit_ident(b: u8) -> bool {
    (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9') || b == '-' || b == '_' || b == '%'
}

fn wit_skip_ws(src: const u8[:], pos: i64&) {
    while pos < src.len {
        let b = src[pos];
        if b == ' ' || b == '\t' || b == '\r' || b == '\n' { pos += 1; continue; }
        if b == '/' && pos + 1 < src.len && src[pos + 1] == '/' {
            pos += 2;
            while pos < src.len && src[pos] != '\n' { pos += 1; }
            continue;
        }
        if b == '/' && pos + 1 < src.len && src[pos + 1] == '*' {
            pos += 2;
            while pos + 1 < src.len && !(src[pos] == '*' && src[pos + 1] == '/') { pos += 1; }
            if pos + 1 < src.len { pos += 2; }
            continue;
        }
        break;
    }
}

fn wit_read_ident(src: const u8[:], pos: i64&) -> WitSpan {
    wit_skip_ws(src, pos);
    let st = pos;
    while pos < src.len && is_wit_ident(src[pos]) { pos += 1; }
    let name = if pos > st+1 && src[st] == '%' { st+1 } else { st };
    return WitSpan { start: name, len: pos-name };
}

fn wit_read_type_expr(src: const u8[:], pos: i64&) -> WitSpan {
    wit_skip_ws(src, pos);
    let st = pos;
    var depth: i64 = 0;
    while pos < src.len {
        let b = src[pos];
        if b == '<' { depth += 1; pos += 1; }
        else if b == '>' {
            if depth == 0 { break; }
            depth -= 1;
            pos += 1;
        } else if depth == 0 && (b == ',' || b == ')' || b == ';' || b == '}' || b == '{') {
            break;
        } else {
            pos += 1;
        }
    }
    var end = pos;
    while end > st && (src[end - 1] == ' ' || src[end - 1] == '\t' || src[end - 1] == '\n' || src[end - 1] == '\r') {
        end -= 1;
    }
    return WitSpan { start: st, len: end - st };
}

fn wit_expect_char(src: const u8[:], pos: i64&, ch: u8) -> bool {
    wit_skip_ws(src, pos);
    if pos < src.len && src[pos] == ch {
        pos += 1;
        return true;
    }
    return false;
}

fn wit_parse_func_sig(doc: WitDoc&, src: const u8[:], pos: i64&, name: WitSpan, asynchronous: bool = false, receiver: WitSpan = WitSpan {}) -> bool {
    if !wit_expect_char(src, pos, '(') { return false; }
    let pstart = doc.params.len;
    if receiver.len > 0 {
        let start = doc.src.len;
        format(doc.src, "selfborrow<", src[receiver.start..receiver.start+receiver.len], ">");
        doc.params.push(WitParam { name: WitSpan { start: start, len: 4 }, ty: WitSpan { start: start+4, len: receiver.len+8 } });
    }
    while true {
        wit_skip_ws(src, pos);
        if pos >= src.len { return false; }
        if src[pos] == ')' { pos += 1; break; }
        let pname = wit_read_ident(src, pos);
        if !wit_expect_char(src, pos, ':') { return false; }
        let pty = wit_read_type_expr(src, pos);
        doc.params.push(WitParam { name: pname, ty: pty });
        wit_skip_ws(src, pos);
        if pos < src.len && src[pos] == ',' { pos += 1; }
    }
    let plen = doc.params.len - pstart;
    var has_res = false;
    var res_ty = WitSpan {};
    wit_skip_ws(src, pos);
    if pos + 1 < src.len && src[pos] == '-' && src[pos + 1] == '>' {
        pos += 2;
        has_res = true;
        res_ty = wit_read_type_expr(src, pos);
    }
    let _ = wit_expect_char(src, pos, ';');
    doc.funcs.push(WitFunc { scope: -1-doc.worlds.len, name: name, asynchronous: asynchronous, params_start: pstart, params_len: plen, has_result: has_res, result_ty: res_ty });
    return true;
}

fn wit_use(src: const u8[:], pos: i64&, uses: WitUse[>..]&) -> bool {
    wit_skip_ws(src, pos);
    let st = pos;
    // Package versions can contain several periods before the member list.
    while pos < src.len && src[pos] != '{' && src[pos] != ';' && src[pos] != '}' { pos += 1; }
    var end = pos;
    while end > st && src[end-1] <= 32 { end -= 1; }
    if end <= st+1 || src[end-1] != '.' || !wit_expect_char(src, pos, '{') { return false; }
    let source = WitSpan { start: st, len: end-st-1 };
    while !wit_expect_char(src, pos, '}') {
        let original = wit_read_ident(src, pos);
        if original.len == 0 { return false; }
        var local = original;
        let alias = wit_read_ident(src, pos);
        if alias.len != 0 {
            if src[alias.start..alias.start+alias.len] != "as" { return false; }
            local = wit_read_ident(src, pos);
            if local.len == 0 { return false; }
        }
        uses.push(WitUse { source: source, original: original, local: local, .. });
        if !wit_expect_char(src, pos, ',') { if !wit_expect_char(src, pos, '}') { return false; } break; }
    }
    return wit_expect_char(src, pos, ';');
}

fn wit_resource(doc: WitDoc&, src: const u8[:], pos: i64&) -> bool {
    let name = wit_read_ident(src, pos);
    if name.len == 0 { return false; }
    doc.typedefs.push(WitTypeDef { kind: WitItemKind.Resource, name: name, .. });
    if wit_expect_char(src, pos, ';') { return true; }
    if !wit_expect_char(src, pos, '{') { return false; }
    while !wit_expect_char(src, pos, '}') {
        let m = wit_read_ident(src, pos);
        if m.len == 0 { return false; }
        let method = src[m.start..m.start+m.len];
        let ctor = method == "constructor";
        var is_static = false;
        var asynchronous = false;
        if !ctor {
            if !wit_expect_char(src, pos, ':') { return false; }
            var k = wit_read_ident(src, pos);
            is_static = src[k.start..k.start+k.len] == "static";
            if is_static { k = wit_read_ident(src, pos); }
            asynchronous = src[k.start..k.start+k.len] == "async";
            if asynchronous { k = wit_read_ident(src, pos); }
            if src[k.start..k.start+k.len] != "func" { return false; }
        }
        let start = doc.src.len;
        doc.src.append(if ctor { "[constructor]" } else { if is_static { "[static]" } else { "[method]" } });
        doc.src.append(src[name.start..name.start+name.len]);
        if !ctor { doc.src.push('.'); doc.src.append(method); }
        let canonical = WitSpan { start: start, len: doc.src.len-start };
        let receiver = if is_static || ctor { WitSpan {} } else { name };
        if !wit_parse_func_sig(doc, src, pos, canonical, asynchronous, receiver) { return false; }
        if ctor {
            doc.funcs[doc.funcs.len-1].has_result = true;
            doc.funcs[doc.funcs.len-1].result_ty = name;
        }
    }
    return true;
}

fn wit_interface(doc: WitDoc&, src: const u8[:], pos: i64&, iname: WitSpan, inline_item: bool, err: u8[>..]&) -> bool {
    if !wit_expect_char(src, pos, '{') { err.append("expected '{' after interface name"); return false; }
    let ustart = doc.uses.len;
    let fstart = doc.funcs.len;
    let tstart = doc.typedefs.len;
    while true {
        wit_skip_ws(src, pos);
        if pos >= src.len { err.append("unclosed interface"); return false; }
        if src[pos] == '}' { pos += 1; break; }
        let item_kw = wit_read_ident(src, pos);
        let ik = src[item_kw.start..item_kw.start + item_kw.len];
        if ik == "record" || ik == "variant" || ik == "enum" || ik == "flags" {
            let tname = wit_read_ident(src, pos);
            if !wit_expect_char(src, pos, '{') { err.append("expected '{' in type definition"); return false; }
            let fld_start = doc.params.len;
            while true {
                wit_skip_ws(src, pos);
                if pos >= src.len { err.append("unclosed type definition"); return false; }
                if src[pos] == '}' { pos += 1; break; }
                let fname = wit_read_ident(src, pos);
                if fname.len == 0 { err.append("expected field name"); return false; }
                var fty = WitSpan {};
                wit_skip_ws(src, pos);
                if pos < src.len && src[pos] == ':' {
                    pos += 1;
                    fty = wit_read_type_expr(src, pos);
                } else if pos < src.len && src[pos] == '(' {
                    pos += 1;
                    fty = wit_read_type_expr(src, pos);
                    let _ = wit_expect_char(src, pos, ')');
                }
                doc.params.push(WitParam { name: fname, ty: fty });
                wit_skip_ws(src, pos);
                if pos < src.len && src[pos] == ',' { pos += 1; }
            }
            let tk = if ik == "record" { WitItemKind.Record }
                else if ik == "enum" { WitItemKind.Enum }
                else if ik == "flags" { WitItemKind.Flags }
                else { WitItemKind.Variant };
            doc.typedefs.push(WitTypeDef { kind: tk, name: tname, fields_start: fld_start, fields_len: doc.params.len - fld_start });
        } else if ik == "type" {
            let tname = wit_read_ident(src, pos);
            let _ = wit_expect_char(src, pos, '=');
            let rhs = wit_read_type_expr(src, pos);
            let _ = wit_expect_char(src, pos, ';');
            let fld_start = doc.params.len;
            doc.params.push(WitParam { name: tname, ty: rhs });
            doc.typedefs.push(WitTypeDef { kind: WitItemKind.TypeAlias, name: tname, fields_start: fld_start, fields_len: 1 });
        } else if ik == "use" {
            if !wit_use(src, pos, doc.uses) { err.append("invalid interface use"); return false; }
        } else if ik == "resource" {
            if !wit_resource(doc, src, pos) { err.append("invalid resource declaration"); return false; }
        } else {
            // func declaration: `name: func(...) -> ...;`
            if !wit_expect_char(src, pos, ':') { err.append("expected ':' in interface item"); return false; }
            var fk = wit_read_ident(src, pos);
            let asynchronous = src[fk.start..fk.start + fk.len] == "async";
            if asynchronous { fk = wit_read_ident(src, pos); }
            let fks = src[fk.start..fk.start + fk.len];
            if fks == "func" {
                if !wit_parse_func_sig(doc, src, pos, item_kw, asynchronous) { err.append("invalid func signature"); return false; }
            } else {
                while pos < src.len && src[pos] != ';' { pos += 1; }
                let _ = wit_expect_char(src, pos, ';');
            }
        }
    }
    for i in fstart..doc.funcs.len { doc.funcs[i].scope = doc.interfaces.len; }
    doc.interfaces.push(WitInterface {
        inline_item: inline_item,
        package_name: doc.package_name,
        uses_start: ustart,
        uses_len: doc.uses.len - ustart,
        name: iname,
        funcs_start: fstart,
        funcs_len: doc.funcs.len - fstart,
        types_start: tstart,
        types_len: doc.typedefs.len - tstart,
    });
    return true;
}

fn wit_interface_id(doc: const WitDoc&, iface: WitInterface, out: u8[>..]&) {
    let pkg = wit_str(doc, iface.package_name);
    var at = pkg.len;
    for i in pkg.len { if pkg[i] == '@' { at = i; break; } }
    if at > 0 && !iface.inline_item { out.append(pkg[..at]); out.push('/'); }
    out.append(wit_str(doc, iface.name));
    if !iface.inline_item { out.append(pkg[at..]); }
}

fn wit_resolve_interface(doc: const WitDoc&, name: WitSpan, pkg: WitSpan) -> i64 {
    for j in doc.interfaces.len {
        let iface = doc.interfaces[j];
        if iface.inline_item { continue; }
        if wit_str(doc, pkg) == wit_str(doc, iface.package_name) && wit_str(doc, name) == wit_str(doc, iface.name) { return j; }
        var link: u8[>..] = [];
        wit_interface_id(doc, iface, link);
        if wit_str(doc, name) == link { return j; }
    }
    return -1;
}

fn wit_definition(doc: const WitDoc&, item: WitUse, pkg: WitSpan) -> i64 {
    var current = item;
    var owner = pkg;
    // Bound alias traversal by the number of declarations, including on cycles.
    for depth in doc.uses.len + 1 {
        let id = wit_resolve_interface(doc, current.source, owner);
        if id < 0 { return -1; }
        let iface = doc.interfaces[id];
        for i in iface.types_start..iface.types_start + iface.types_len {
            if wit_str(doc, doc.typedefs[i].name) == wit_str(doc, current.original) { return i; }
        }
        var found = false;
        for i in iface.uses_start..iface.uses_start + iface.uses_len {
            if wit_str(doc, doc.uses[i].local) == wit_str(doc, current.original) {
                current = doc.uses[i];
                owner = iface.package_name;
                found = true;
                break;
            }
        }
        if !found { break; }
    }
    return -1;
}

// Offsets are relative to the concatenated WIT input. A package header
// may be provided by a sibling file, even one later in the input.
struct WitSource {
    start: i64,
    path: WitSpan,
    package_name: WitSpan,
}

struct WitDeclaration {
    name: WitSpan,
    package_name: WitSpan,
    path: WitSpan,
    world: bool,
}

fn wit_package(src: const u8[:], pos: i64&) -> WitSpan {
    wit_skip_ws(src, pos);
    let st = pos;
    while pos < src.len && src[pos] != ';' && src[pos] != '\n' { pos += 1; }
    var end = pos;
    while end > st && src[end-1] <= 32 { end -= 1; }
    let _ = wit_expect_char(src, pos, ';');
    return WitSpan { start: st, len: end-st };
}

fn wit_declare(doc: const WitDoc&, declarations: WitDeclaration[>..]&, paths: const u8[:],
    path: WitSpan, name: WitSpan, world: bool, err: u8[>..]&) -> bool {
    let label = wit_str(doc, name);
    let pkg = wit_str(doc, doc.package_name);
    for prev in declarations {
        if wit_str(doc, prev.name) != label || wit_str(doc, prev.package_name) != pkg { continue; }
        let first = paths[prev.path.start..prev.path.start+prev.path.len];
        let second = paths[path.start..path.start+path.len];
        let kind = if world { "world" } else { "interface" };
        if world == prev.world {
            format(err, "duplicate ", kind, " '", label, "' in package '", pkg, "' (files '", first, "' and '", second, "')");
        } else {
            format(err, "duplicate item '", label, "' in package '", pkg, "': ", kind, " in '", second, "' collides with ",
                if prev.world { "world" } else { "interface" }, " in '", first, "'");
        }
        return false;
    }
    declarations.push(WitDeclaration { name: name, package_name: doc.package_name, path: path, world: world });
    return true;
}

fn wit_parse(src: const u8[:], doc: WitDoc&) -> bool, u8[>..] {
    var files: WitSource[>..] = [];
    return wit_parse_sources(src, doc, files, "<input>");
}

fn wit_parse_sources(src: const u8[:], doc: WitDoc&, files: const WitSource[:], paths: const u8[:]) -> bool, u8[>..] {
    var declarations: WitDeclaration[>..] = [];
    var file: i64 = 0;
    var path = WitSpan { start: 0, len: paths.len };
    var err: u8[>..] = [];
    doc.src.append(src);
    var pos: i64 = 0;

    while true {
        wit_skip_ws(src, pos);
        if pos >= src.len { break; }
        while file < files.len && files[file].start <= pos {
            path = files[file].path;
            doc.package_name = files[file].package_name;
            doc.has_package = doc.package_name.len != 0;
            file += 1;
        }
        let kw = wit_read_ident(src, pos);
        let kws = src[kw.start..kw.start + kw.len];
        if kws == "package" {
            doc.has_package = true;
            doc.package_name = wit_package(src, pos);
        } else if kws == "interface" {
            let iname = wit_read_ident(src, pos);
            if !wit_declare(doc, declarations, paths, path, iname, false, err) { return false, err; }
            if !wit_interface(doc, src, pos, iname, false, err) { return false, err; }
        } else if kws == "world" {
            let wname = wit_read_ident(src, pos);
            if !wit_declare(doc, declarations, paths, path, wname, true, err) { return false, err; }
            if !wit_expect_char(src, pos, '{') { err.append("expected '{' after world name"); return false, err; }
            let ustart = doc.world_uses.len;
            let imp_start = doc.world_items.len;
            var imp_cnt: i64 = 0;
            var exp_items: WitWorldItem[>..] = [];
            while true {
                wit_skip_ws(src, pos);
                if pos >= src.len { err.append("unclosed world"); return false, err; }
                if src[pos] == '}' { pos += 1; break; }
                let ik = wit_read_ident(src, pos);
                let iks = src[ik.start..ik.start + ik.len];
                if iks == "use" {
                    if !wit_use(src, pos, doc.world_uses) { err.append("invalid world use"); return false, err; }
                } else if iks == "import" || iks == "export" {
                    let name = wit_read_ident(src, pos);
                    if name.len == 0 { err.append("expected world item name"); return false, err; }
                    var item = WitWorldItem { name: name, .. };
                    if wit_expect_char(src, pos, ':') {
                        var kind = wit_read_ident(src, pos);
                        let asynchronous = src[kind.start..kind.start + kind.len] == "async";
                        if asynchronous { kind = wit_read_ident(src, pos); }
                        if src[kind.start..kind.start + kind.len] == "func" {
                            item.func = doc.funcs.len;
                            if !wit_parse_func_sig(doc, src, pos, name, asynchronous) {
                                err.append("invalid world function signature");
                                return false, err;
                            }
                        } else if src[kind.start..kind.start + kind.len] == "interface" {
                            item.iface = doc.interfaces.len;
                            if !wit_interface(doc, src, pos, name, true, err) { return false, err; }
                            let _ = wit_expect_char(src, pos, ';');
                        } else {
                            // Preserve qualified paths for the interface resolver.
                            pos = name.start;
                            item.name = wit_read_type_expr(src, pos);
                            let _ = wit_expect_char(src, pos, ';');
                        }
                    } else { let _ = wit_expect_char(src, pos, ';'); }
                    if iks == "import" {
                        doc.world_items.push(item);
                        imp_cnt += 1;
                    } else { exp_items.push(item); }
                } else {
                    while pos < src.len && src[pos] != ';' && src[pos] != '}' { pos += 1; }
                    if pos < src.len && src[pos] == ';' { pos += 1; }
                }
            }
            let exp_start = doc.world_items.len;
            for ei in exp_items { doc.world_items.push(ei); }
            doc.worlds.push(WitWorld {
                uses_start: ustart,
                uses_len: doc.world_uses.len - ustart,
                name: wname,
                imports_start: imp_start,
                imports_len: imp_cnt,
                exports_start: exp_start,
                exports_len: exp_items.len,
            });
        } else {
            format(err, "unexpected token in WIT: ", kws);
            return false, err;
        }
    }
    // Resolve named world references after all interfaces, including forward declarations.
    for i in doc.world_items.len {
        let item = doc.world_items[i];
        if item.func != -1 || item.iface != -1 { continue; }
        let id = wit_resolve_interface(doc, item.name, doc.package_name);
        doc.world_items[i].iface = id;
    }
    for iface in doc.interfaces {
        for i in iface.uses_start..iface.uses_start + iface.uses_len {
            let definition = wit_definition(doc, doc.uses[i], iface.package_name);
            doc.uses[i].definition = definition;
        }
    }
    for i in doc.world_uses.len {
        let definition = wit_definition(doc, doc.world_uses[i], doc.package_name);
        doc.world_uses[i].definition = definition;
    }
    return true, err;
}

namespace wcomp;

import std;
import component.semver;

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
    source: WitSpan = WitSpan {},
    link_name: WitSpan = WitSpan {},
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

struct WitInclude {
    target: WitSpan,
    start: i64,
    count: i64,
    world: i64 = -1,
}

struct WitAlias {
    package_name: WitSpan,
    original: WitSpan,
    local: WitSpan,
}

struct WitWorld {
    package_name: WitSpan = WitSpan {},
    source: WitSpan = WitSpan {},
    includes_start: i64 = 0,
    includes_len: i64 = 0,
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
    includes: WitInclude[>..] = [],
    renames: WitAlias[>..] = [],
    aliases: WitAlias[>..] = [],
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

fn wit_skip_trivia(src: const u8[:], pos: i64&) -> i64 {
    while pos < src.len {
        let b = src[pos];
        if b == ' ' || b == '\t' || b == '\r' || b == '\n' { pos += 1; continue; }
        if b == '/' && pos + 1 < src.len && src[pos + 1] == '/' {
            pos += 2;
            while pos < src.len && src[pos] != '\n' { pos += 1; }
            continue;
        }
        if b == '/' && pos + 1 < src.len && src[pos + 1] == '*' {
            let start = pos;
            pos += 2;
            var depth: i64 = 1;
            while pos + 1 < src.len && depth > 0 {
                if src[pos] == '/' && src[pos+1] == '*' { pos += 2; depth += 1; }
                else if src[pos] == '*' && src[pos+1] == '/' { pos += 2; depth -= 1; }
                else { pos += 1; }
            }
            if depth > 0 { pos = src.len; return start; }
            continue;
        }
        break;
    }
    return -1;
}

fn wit_skip_ws(src: const u8[:], pos: i64&) {
    let _ = wit_skip_trivia(src, pos);
}

// A block comment cannot span files, even in a multi-file package.
fn wit_check_comments(src: const u8[:], files: const WitSource[:], paths: const u8[:], err: u8[>..]&) {
    for i in if files.len > 0 { files.len } else { 1 } {
        let start = if files.len > 0 { files[i].start } else { 0 };
        let end = if i+1 < files.len { files[i+1].start } else { src.len };
        let text = src[start..end];
        var pos: i64 = 0;
        while pos < text.len {
            if text[pos] == '/' {
                let unfinished = wit_skip_trivia(text, pos);
                if unfinished >= 0 {
                    if files.len > 0 {
                        let path = files[i].path;
                        format(err, "in '", paths[path.start..path.start+path.len], "': ");
                    }
                    format(err, "unterminated block comment at offset ", unfinished);
                    return;
                }
            }
            pos += 1;
        }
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

// Gates precede declarations. Only skip them at item boundaries, since
// qualified package paths also use '@' to introduce a version.
fn wit_skip_gates(src: const u8[:], pos: i64&, err: u8[>..]&) -> bool {
    wit_skip_ws(src, pos);
    while pos < src.len && src[pos] == '@' {
        pos += 1;
        if wit_read_ident(src, pos).len == 0 { err.append("expected gate name"); return false; }
        if wit_expect_char(src, pos, '(') {
            var depth: i64 = 1;
            while depth > 0 {
                wit_skip_ws(src, pos);
                if pos == src.len { err.append("unterminated gate annotation"); return false; }
                if src[pos] == '(' { depth += 1; }
                else if src[pos] == ')' { depth -= 1; }
                pos += 1;
            }
        }
        wit_skip_ws(src, pos);
    }
    return true;
}

struct WitContext {
    file: const u8[:],
    base: i64,
    name: WitSpan,
    world: bool,
}

fn wit_punctuation(src: const u8[:], pos: i64) -> const u8[:] {
    if pos >= src.len { return "Eof"; }
    if pos+1 < src.len && src[pos..pos+2] == "->" { return "Arrow"; }
    let b = src[pos];
    if b == ',' { return "Comma"; }
    if b == ':' { return "Colon"; }
    if b == ';' { return "Semicolon"; }
    if b == '(' { return "LParen"; }
    if b == ')' { return "RParen"; }
    if b == '{' { return "LBrace"; }
    if b == '}' { return "RBrace"; }
    if b == '<' { return "LAngle"; }
    if b == '>' { return "RAngle"; }
    if b == '=' { return "Equals"; }
    if b == '@' { return "At"; }
    if b == '.' { return "Dot"; }
    if b == '/' { return "Slash"; }
    if b == '*' { return "Star"; }
    if b == '+' { return "Plus"; }
    return "";
}

fn wit_parse_func_sig(doc: WitDoc&, src: const u8[:], pos: i64&, ctx: WitContext, err: u8[>..]&,
    name: WitSpan, asynchronous: bool = false, receiver: WitSpan = WitSpan {}) -> bool {
    if !wit_expect_char(src, pos, '(') { return false; }
    let pstart = doc.params.len;
    if receiver.len > 0 {
        let start = doc.src.len;
        format(doc.src, "selfborrow<", src[receiver.start..receiver.start+receiver.len], ">");
        doc.params.push(WitParam { name: WitSpan { start: start, len: 4 }, ty: WitSpan { start: start+4, len: receiver.len+8 } });
    }
    while true {
        wit_skip_ws(src, pos);
        if pos < src.len && src[pos] == ')' { pos += 1; break; }
        let found = wit_punctuation(src, pos);
        if found.len != 0 {
            format(err, "in '", ctx.file, "' (", if ctx.world { "world" } else { "interface" }, " '", wit_str(doc, ctx.name),
                   "'): expected identifier, found ", found, " at offset ", pos-ctx.base);
            return false;
        }
        let pname = wit_read_ident(src, pos);
        if pname.len == 0 || !wit_expect_char(src, pos, ':') { return false; }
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

fn wit_resource(doc: WitDoc&, src: const u8[:], pos: i64&, ctx: WitContext, err: u8[>..]&) -> bool {
    let name = wit_read_ident(src, pos);
    if name.len == 0 { return false; }
    doc.typedefs.push(WitTypeDef { kind: WitItemKind.Resource, name: name, .. });
    if wit_expect_char(src, pos, ';') { return true; }
    if !wit_expect_char(src, pos, '{') { return false; }
    while true {
        if !wit_skip_gates(src, pos, err) { return false; }
        if wit_expect_char(src, pos, '}') { break; }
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
        if !wit_parse_func_sig(doc, src, pos, ctx, err, canonical, asynchronous, receiver) { return false; }
        if ctor {
            doc.funcs[doc.funcs.len-1].has_result = true;
            doc.funcs[doc.funcs.len-1].result_ty = name;
        }
    }
    return true;
}

fn wit_interface(doc: WitDoc&, src: const u8[:], pos: i64&, iname: WitSpan, path: WitSpan, inline_item: bool, ctx: WitContext, err: u8[>..]&) -> bool {
    if !wit_expect_char(src, pos, '{') { err.append("expected '{' after interface name"); return false; }
    let ustart = doc.uses.len;
    let fstart = doc.funcs.len;
    let tstart = doc.typedefs.len;
    while true {
        if !wit_skip_gates(src, pos, err) { return false; }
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
            if !wit_resource(doc, src, pos, ctx, err) { if err.len == 0 { err.append("invalid resource declaration"); } return false; }
        } else {
            // func declaration: `name: func(...) -> ...;`
            if !wit_expect_char(src, pos, ':') { err.append("expected ':' in interface item"); return false; }
            var fk = wit_read_ident(src, pos);
            let asynchronous = src[fk.start..fk.start + fk.len] == "async";
            if asynchronous { fk = wit_read_ident(src, pos); }
            let fks = src[fk.start..fk.start + fk.len];
            if fks == "func" {
                if !wit_parse_func_sig(doc, src, pos, ctx, err, item_kw, asynchronous) {
                    if err.len == 0 { err.append("invalid func signature"); }
                    return false;
                }
            } else {
                while pos < src.len && src[pos] != ';' { pos += 1; }
                let _ = wit_expect_char(src, pos, ';');
            }
        }
    }
    for i in fstart..doc.funcs.len { doc.funcs[i].scope = doc.interfaces.len; }
    doc.interfaces.push(WitInterface {
        source: path,
        link_name: WitSpan {},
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
    if iface.link_name.len > 0 { out.append(wit_str(doc, iface.link_name)); return; }
    let pkg = wit_str(doc, iface.package_name);
    var at = pkg.len;
    for i in pkg.len { if pkg[i] == '@' { at = i; break; } }
    if at > 0 && !iface.inline_item { out.append(pkg[..at]); out.push('/'); }
    out.append(wit_str(doc, iface.name));
    if !iface.inline_item { out.append(pkg[at..]); }
}

fn wit_resolve_alias(doc: const WitDoc&, name: WitSpan, pkg: WitSpan) -> WitSpan {
    var current = name;
    for depth in doc.aliases.len {
        var changed = false;
        for alias in doc.aliases {
            if wit_str(doc, alias.package_name) == wit_str(doc, pkg) && wit_str(doc, current) == wit_str(doc, alias.local) {
                current = alias.original;
                changed = true;
                break;
            }
        }
        if !changed { break; }
    }
    return current;
}

fn wit_resolve_interface(doc: const WitDoc&, target: WitSpan, pkg: WitSpan) -> i64 {
    let name = wit_resolve_alias(doc, target, pkg);
    var best: u8[>..] = [];
    var selected: i64 = -1;
    for j in doc.interfaces.len {
        let iface = doc.interfaces[j];
        if iface.inline_item || iface.link_name.len > 0 { continue; }
        if wit_str(doc, pkg) == wit_str(doc, iface.package_name) && wit_str(doc, name) == wit_str(doc, iface.name) { return j; }
        var link: u8[>..] = [];
        wit_interface_id(doc, iface, link);
        if wit_str(doc, name) == link { return j; }
        if wit_candidate(wit_str(doc, name), link, best) { best.clear(); best.append(link); selected = j; }
    }
    return selected;
}

// A versioned import keeps its requested linker key even when its types
// come from a compatible declaration. Share the declaration's ranges.
fn wit_link_interface(doc: WitDoc&, id: i64, target: WitSpan) -> i64 {
    let name = wit_str(doc, target);
    if split_at(name, '@') == name.len { return id; }
    var iface = doc.interfaces[id];
    var key: u8[>..] = [];
    wit_interface_id(doc, iface, key);
    if name == key { return id; }
    for i in doc.interfaces.len {
        if wit_str(doc, doc.interfaces[i].link_name) == name { return i; }
    }
    iface.link_name = target;
    // Function signatures refer to the module in which they are emitted.
    let first = doc.funcs.len;
    for i in iface.funcs_start..iface.funcs_start+iface.funcs_len {
        var f = doc.funcs[i];
        f.scope = doc.interfaces.len;
        doc.funcs.push(f);
    }
    iface.funcs_start = first;
    doc.interfaces.push(iface);
    return doc.interfaces.len-1;
}

fn wit_external(doc: const WitDoc&, target: WitSpan) -> bool {
    let name = wit_str(doc, target);
    let slash = split_at(name, '/');
    if slash == name.len { return false; }
    for iface in doc.interfaces {
        let pkg = wit_str(doc, iface.package_name);
        if pkg[..split_at(pkg, '@')] == name[..slash] { return false; }
    }
    for world in doc.worlds {
        let pkg = wit_str(doc, world.package_name);
        if pkg[..split_at(pkg, '@')] == name[..slash] { return false; }
    }
    return true;
}

fn wit_definition(doc: WitDoc&, item: WitUse, id: i64, err: u8[>..]&) -> i64 {
    if id < 0 {
        // Out-of-tree types are opaque resources until their package is supplied.
        doc.typedefs.push(WitTypeDef { kind: WitItemKind.Resource, name: item.local, .. });
        return doc.typedefs.len-1;
    }
    let iface = doc.interfaces[id];
    let name = wit_str(doc, item.original);
    for i in iface.types_start..iface.types_start+iface.types_len {
        if wit_str(doc, doc.typedefs[i].name) == name { return i; }
    }
    for i in iface.uses_start..iface.uses_start+iface.uses_len {
        if wit_str(doc, doc.uses[i].local) == name { return doc.uses[i].definition; }
    }
    format(err, "interface '", wit_str(doc, item.source), "' does not export type '", name, "'");
    return -1;
}

fn wit_unresolved(doc: const WitDoc&, raw: WitSpan, pkg: WitSpan, kind: const u8[:], err: u8[>..]&) {
    let name = wit_str(doc, raw);
    let target = wit_str(doc, wit_resolve_alias(doc, raw, pkg));
    format(err, "unresolved WIT ", kind, " '", name, "'");
    if target != name { format(err, " (aliased to '", target, "')"); }
}

fn wit_interface_error(doc: const WitDoc&, paths: const u8[:], iface: WitInterface, err: u8[>..]&) {
    format(err, "in '", paths[iface.source.start..iface.source.start+iface.source.len], "' (interface '", wit_str(doc, iface.name), "'): ");
}

// Bind declarations before looking up members. A use of a local interface
// depends on its entire type environment, even when the member is direct.
fn wit_resolve_uses(doc: WitDoc&, paths: const u8[:], err: u8[>..]&) {
    var done: bool[>..] = [];
    var targets: i64[>..] = [];
    done.resize(doc.interfaces.len, false);
    targets.resize(doc.uses.len, -1);
    for iface in doc.interfaces {
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            let raw = doc.uses[i].source;
            let id = wit_resolve_interface(doc, raw, iface.package_name);
            if id < 0 && !wit_external(doc, wit_resolve_alias(doc, raw, iface.package_name)) { targets[i] = -2; }
            else { targets[i] = id; }
        }
    }
    while true {
        var pending: i64 = -1;
        var edge: i64 = -1;
        var progress = false;
        for id in doc.interfaces.len {
            if done[id] { continue; }
            let iface = doc.interfaces[id];
            var ready = true;
            for i in iface.uses_start..iface.uses_start+iface.uses_len {
                let target = targets[i];
                if target == -2 || (target >= 0 && !done[target]) {
                    if pending < 0 { pending = id; edge = i; }
                    ready = false;
                    break;
                }
            }
            if !ready { continue; }
            for i in iface.uses_start..iface.uses_start+iface.uses_len {
                let item = doc.uses[i];
                var message: u8[>..] = [];
                let definition = wit_definition(doc, item, targets[i], message);
                if definition < 0 {
                    wit_interface_error(doc, paths, iface, err);
                    err.append(message);
                    return;
                }
                doc.uses[i].definition = definition;
            }
            done[id] = true;
            progress = true;
        }
        if pending < 0 { return; }
        if !progress {
            let iface = doc.interfaces[pending];
            wit_interface_error(doc, paths, iface, err);
            wit_unresolved(doc, doc.uses[edge].source, iface.package_name, "interface reference", err);
            return;
        }
    }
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
    wit_check_comments(src, files, paths, err);
    if err.len > 0 { return false, err; }
    doc.src.append(src);
    var pos: i64 = 0;

    while true {
        if !wit_skip_gates(src, pos, err) { return false, err; }
        if pos >= src.len { break; }
        while file < files.len && files[file].start <= pos {
            path = files[file].path;
            doc.package_name = files[file].package_name;
            doc.has_package = doc.package_name.len != 0;
            file += 1;
        }
        let base = if file > 0 { files[file-1].start } else { 0 };
        let kw = wit_read_ident(src, pos);
        let kws = src[kw.start..kw.start + kw.len];
        if kws == "package" {
            doc.has_package = true;
            doc.package_name = wit_package(src, pos);
            let name = wit_str(doc, doc.package_name);
            let at = split_at(name, '@');
            if at < name.len && parse_semver(name[at+1..]).major.len == 0 {
                if file > 0 { format(err, "in '", paths[path.start..path.start+path.len], "': "); }
                if at+1 == name.len { err.append("expected semver version after '@'"); }
                else { format(err, "invalid semver version '", name[at+1..], "' after '@'"); }
                format(err, " at offset ", doc.package_name.start-base+at+1);
                return false, err;
            }
        } else if kws == "use" {
            let item = wit_target(src, pos);
            var local = item;
            let rename = wit_read_ident(src, pos);
            if rename.len > 0 {
                if wit_str(doc, rename) != "as" { err.append("invalid top-level alias"); return false, err; }
                local = wit_read_ident(src, pos);
            }
            if item.len == 0 || local.len == 0 || !wit_expect_char(src, pos, ';') { err.append("invalid top-level use"); return false, err; }
            doc.aliases.push(WitAlias { package_name: doc.package_name, original: item, local: local });
        } else if kws == "interface" {
            let iname = wit_read_ident(src, pos);
            if !wit_declare(doc, declarations, paths, path, iname, false, err) { return false, err; }
            let ctx = WitContext { file: paths[path.start..path.start+path.len], base: base, name: iname, world: false };
            if !wit_interface(doc, src, pos, iname, path, false, ctx, err) { return false, err; }
        } else if kws == "world" {
            let wname = wit_read_ident(src, pos);
            let ctx = WitContext { file: paths[path.start..path.start+path.len], base: base, name: wname, world: true };
            if !wit_declare(doc, declarations, paths, path, wname, true, err) { return false, err; }
            if !wit_expect_char(src, pos, '{') { err.append("expected '{' after world name"); return false, err; }
            let ustart = doc.world_uses.len;
            let includes_start = doc.includes.len;
            let imp_start = doc.world_items.len;
            var imp_cnt: i64 = 0;
            var exp_items: WitWorldItem[>..] = [];
            while true {
                if !wit_skip_gates(src, pos, err) { return false, err; }
                if pos >= src.len { err.append("unclosed world"); return false, err; }
                if src[pos] == '}' { pos += 1; break; }
                let ik = wit_read_ident(src, pos);
                let iks = src[ik.start..ik.start + ik.len];
                if iks == "include" {
                    let target = wit_target(src, pos);
                    if target.len == 0 { err.append("missing world name in include"); return false, err; }
                    let start = doc.renames.len;
                    if !wit_expect_char(src, pos, ';') {
                        let keyword = wit_read_ident(src, pos);
                        if wit_str(doc, keyword) != "with" || !wit_expect_char(src, pos, '{') {
                            err.append("expected ';' or 'with' after world include"); return false, err;
                        }
                        while !wit_expect_char(src, pos, '}') {
                            let original = wit_read_ident(src, pos);
                            let as_kw = wit_read_ident(src, pos);
                            let local = wit_read_ident(src, pos);
                            if original.len == 0 || wit_str(doc, as_kw) != "as" || local.len == 0 {
                                err.append("invalid include rename"); return false, err;
                            }
                            doc.renames.push(WitAlias { package_name: doc.package_name, original: original, local: local });
                            if !wit_expect_char(src, pos, ',') {
                                if !wit_expect_char(src, pos, '}') { err.append("unclosed include rename"); return false, err; }
                                break;
                            }
                        }
                        let _ = wit_expect_char(src, pos, ';');
                    }
                    doc.includes.push(WitInclude { target: target, start: start, count: doc.renames.len-start, .. });
                } else if iks == "use" {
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
                            if !wit_parse_func_sig(doc, src, pos, ctx, err, name, asynchronous) {
                                if err.len == 0 { err.append("invalid world function signature"); }
                                return false, err;
                            }
                        } else if src[kind.start..kind.start + kind.len] == "interface" {
                            item.iface = doc.interfaces.len;
                            if !wit_interface(doc, src, pos, name, path, true, ctx, err) { return false, err; }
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
                package_name: doc.package_name,
                source: path,
                includes_start: includes_start,
                includes_len: doc.includes.len-includes_start,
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
    wit_resolve_uses(doc, paths, err);
    if err.len > 0 { return false, err; }
    for idx in doc.worlds.len {
        let w = doc.worlds[idx];
        for i in w.imports_start..w.exports_start+w.exports_len {
            let item = doc.world_items[i];
            if item.func != -1 || item.iface != -1 { continue; }
            let id = wit_resolve_interface(doc, item.name, w.package_name);
            let target = wit_resolve_alias(doc, item.name, w.package_name);
            if id >= 0 {
                let link = wit_link_interface(doc, id, target);
                doc.world_items[i].iface = link;
            } else if !wit_external(doc, target) {
                wit_world_error(doc, paths, w, err);
                wit_unresolved(doc, item.name, w.package_name, "interface reference", err);
                return false, err;
            }
        }
        for i in w.uses_start..w.uses_start+w.uses_len {
            let item = doc.world_uses[i];
            let id = wit_resolve_interface(doc, item.source, w.package_name);
            if id < 0 && !wit_external(doc, wit_resolve_alias(doc, item.source, w.package_name)) {
                wit_world_error(doc, paths, w, err);
                wit_unresolved(doc, item.source, w.package_name, "interface reference", err);
                return false, err;
            }
            var message: u8[>..] = [];
            let definition = wit_definition(doc, item, id, message);
            if definition < 0 {
                wit_world_error(doc, paths, w, err);
                err.append(message);
                return false, err;
            }
            doc.world_uses[i].definition = definition;
        }
    }
    wit_expand_includes(doc, paths, err);
    if err.len == 0 { wit_check_payloads(doc, paths, files, err); }
    if err.len > 0 { return false, err; }
    return true, err;
}

fn wit_target(src: const u8[:], pos: i64&) -> WitSpan {
    wit_skip_ws(src, pos);
    let st = pos;
    while pos < src.len {
        let c = src[pos];
        if !is_wit_ident(c) && c != ':' && c != '/' && c != '@' && c != '.' && c != '+' { break; }
        pos += 1;
    }
    return WitSpan { start: st, len: pos-st };
}

fn wit_world_id(doc: const WitDoc&, target: WitSpan, pkg: WitSpan) -> i64 {
    let name = wit_str(doc, wit_resolve_alias(doc, target, pkg));
    var best: u8[>..] = [];
    var selected: i64 = -1;
    for i in doc.worlds.len {
        let w = doc.worlds[i];
        if wit_str(doc, pkg) == wit_str(doc, w.package_name) && wit_str(doc, w.name) == name { return i; }
        var link: u8[>..] = [];
        wit_interface_id(doc, WitInterface { package_name: w.package_name, name: w.name, .. }, link);
        if name == link { return i; }
        if wit_candidate(name, link, best) { best.clear(); best.append(link); selected = i; }
    }
    return selected;
}

fn wit_world_error(doc: const WitDoc&, paths: const u8[:], w: WitWorld, err: u8[>..]&) {
    format(err, "in '", paths[w.source.start..w.source.start+w.source.len], "' (world '", wit_str(doc, w.name), "'): ");
}

fn wit_include_items(doc: WitDoc&, path_bytes: const u8[:], w: WitWorld, inc: WitInclude,
    exports: bool, dest: i64, err: u8[>..]&) {
    let base = doc.worlds[inc.world];
    let start = if exports { base.exports_start } else { base.imports_start };
    let count = if exports { base.exports_len } else { base.imports_len };
    let first = doc.world_items.len;
    for i in start..start+count {
        var item = doc.world_items[i];
        var renamed = false;
        for j in inc.start..inc.start+inc.count {
            let rename = doc.renames[j];
            if wit_str(doc, item.name) != wit_str(doc, rename.original) { continue; }
            renamed = true;
            item.name = rename.local;
            if item.func >= 0 {
                var function = doc.funcs[item.func];
                function.name = item.name;
                item.func = doc.funcs.len;
                doc.funcs.push(function);
            }
            break;
        }
        var shared = false;
        for j in dest..doc.world_items.len {
            if wit_str(doc, item.name) != wit_str(doc, doc.world_items[j].name) { continue; }
            if j < first && !exports && !renamed && item.iface >= 0 && item.iface == doc.world_items[j].iface {
                shared = true;
                break;
            }
            wit_world_error(doc, path_bytes, w, err);
            let kind = if exports { "export" } else { "import" };
            if j < first {
                format(err, "conflicting ", kind, " '", wit_str(doc, item.name), "' when including world '", wit_str(doc, inc.target), "'");
            } else {
                format(err, "conflicting ", kind, " destination '", wit_str(doc, item.name), "' in 'include ", wit_str(doc, inc.target), " with'");
            }
            return;
        }
        if !shared { doc.world_items.push(item); }
    }
}

fn wit_include_types(doc: WitDoc&, paths: const u8[:], w: WitWorld, inc: WitInclude, dest: i64, err: u8[>..]&) {
    let base = doc.worlds[inc.world];
    let first = doc.world_uses.len;
    for i in base.uses_start..base.uses_start+base.uses_len {
        var item = doc.world_uses[i];
        var renamed = false;
        for j in inc.start..inc.start+inc.count {
            let rename = doc.renames[j];
            if wit_str(doc, item.local) != wit_str(doc, rename.original) { continue; }
            item.local = rename.local;
            renamed = true;
            break;
        }
        var shared = false;
        for j in dest..doc.world_uses.len {
            let existing = doc.world_uses[j];
            if wit_str(doc, item.local) != wit_str(doc, existing.local) { continue; }
            if j < first && !renamed && item.definition == existing.definition {
                shared = true;
                break;
            }
            wit_world_error(doc, paths, w, err);
            if j < first {
                format(err, "conflicting type '", wit_str(doc, item.local), "' when including world '", wit_str(doc, inc.target), "'");
            } else {
                format(err, "conflicting type destination '", wit_str(doc, item.local), "' in 'include ", wit_str(doc, inc.target), " with'");
            }
            return;
        }
        if !shared { doc.world_uses.push(item); }
    }
}

fn wit_expand_world(doc: WitDoc&, paths: const u8[:], id: i64, err: u8[>..]&) {
    var w = doc.worlds[id];
    for i in w.includes_start..w.includes_start+w.includes_len {
        let inc = doc.includes[i];
        let base = doc.worlds[inc.world];
        for j in inc.start..inc.start+inc.count {
            let key = wit_str(doc, doc.renames[j].original);
            for k in inc.start..j {
                if wit_str(doc, doc.renames[k].original) == key {
                    wit_world_error(doc, paths, w, err);
                    format(err, "duplicate rename entry '", key, "' in 'include ", wit_str(doc, inc.target), " with { ... }'");
                    return;
                }
            }
            var found = false;
            for k in base.imports_start..base.exports_start+base.exports_len {
                if wit_str(doc, doc.world_items[k].name) == key { found = true; break; }
            }
            for k in base.uses_start..base.uses_start+base.uses_len {
                if wit_str(doc, doc.world_uses[k].local) == key { found = true; break; }
            }
            if !found {
                wit_world_error(doc, paths, w, err);
                format(err, "world '", wit_str(doc, inc.target), "' does not declare '", key, "' referenced in 'include ... with'");
                return;
            }
        }
    }
    let uses_start = doc.world_uses.len;
    for i in w.uses_start..w.uses_start+w.uses_len {
        let item = doc.world_uses[i];
        doc.world_uses.push(item);
    }
    for i in w.includes_start..w.includes_start+w.includes_len {
        let inc = doc.includes[i];
        wit_include_types(doc, paths, w, inc, uses_start, err);
        if err.len > 0 { return; }
    }
    w.uses_start = uses_start;
    w.uses_len = doc.world_uses.len-uses_start;
    for side in 2 {
        let dest = doc.world_items.len;
        let start = if side == 0 { w.imports_start } else { w.exports_start };
        let count = if side == 0 { w.imports_len } else { w.exports_len };
        for i in start..start+count {
            let item = doc.world_items[i];
            doc.world_items.push(item);
        }
        for i in w.includes_start..w.includes_start+w.includes_len {
            let inc = doc.includes[i];
            wit_include_items(doc, paths, w, inc, side == 1, dest, err);
            if err.len > 0 { return; }
        }
        if side == 0 { w.imports_start = dest; w.imports_len = doc.world_items.len-dest; }
        else { w.exports_start = dest; w.exports_len = doc.world_items.len-dest; }
    }
    doc.worlds[id] = w;
}

// Resolve after all files have been read. Only copy from fully expanded
// worlds. A pass without progress indicates an absent world or a cycle.
fn wit_expand_includes(doc: WitDoc&, paths: const u8[:], err: u8[>..]&) {
    if doc.includes.len == 0 { return; }
    var done: bool[>..] = [];
    done.resize(doc.worlds.len, false);
    for id in doc.worlds.len {
        let w = doc.worlds[id];
        done[id] = w.includes_len == 0;
        for i in w.includes_start..w.includes_start+w.includes_len {
            let base = wit_world_id(doc, doc.includes[i].target, w.package_name);
            doc.includes[i].world = base;
        }
    }
    while true {
        var progress = false;
        var pending: i64 = -1;
        var edge: i64 = -1;
        for id in doc.worlds.len {
            if done[id] { continue; }
            let w = doc.worlds[id];
            var ready = true;
            for i in w.includes_start..w.includes_start+w.includes_len {
                let base = doc.includes[i].world;
                if base < 0 || !done[base] {
                    if pending < 0 { pending = id; edge = i; }
                    ready = false;
                    break;
                }
            }
            if !ready { continue; }
            wit_expand_world(doc, paths, id, err);
            if err.len > 0 { return; }
            done[id] = true;
            progress = true;
        }
        if pending < 0 { return; }
        if !progress {
            wit_world_error(doc, paths, doc.worlds[pending], err);
            wit_unresolved(doc, doc.includes[edge].target, doc.worlds[pending].package_name, "world include", err);
            return;
        }
    }
}

fn wit_resolve_type(doc: const WitDoc&, scope: i64, ty: const u8[:]) -> i64 {
    if scope >= 0 {
        let iface = doc.interfaces[scope];
        for i in iface.types_start..iface.types_start+iface.types_len {
            if wit_str(doc, doc.typedefs[i].name) == ty { return i; }
        }
        for i in iface.uses_start..iface.uses_start+iface.uses_len {
            if wit_str(doc, doc.uses[i].local) == ty { return doc.uses[i].definition; }
        }
    } else {
        let w = doc.worlds[-1-scope];
        for i in w.uses_start..w.uses_start+w.uses_len {
            let item = doc.world_uses[i];
            if wit_str(doc, item.local) == ty {
                return item.definition;
            }
        }
    }
    return -1;
}

fn wit_definition_scope(doc: const WitDoc&, id: i64) -> i64 {
    for i in doc.interfaces.len {
        let iface = doc.interfaces[i];
        if id >= iface.types_start && id < iface.types_start+iface.types_len { return i; }
    }
    return -1;
}

// Follow type references in the defining interface, including aliases and
// imported records. Visit each declaration at most once per payload.
struct WitTypeUse {
    scope: i64,
    expr: WitSpan,
}

fn wit_contains_borrow(doc: const WitDoc&, scope: i64, payload: WitSpan) -> bool {
    var work: WitTypeUse[>..] = [];
    var visited: bool[>..] = [];
    visited.resize(doc.typedefs.len, false);
    work.push(WitTypeUse { scope: scope, expr: payload });
    var cursor: i64 = 0;
    while cursor < work.len {
        let item = work[cursor];
        cursor += 1;
        let src = wit_str(doc, item.expr);
        var pos: i64 = 0;
        while pos < src.len {
            let name = wit_read_ident(src, pos);
            if name.len == 0 { pos += 1; continue; }
            let token = src[name.start..name.start+name.len];
            if wit_expect_char(src, pos, '<') {
                if token == "borrow" { return true; }
                continue;
            }
            let id = wit_resolve_type(doc, item.scope, token);
            if id < 0 || visited[id] { continue; }
            visited[id] = true;
            let def = doc.typedefs[id];
            let owner = wit_definition_scope(doc, id);
            for j in def.fields_start..def.fields_start+def.fields_len {
                work.push(WitTypeUse { scope: owner, expr: doc.params[j].ty });
            }
        }
    }
    return false;
}

// Validate inner payloads first, at the byte offset of the type constructor.
fn wit_check_expr(doc: const WitDoc&, scope: i64, expr: WitSpan, paths: const u8[:],
    files: const WitSource[:], err: u8[>..]&) {
    if expr.len == 0 || err.len > 0 { return; }
    let src = wit_str(doc, expr);
    var pos: i64 = 0;
    var depth: i64 = 0;
    var payloads: WitSpan[>..] = [];
    var levels: i64[>..] = [];
    while pos < src.len {
        wit_skip_ws(src, pos);
        if pos >= src.len { break; }
        if src[pos] == '>' {
            if levels.len > 0 && levels[levels.len-1] == depth {
                let name = payloads[payloads.len-1];
                var start = name.start+name.len;
                let _ = wit_expect_char(src, start, '<');
                let inner = WitSpan { start: expr.start+start, len: pos-start };
                if wit_contains_borrow(doc, scope, inner) {
                    if scope >= 0 { wit_interface_error(doc, paths, doc.interfaces[scope], err); }
                    else { wit_world_error(doc, paths, doc.worlds[-1-scope], err); }
                    var base: i64 = 0;
                    for file in files { if file.start <= expr.start { base = file.start; } }
                    format(err, src[name.start..name.start+name.len], " payload type cannot transitively contain a borrow handle at offset ", expr.start+name.start-base);
                    return;
                }
                levels.resize(levels.len-1, 0);
                payloads.resize(payloads.len-1, WitSpan {});
            }
            depth -= 1;
            pos += 1;
            continue;
        }
        let name = wit_read_ident(src, pos);
        if name.len == 0 { pos += 1; continue; }
        if !wit_expect_char(src, pos, '<') { continue; }
        depth += 1;
        let token = src[name.start..name.start+name.len];
        if token == "future" || token == "stream" { levels.push(depth); payloads.push(name); }
    }
}

fn wit_check_payloads(doc: const WitDoc&, paths: const u8[:], files: const WitSource[:], err: u8[>..]&) {
    for id in doc.typedefs.len {
        let def = doc.typedefs[id];
        let scope = wit_definition_scope(doc, id);
        for j in def.fields_start..def.fields_start+def.fields_len {
            wit_check_expr(doc, scope, doc.params[j].ty, paths, files, err);
        }
    }
    for f in doc.funcs {
        for j in f.params_start..f.params_start+f.params_len {
            wit_check_expr(doc, f.scope, doc.params[j].ty, paths, files, err);
        }
        if f.has_result { wit_check_expr(doc, f.scope, f.result_ty, paths, files, err); }
    }
}

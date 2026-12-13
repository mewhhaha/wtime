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

struct WitInterface {
    name: WitSpan = WitSpan {},
    funcs_start: i64 = 0,
    funcs_len: i64 = 0,
    types_start: i64 = 0,
    types_len: i64 = 0,
}

struct WitWorldItem {
    name: WitSpan = WitSpan {},
    func: i64 = -1,
}

struct WitWorld {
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
    return WitSpan { start: st, len: pos - st };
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

fn wit_parse_func_sig(doc: WitDoc&, src: const u8[:], pos: i64&, name: WitSpan, asynchronous: bool = false) -> bool {
    if !wit_expect_char(src, pos, '(') { return false; }
    let pstart = doc.params.len;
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
    doc.funcs.push(WitFunc { name: name, asynchronous: asynchronous, params_start: pstart, params_len: plen, has_result: has_res, result_ty: res_ty });
    return true;
}

fn wit_parse(src: const u8[:], doc: WitDoc&) -> bool, u8[>..] {
    var err: u8[>..] = [];
    doc.src.append(src);
    var pos: i64 = 0;

    while true {
        wit_skip_ws(src, pos);
        if pos >= src.len { break; }
        let kw = wit_read_ident(src, pos);
        let kws = src[kw.start..kw.start + kw.len];
        if kws == "package" {
            wit_skip_ws(src, pos);
            let st = pos;
            while pos < src.len && src[pos] != ';' && src[pos] != '\n' { pos += 1; }
            doc.has_package = true;
            doc.package_name = WitSpan { start: st, len: pos - st };
            let _ = wit_expect_char(src, pos, ';');
        } else if kws == "interface" {
            let iname = wit_read_ident(src, pos);
            if !wit_expect_char(src, pos, '{') { err.append("expected '{' after interface name"); return false, err; }
            let fstart = doc.funcs.len;
            let tstart = doc.typedefs.len;
            while true {
                wit_skip_ws(src, pos);
                if pos >= src.len { err.append("unclosed interface"); return false, err; }
                if src[pos] == '}' { pos += 1; break; }
                let item_kw = wit_read_ident(src, pos);
                let ik = src[item_kw.start..item_kw.start + item_kw.len];
                if ik == "record" || ik == "variant" || ik == "enum" || ik == "flags" {
                    let tname = wit_read_ident(src, pos);
                    if !wit_expect_char(src, pos, '{') { err.append("expected '{' in type definition"); return false, err; }
                    let fld_start = doc.params.len;
                    while true {
                        wit_skip_ws(src, pos);
                        if pos >= src.len { err.append("unclosed type definition"); return false, err; }
                        if src[pos] == '}' { pos += 1; break; }
                        let fname = wit_read_ident(src, pos);
                        if fname.len == 0 { err.append("expected field name"); return false, err; }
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
                    while pos < src.len && src[pos] != ';' { pos += 1; }
                    let _ = wit_expect_char(src, pos, ';');
                } else {
                    // func declaration: `name: func(...) -> ...;`
                    if !wit_expect_char(src, pos, ':') { err.append("expected ':' in interface item"); return false, err; }
                    var fk = wit_read_ident(src, pos);
                    let asynchronous = src[fk.start..fk.start + fk.len] == "async";
                    if asynchronous { fk = wit_read_ident(src, pos); }
                    let fks = src[fk.start..fk.start + fk.len];
                    if fks == "func" {
                        if !wit_parse_func_sig(doc, src, pos, item_kw, asynchronous) { err.append("invalid func signature"); return false, err; }
                    } else {
                        while pos < src.len && src[pos] != ';' { pos += 1; }
                        let _ = wit_expect_char(src, pos, ';');
                    }
                }
            }
            doc.interfaces.push(WitInterface {
                name: iname,
                funcs_start: fstart,
                funcs_len: doc.funcs.len - fstart,
                types_start: tstart,
                types_len: doc.typedefs.len - tstart,
            });
        } else if kws == "world" {
            let wname = wit_read_ident(src, pos);
            if !wit_expect_char(src, pos, '{') { err.append("expected '{' after world name"); return false, err; }
            let imp_start = doc.world_items.len;
            var imp_cnt: i64 = 0;
            var exp_items: WitWorldItem[>..] = [];
            while true {
                wit_skip_ws(src, pos);
                if pos >= src.len { err.append("unclosed world"); return false, err; }
                if src[pos] == '}' { pos += 1; break; }
                let ik = wit_read_ident(src, pos);
                let iks = src[ik.start..ik.start + ik.len];
                if iks == "import" || iks == "export" {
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
    return true, err;
}

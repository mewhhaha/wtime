namespace wbind;

import std;

enum IdentCase { Snake, Camel, Flag }

fn keyword(s: const u8[:]) -> bool {
    let words = "as async await break const continue crate dyn else enum extern false fn for gen if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while abstract become box do final macro override priv try typeof unsized virtual yield ";
    var start: i64 = 0;
    for i in words.len {
        if words[i] != ' ' { continue; }
        if words[start..i] == s { return true; }
        start = i + 1;
    }
    return false;
}

fn rust_ident(out: u8[>..]&, s: const u8[:], style: IdentCase = IdentCase.Snake) {
    var name: u8[>..] = [];
    var separated = true;
    for b in s {
        let digit = b >= '0' && b <= '9';
        let lower = b >= 'a' && b <= 'z';
        let upper = b >= 'A' && b <= 'Z';
        if !digit && !lower && !upper { separated = true; continue; }
        if name.len == 0 && digit { name.push('_'); }
        else if separated && name.len > 0 && style != IdentCase.Camel { name.push('_'); }
        let cap = style == IdentCase.Flag || (style == IdentCase.Camel && separated);
        name.push(if cap && lower { b - 32 } else { if !cap && upper { b + 32 } else { b } });
        separated = false;
    }
    if name.len == 0 { out.append(if style == IdentCase.Flag { "FLAG" } else { "_" }); return; }
    if name == "self" || name == "Self" || name == "super" || name == "crate" || name == "SELF" { name.push('_'); }
    else if keyword(name) { out.append("r#"); }
    out.append(name);
}

fn module_ident(out: u8[>..]&, path: const u8[:]) {
    var start: i64 = 0;
    var end = path.len;
    for i in path.len {
        if path[i] == '@' { end = i; break; }
        if path[i] == '/' { start = i + 1; }
    }
    rust_ident(out, path[start..end]);
}

fn method_ident(out: u8[>..]&, name: const u8[:]) {
    if name.len >= 13 && name[..13] == "[constructor]" {
        var ctor: u8[>..] = [];
        format(ctor, name[13..], "-new");
        rust_ident(out, ctor);
    } else if name.len >= 8 && (name[..8] == "[method]" || name[..8] == "[static]") {
        rust_ident(out, name[8..]);
    } else { rust_ident(out, name); }
}

fn plain(name: const u8[:]) -> const u8[:] {
    if name.len >= 2 && name[..2] == "r#" { return name[2..]; }
    return name;
}

root struct Names {
    data: u8[>..] = [],
    ends: i64[>..] = [],
}

fn at_name(names: const Names&, i: i64) -> const u8[:] {
    let start = if i == 0 { 0 } else { names.ends[i - 1] };
    return names.data[start..names.ends[i]];
}

fn unique(names: Names&, base: const u8[:]) -> i64 {
    var candidate: u8[>..] = [];
    candidate.append(base);
    var suffix: i64 = 2;
    while true {
        var used = false;
        for i in names.ends.len {
            if at_name(names, i) == candidate { used = true; break; }
        }
        if !used { break; }
        candidate.clear();
        format(candidate, plain(base), "_", suffix);
        suffix += 1;
    }
    names.data.append(candidate);
    names.ends.push(names.data.len);
    return names.ends.len - 1;
}

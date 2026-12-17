namespace wconf;

import std;
import decode.reader;

enum SNodeKind {
    List,
    Atom,
    Str,
}

struct SNode {
    kind: SNodeKind = SNodeKind.Atom,
    text_start: i64 = 0,
    text_len: i64 = 0,
    first_child: i64 = -1,
    next_sibling: i64 = -1,
    line: i64 = 1,
    source_offset: i64 = 0,
    close_offset: i64 = -1,
    debug_name: i64 = -1,
}

root struct SExprDoc {
    legacy_segments: bool = false,
    skipped_annotation: bool = false,
    nodes: SNode[>..] = [],
    text: u8[>..] = [],
    roots: i64[>..] = [],
}

fn snode_text(doc: const SExprDoc&, idx: i64) -> const u8[:] {
    let n = doc.nodes[idx];
    doc.text[n.text_start..n.text_start + n.text_len]
}

fn snode_is_atom(doc: const SExprDoc&, idx: i64, name: const u8[:]) -> bool {
    doc.nodes[idx].kind == SNodeKind.Atom && snode_text(doc, idx) == name
}

fn snode_child_count(doc: const SExprDoc&, list_idx: i64) -> i64 {
    var cnt: i64 = 0;
    var cur = doc.nodes[list_idx].first_child;
    while cur >= 0 {
        cnt += 1;
        cur = doc.nodes[cur].next_sibling;
    }
    return cnt;
}

fn snode_child(doc: const SExprDoc&, list_idx: i64, n: i64) -> i64 {
    var cur = doc.nodes[list_idx].first_child;
    var i: i64 = 0;
    while cur >= 0 {
        if i == n { return cur; }
        i += 1;
        cur = doc.nodes[cur].next_sibling;
    }
    return -1;
}

fn snode_head_atom(doc: const SExprDoc&, idx: i64, name: const u8[:]) -> bool {
    if doc.nodes[idx].kind != SNodeKind.List { return false; }
    let c0 = doc.nodes[idx].first_child;
    if c0 < 0 { return false; }
    return snode_is_atom(doc, c0, name);
}

fn hex_nibble(b: u8) -> i64 {
    if b >= '0' && b <= '9' { return (b - '0') as i64; }
    if b >= 'a' && b <= 'f' { return 10 + ((b - 'a') as i64); }
    if b >= 'A' && b <= 'F' { return 10 + ((b - 'A') as i64); }
    return -1;
}

// Render a source diagnostic using one-based Unicode scalar columns.
fn text_error(src: const u8[:], offset: i64, reason: const u8[:], err: u8[>..]&) -> bool {
    err.append(reason);
    if offset < 0 || offset > src.len { return false; }
    var line: i64 = 1;
    var start: i64 = 0;
    var column: i64 = 1;
    for i in offset {
        if src[i] == '\n' { line += 1; start = i+1; column = 1; }
        else if (src[i]&0xc0) != 0x80 { column += 1; }
    }
    var end = offset;
    while end < src.len && src[end] != '\n' { end += 1; }
    if end > start && src[end-1] == '\r' { end -= 1; }
    format(err,"\n     --> <anon>:",line,":",column,"\n      |\n");
    if line < 10000 { err.push(' '); }
    if line < 1000 { err.push(' '); }
    if line < 100 { err.push(' '); }
    if line < 10 { err.push(' '); }
    format(err,line," | ",src[start..end],"\n      | ");
    for i in 1..column { err.push(' '); }
    err.push('^');
    return false;
}

fn token_offset(doc: const SExprDoc&, parent: i64, child: i64) -> i64 {
    return if child < 0 { doc.nodes[parent].close_offset } else { doc.nodes[child].source_offset };
}

fn annotation_is(src: const u8[:], name: const u8[:]) -> bool {
    if src.len <= name.len || src[..name.len] != name { return false; }
    let next = src[name.len];
    return next == ' ' || next == '\t' || next == '\r' || next == '\n' || next == '(' || next == ')';
}

fn sexpr_parse(src: const u8[:], doc: SExprDoc&) -> bool, u8[>..] {
    var err: u8[>..] = [];
    if !wdec::is_valid_utf8(src) { err.append("malformed UTF-8"); return false, err; }
    var annotation_depth: i64 = 0;
    var pos: i64 = 0;
    var line: i64 = 1;
    var open_lists: i64[>..<] = [];
    var last_child: i64[>..<] = [];

    while pos < src.len {
        let b = src[pos];
        if b == ' ' || b == '\t' || b == '\r' {
            pos += 1;
            continue;
        }
        if b == '\n' {
            line += 1;
            pos += 1;
            continue;
        }
        // Line comment ;;
        if b == ';' && pos + 1 < src.len && src[pos + 1] == ';' {
            pos += 2;
            while pos < src.len && src[pos] != '\n' && src[pos] != '\r' { pos += 1; }
            continue;
        }
        // Block comment (; ... ;) with nesting
        if b == '(' && pos + 1 < src.len && src[pos + 1] == ';' {
            pos += 2;
            var depth: i64 = 1;
            while pos < src.len && depth > 0 {
                if src[pos] == '\n' { line += 1; pos += 1; }
                else if src[pos] == '(' && pos + 1 < src.len && src[pos + 1] == ';' { depth += 1; pos += 2; }
                else if src[pos] == ';' && pos + 1 < src.len && src[pos + 1] == ')' { depth -= 1; pos += 2; }
                else { pos += 1; }
            }
            if depth != 0 {
                format(err, "unterminated block comment at line ", line);
                return false, err;
            }
            continue;
        }
        // Skip unknown annotations as balanced token streams. Keep custom
        // fields in order and attach names outside the positional children.
        let annot_start = b == '(' && pos + 1 < src.len && src[pos + 1] == '@';
        let name_attr = annot_start && open_lists.len > 0 && annotation_is(src[pos..],"(@name");
        let custom = annot_start && annotation_is(src[pos..],"(@custom");
        let hint = annot_start && annotation_is(src[pos..],"(@metadata.code.branch_hint");
        let annotation = annot_start && !name_attr && !custom && !hint;
        if annotation_depth > 0 && (b == '(' || b == ')') {
            annotation_depth += if b == '(' { 1 } else { -1 };
            pos += 1;
            continue;
        }
        if annotation {
            doc.skipped_annotation = true;
            annotation_depth = 1;
            pos += 1;
        }
        if b == '(' && !annotation {
            let nid = doc.nodes.len;
            doc.nodes.push(SNode { kind: SNodeKind.List, line: line, source_offset: pos, .. });
            if name_attr {
                var owner = open_lists[open_lists.len-1];
                // A flat label annotation belongs to the instruction,
                // even though it has no enclosing list of its own.
                var head = last_child[last_child.len-1];
                if head >= 0 && starts_with(snode_text(doc,head),"$") { head -= 1; }
                if head >= 0 && (snode_is_atom(doc,head,"block") || snode_is_atom(doc,head,"loop")
                    || snode_is_atom(doc,head,"if") || snode_is_atom(doc,head,"try_table")) { owner = head; }
                if doc.nodes[owner].debug_name >= 0 { let _ = text_error(src,pos+1,"expected valid module field",err); return false, err; }
                doc.nodes[owner].debug_name = nid;
            } else if open_lists.len == 0 {
                doc.roots.push(nid);
            } else {
                let top = open_lists.len - 1;
                let prev = last_child[top];
                if prev < 0 { doc.nodes[open_lists[top]].first_child = nid; }
                else { doc.nodes[prev].next_sibling = nid; }
                last_child[top] = nid;
            }
            open_lists.push(nid);
            last_child.push(-1);
            pos += 1;
            continue;
        }
        if b == ')' {
            if open_lists.len == 0 {
                let _ = text_error(src,pos,if doc.roots.len > 0 { "extra tokens remaining after parse" } else { "expected `(`" },err);
                return false, err;
            }
            let closing = open_lists[open_lists.len-1];
            doc.nodes[closing].close_offset = pos;
            if snode_head_atom(doc,closing,"@name") {
                let value = snode_child(doc,closing,1);
                if value < 0 || doc.nodes[value].kind != SNodeKind.Str {
                    let _ = text_error(src,token_offset(doc,closing,value),"expected a string",err); return false, err;
                }
                let extra = doc.nodes[value].next_sibling;
                if !wdec::is_valid_utf8(snode_text(doc,value)) {
                    let _ = text_error(src,token_offset(doc,closing,extra),"malformed UTF-8 encoding",err); return false, err;
                }
                if extra >= 0 {
                    let _ = text_error(src,doc.nodes[extra].source_offset,"expected `)`",err); return false, err;
                }
            }
            let _ = open_lists.pop();
            let _ = last_child.pop();
            pos += 1;
            continue;
        }
        let quoted_id = (b == '$' || annotation) && pos + 1 < src.len && src[pos + 1] == '"';
        if b == '"' || quoted_id {
            let token_start = pos;
            let tstart = doc.text.len;
            if quoted_id { doc.text.push(src[pos]); pos += 1; }
            pos += 1;
            var closed = false;
            while pos < src.len {
                let c = src[pos];
                if c == '"' {
                    pos += 1;
                    closed = true;
                    break;
                }
                if c == '\\' && pos + 1 < src.len {
                    let nx = src[pos + 1];
                    if nx == 'n' { doc.text.push('\n'); pos += 2; }
                    else if nx == 't' { doc.text.push('\t'); pos += 2; }
                    else if nx == 'r' { doc.text.push('\r'); pos += 2; }
                    else if nx == '"' { doc.text.push('"'); pos += 2; }
                    else if nx == '\'' { doc.text.push('\''); pos += 2; }
                    else if nx == '\\' { doc.text.push('\\'); pos += 2; }
                    else if pos + 2 < src.len && hex_nibble(nx) >= 0 && hex_nibble(src[pos + 2]) >= 0 {
                        let byte = ((hex_nibble(nx) << 4) | hex_nibble(src[pos + 2])) as! u8;
                        doc.text.push(byte);
                        pos += 3;
                    } else {
                        if nx != 'u' || pos + 2 >= src.len || src[pos + 2] != '{' {
                            var reason: u8[>..] = [];
                            reason.append("invalid string escape '");
                            var end = pos+2;
                            while end < src.len && (src[end]&0xc0) == 0x80 { end += 1; }
                            reason.append(src[pos+1..end]);
                            reason.push(0x27);
                            let _ = text_error(src,pos+1,reason,err);
                            return false,err;
                        }
                        pos += 3;
                        var cp: i64 = 0;
                        var digit = false;
                        while pos < src.len && src[pos] != '}' {
                            let h = hex_nibble(src[pos]);
                            if h >= 0 {
                                cp = cp * 16 + h;
                                if cp > 0x10ffff { err.append("invalid Unicode scalar"); return false, err; }
                                digit = true;
                            } else if digit && src[pos] == '_' { digit = false; }
                            else { err.append("invalid Unicode escape"); return false, err; }
                            pos += 1;
                        }
                        if !digit || pos >= src.len || (cp >= 0xd800 && cp <= 0xdfff) {
                            err.append("invalid Unicode scalar"); return false, err;
                        }
                        pos += 1;
                        push_utf8(doc.text, cp);
                    }
                } else {
                    if c < 0x20 || c == 0x7f { err.append("control character in string"); return false, err; }
                    doc.text.push(c);
                    pos += 1;
                }
            }
            if !closed {
                let _ = text_error(src,src.len,"unexpected end-of-file",err);
                return false, err;
            }
            if quoted_id && (doc.text.len == tstart + 1 || !wdec::is_valid_utf8(doc.text[tstart..])) {
                err.append("invalid quoted identifier"); return false, err;
            }
            if annotation_depth > 0 { doc.text.resize(tstart, 0); continue; }
            if pos < src.len {
                let c = src[pos];
                if c != '(' && c != ')' && c != ' ' && c != '\n' && c != '\t' && c != '\r' && c != ';' {
                    err.append("missing token separator"); return false, err;
                }
            }
            let nid = doc.nodes.len;
            doc.nodes.push(SNode { kind: if quoted_id { SNodeKind.Atom } else { SNodeKind.Str }, text_start: tstart, text_len: doc.text.len - tstart, line: line, source_offset: token_start, close_offset: pos, .. });
            if open_lists.len == 0 {
                doc.roots.push(nid);
            } else {
                let top = open_lists.len - 1;
                let prev = last_child[top];
                if prev < 0 { doc.nodes[open_lists[top]].first_child = nid; }
                else { doc.nodes[prev].next_sibling = nid; }
                last_child[top] = nid;
            }
            continue;
        }
        // A single semicolon is punctuation in annotation payloads. Always
        // consume it, even when it does not begin a comment.
        if b == ';' {
            if annotation_depth == 0 { err.append("unexpected semicolon"); return false, err; }
            pos += 1; continue;
        }
        // Atom
        let atom_start = pos;
        let tstart = doc.text.len;
        while pos < src.len {
            let c = src[pos];
            if c == ' ' || c == '\t' || c == '\r' || c == '\n' || c == '(' || c == ')' || c == '"' || c == ';' {
                break;
            }
            if c < 0x21 || c >= 0x7f { err.append("illegal character"); return false, err; }
            doc.text.push(c);
            pos += 1;
        }
        if (annotation || (annotation_depth == 0 && b == '$')) && doc.text.len == tstart + 1 {
            err.append("empty identifier"); return false, err;
        }
        if annotation_depth > 0 { doc.text.resize(tstart, 0); continue; }
        if (pos < src.len && src[pos] == '"') || (b == '@' && (atom_start == 0 || src[atom_start - 1] != '(')) {
            err.append("unexpected token"); return false, err;
        }
        let nid = doc.nodes.len;
        doc.nodes.push(SNode { kind: SNodeKind.Atom, text_start: tstart, text_len: doc.text.len - tstart, line: line, source_offset: atom_start, .. });
        if open_lists.len == 0 {
            doc.roots.push(nid);
        } else {
            let top = open_lists.len - 1;
            let prev = last_child[top];
            if prev < 0 { doc.nodes[open_lists[top]].first_child = nid; }
            else { doc.nodes[prev].next_sibling = nid; }
            last_child[top] = nid;
        }
    }

    if open_lists.len != 0 || annotation_depth != 0 {
        let _ = text_error(src,src.len,"expected `)`",err);
        return false, err;
    }
    return true, err;
}

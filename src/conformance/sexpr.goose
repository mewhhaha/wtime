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
}

root struct SExprDoc {
    legacy_segments: bool = false,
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
            while pos < src.len && src[pos] != '\n' { pos += 1; }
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
        // Annotations may occur between any two tokens. Their payload is
        // balanced and lexed (including strings/comments), but has no AST.
        let annotation = b == '(' && pos + 1 < src.len && src[pos + 1] == '@';
        if annotation_depth > 0 && (b == '(' || b == ')') {
            annotation_depth += if b == '(' { 1 } else { -1 };
            pos += 1;
            continue;
        }
        if annotation {
            annotation_depth = 1;
            pos += 1;
        }
        if b == '(' && !annotation {
            let nid = doc.nodes.len;
            doc.nodes.push(SNode { kind: SNodeKind.List, line: line, .. });
            if open_lists.len == 0 {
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
                format(err, "unexpected ')' at line ", line);
                return false, err;
            }
            let _ = open_lists.pop();
            let _ = last_child.pop();
            pos += 1;
            continue;
        }
        let quoted_id = (b == '$' || annotation) && pos + 1 < src.len && src[pos + 1] == '"';
        if b == '"' || quoted_id {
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
                            format(err, "invalid string escape at line ", line); return false, err;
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
                format(err, "unterminated string literal at line ", line);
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
            doc.nodes.push(SNode { kind: if quoted_id { SNodeKind.Atom } else { SNodeKind.Str }, text_start: tstart, text_len: doc.text.len - tstart, line: line, .. });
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
        if (pos < src.len && src[pos] == '"') || b == '@' {
            err.append("unexpected token"); return false, err;
        }
        let nid = doc.nodes.len;
        doc.nodes.push(SNode { kind: SNodeKind.Atom, text_start: tstart, text_len: doc.text.len - tstart, line: line, source_offset: pos - (doc.text.len - tstart), .. });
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
        format(err, "unclosed '(' at end of file");
        return false, err;
    }
    return true, err;
}

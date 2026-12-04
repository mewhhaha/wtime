//! WIT-to-Rust identifier normalization, case conversion, and Rust 2024 keyword escaping.

/// Returns `true` if `ident` is a Rust keyword that cannot be escaped with `r#` (`self`, `Self`,
/// `super`, or `crate`).
pub fn is_non_raw_keyword(ident: &str) -> bool {
    matches!(ident, "self" | "Self" | "super" | "crate")
}

/// Returns `true` if `ident` is a Rust 2024 strict or reserved keyword that must be escaped as a
/// raw identifier (`r#<ident>`) or suffixed if non-raw.
pub fn is_rust_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

/// Escapes `raw` into a valid Rust 2024 identifier:
/// - Prefixes leading digits with `_`.
/// - Suffixes non-raw keywords (`self`, `Self`, `super`, `crate`) with `_`.
/// - Escapes all other Rust strict/reserved keywords with `r#`.
pub fn escape_rust_ident(raw: &str) -> String {
    if raw.is_empty() {
        return "_".to_owned();
    }
    let normalized = if raw.as_bytes()[0].is_ascii_digit() {
        format!("_{raw}")
    } else {
        raw.to_owned()
    };
    if is_non_raw_keyword(&normalized) {
        format!("{normalized}_")
    } else if is_rust_keyword(&normalized) {
        format!("r#{normalized}")
    } else {
        normalized
    }
}

/// Converts a WIT kebab-case identifier (such as `read-next` or `type`) into an escaped Rust
/// `snake_case` identifier (`read_next`, `r#type`, `self_`).
pub fn to_snake_ident(wit_name: &str) -> String {
    let mut out = String::with_capacity(wit_name.len());
    let mut prev_underscore = false;
    for ch in wit_name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    escape_rust_ident(&out)
}

/// Converts a WIT kebab-case identifier into an escaped Rust `UpperCamelCase` type/variant/world
/// identifier (`my-point` -> `MyPoint`, `self` -> `Self_`).
pub fn to_upper_camel_ident(wit_name: &str) -> String {
    let mut out = String::with_capacity(wit_name.len());
    let mut cap_next = true;
    for ch in wit_name.chars() {
        if ch.is_ascii_alphanumeric() {
            if cap_next {
                out.push(ch.to_ascii_uppercase());
                cap_next = false;
            } else {
                out.push(ch.to_ascii_lowercase());
            }
        } else {
            cap_next = true;
        }
    }
    escape_rust_ident(&out)
}

/// Converts a WIT flag name into a Rust `SCREAMING_SNAKE_CASE` constant name (`read-only` ->
/// `READ_ONLY`).
pub fn to_screaming_snake_ident(wit_name: &str) -> String {
    let mut out = String::with_capacity(wit_name.len());
    let mut prev_underscore = false;
    for ch in wit_name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        return "FLAG".to_owned();
    }
    if out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    if out == "SELF" {
        out.push('_');
    }
    out
}

/// Extracts the local interface name from an optionally package-qualified WIT path
/// (`wasi:io/streams@0.2.0` -> `streams`) and converts it to a valid Rust `snake_case` module
/// identifier.
pub fn to_module_ident(wit_path: &str) -> String {
    let without_ver = wit_path.split('@').next().unwrap_or(wit_path);
    let local = without_ver.rsplit('/').next().unwrap_or(without_ver);
    to_snake_ident(local)
}

/// Converts a WIT function export name (including resource `[constructor]res`, `[method]res.op`,
/// and `[static]res.op` names) into an escaped Rust `snake_case` method identifier.
pub fn wit_func_to_rust_method(wit_func_name: &str) -> String {
    if let Some(res) = wit_func_name.strip_prefix("[constructor]") {
        return to_snake_ident(&format!("{res}-new"));
    }
    if let Some(rest) = wit_func_name.strip_prefix("[method]") {
        return to_snake_ident(rest);
    }
    if let Some(rest) = wit_func_name.strip_prefix("[static]") {
        return to_snake_ident(rest);
    }
    to_snake_ident(wit_func_name)
}

/// Strips a leading `r#` raw-identifier prefix for composing compound identifier names (such as
/// `fn_<name>` or `<name>_async`).
pub fn strip_raw_prefix(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_rust_2024_keywords_and_non_raw_keywords() {
        assert_eq!(to_snake_ident("type"), "r#type");
        assert_eq!(to_snake_ident("match"), "r#match");
        assert_eq!(to_snake_ident("async"), "r#async");
        assert_eq!(to_snake_ident("gen"), "r#gen");
        assert_eq!(to_snake_ident("self"), "self_");
        assert_eq!(to_snake_ident("super"), "super_");
        assert_eq!(to_snake_ident("crate"), "crate_");
        assert_eq!(to_upper_camel_ident("self"), "Self_");
        assert_eq!(to_upper_camel_ident("http-response"), "HttpResponse");
        assert_eq!(to_screaming_snake_ident("read-write"), "READ_WRITE");
        assert_eq!(to_module_ident("wasi:io/streams@0.2.0"), "streams");
        assert_eq!(wit_func_to_rust_method("[constructor]pipe"), "pipe_new");
        assert_eq!(
            wit_func_to_rust_method("[method]pipe.read-next"),
            "pipe_read_next"
        );
        assert_eq!(wit_func_to_rust_method("[static]pipe.open"), "pipe_open");
    }
}

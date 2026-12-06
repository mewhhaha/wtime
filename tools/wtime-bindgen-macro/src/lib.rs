#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Zero-dependency procedural macro crate exposing [`bindgen!`] to generate strongly-typed
//! `wtime-component-host` Rust bindings directly from inline WIT or `.wit` files on disk.
//!
//! Uses only Rust's built-in `proc_macro` crate and [`wtime_bindgen::generate_bindings`] with
//! zero external dependencies (no `syn`, `quote`, or `proc-macro2`).
//!
//! # Examples
//!
//! Inline WIT string shorthand:
//!
//! ```
//! mod inline_demo {
//!     wtime_bindgen_macro::bindgen!(r#"
//!         package demo:greeter@0.1.0;
//!         interface greet {
//!             record message { text: string }
//!             hello: func(name: string) -> message;
//!         }
//!     "#);
//! }
//!
//! let msg = inline_demo::greet::Message { text: "hi".into() };
//! assert_eq!(msg.text, "hi");
//! ```
//!
//! Structured options table:
//!
//! ```
//! mod options_demo {
//!     wtime_bindgen_macro::bindgen!({
//!         inline: r#"
//!             package demo:calc@0.1.0;
//!             interface ops {
//!                 add: func(a: u32, b: u32) -> u32;
//!             }
//!             world app {
//!                 import ops;
//!                 export run: func(x: u32, y: u32) -> u32;
//!             }
//!         "#,
//!         world: "app",
//!         async_exports: true,
//!         async_imports: true,
//!         derive_serde: false,
//!         module_prefix: "wtime_component_host",
//!     });
//! }
//! ```
//!
//! # Directory Rebuild Tracking (`path: "wit"`)
//!
//! When invoked with `path: "..."`, [`bindgen!`] emits
//! `const _: &[u8] = ::core::include_bytes!(...);` for every `.wit` file discovered during macro
//! expansion (including files under `wit/deps/`), so Cargo automatically rebuilds whenever any
//! existing `.wit` file is modified or removed.
//!
//! On stable Rust, procedural macros cannot register directory membership watches directly, so
//! adding brand-new sibling `.wit` files or new `wit/deps/` subdirectories does not change any
//! previously tracked `include_bytes!` path. Crates using a directory `path` should also add a
//! `build.rs` emitting a directory watch so Cargo invalidates the build when new WIT files appear:
//!
//! ```no_run
//! // build.rs
//! println!("cargo:rerun-if-changed=wit");
//! ```

extern crate proc_macro;

use std::env;
use std::iter::Peekable;
use std::path::{Path, PathBuf};

use proc_macro::{Delimiter, Group, Ident, Literal, Punct, Spacing, Span, TokenStream, TokenTree};
use wtime_bindgen::{BindgenOptions, generate_bindings, generate_bindings_from_path};

/// Generates strongly-typed Rust host or guest bindings from inline WIT source, a single `.wit`
/// file, or a multi-file `wit/` directory (including `wit/deps/`).
///
/// # Forms
///
/// - `bindgen!("... inline WIT ...")`
/// - `bindgen!({ inline: "...", path: "wit", world: "my-world", guest: false, async_exports: true, async_imports: true, derive_serde: false, module_prefix: "wtime_component_host" })`
///
/// Exactly one of `inline` or `path` must be provided in the structured form. Relative `path`
/// values are resolved against `CARGO_MANIFEST_DIR`, and the macro emits
/// `const _: &[u8] = ::core::include_bytes!(...);` for every `.wit` file discovered in `path`
/// and `path/deps/` so Cargo automatically rebuilds when existing `.wit` files change.
///
/// # Rebuild Tracking for New Files
///
/// On stable Rust, `include_bytes!` only tracks files discovered during the previous expansion.
/// To ensure Cargo also re-runs `bindgen!` when brand-new sibling `.wit` files or new
/// `wit/deps/` directories are added to a directory `path`, add a `build.rs` to the consuming
/// crate with:
///
/// ```no_run
/// // build.rs
/// println!("cargo:rerun-if-changed=wit");
/// ```
#[proc_macro]
pub fn bindgen(input: TokenStream) -> TokenStream {
    match expand_bindgen(input) {
        Ok(ts) => ts,
        Err((span, msg)) => compile_error_at(span, &msg),
    }
}

struct ParsedConfig {
    inline: Option<(Span, String)>,
    path: Option<(Span, String)>,
    opts: BindgenOptions,
}

type MacroResult<T> = Result<T, (Span, String)>;

fn compile_error_at(span: Span, message: &str) -> TokenStream {
    let mut c1 = Punct::new(':', Spacing::Joint);
    c1.set_span(span);
    let mut c2 = Punct::new(':', Spacing::Alone);
    c2.set_span(span);
    let core_ident = Ident::new("core", span);
    let mut c3 = Punct::new(':', Spacing::Joint);
    c3.set_span(span);
    let mut c4 = Punct::new(':', Spacing::Alone);
    c4.set_span(span);
    let ident = Ident::new("compile_error", span);
    let mut bang = Punct::new('!', Spacing::Alone);
    bang.set_span(span);
    let mut msg_lit = Literal::string(message);
    msg_lit.set_span(span);
    let mut group = Group::new(
        Delimiter::Parenthesis,
        TokenStream::from(TokenTree::Literal(msg_lit)),
    );
    group.set_span(span);
    let mut semi = Punct::new(';', Spacing::Alone);
    semi.set_span(span);
    TokenStream::from_iter([
        TokenTree::Punct(c1),
        TokenTree::Punct(c2),
        TokenTree::Ident(core_ident),
        TokenTree::Punct(c3),
        TokenTree::Punct(c4),
        TokenTree::Ident(ident),
        TokenTree::Punct(bang),
        TokenTree::Group(group),
        TokenTree::Punct(semi),
    ])
}

fn expand_bindgen(input: TokenStream) -> MacroResult<TokenStream> {
    let cfg = parse_invocation(input)?;
    let (generated, dependency_paths) = match (cfg.inline, cfg.path) {
        (Some((_, src)), None) => {
            let code = generate_bindings(&src, &cfg.opts).map_err(|err| {
                (
                    Span::call_site(),
                    format!("bindgen!: failed to generate WIT bindings: {err}"),
                )
            })?;
            (code, Vec::new())
        }
        (None, Some((path_span, raw_path))) => {
            if raw_path.trim().is_empty() {
                return Err((path_span, "bindgen!: `path` must not be empty".to_owned()));
            }
            let resolved = resolve_manifest_path(&raw_path).map_err(|err| {
                (
                    path_span,
                    format!("bindgen!: failed to resolve WIT path '{raw_path}': {err}"),
                )
            })?;
            if !resolved.exists() {
                return Err((
                    path_span,
                    format!(
                        "bindgen!: failed to read WIT file '{}': path does not exist",
                        resolved.display()
                    ),
                ));
            }
            let out = generate_bindings_from_path(&resolved, &cfg.opts).map_err(|err| {
                (
                    path_span,
                    format!("bindgen!: failed to generate WIT bindings: {err}"),
                )
            })?;
            let mut dep_paths = Vec::with_capacity(out.source_files.len());
            for file in out.source_files {
                let s = file.to_str().ok_or_else(|| {
                    (
                        path_span,
                        format!(
                            "bindgen!: resolved WIT path '{}' is not valid UTF-8",
                            file.display()
                        ),
                    )
                })?;
                dep_paths.push((path_span, s.to_owned()));
            }
            (out.code, dep_paths)
        }
        (Some((span, _)), Some(_)) => {
            return Err((
                span,
                "bindgen!: `inline` and `path` are mutually exclusive".to_owned(),
            ));
        }
        (None, None) => {
            return Err((
                Span::call_site(),
                "bindgen!: expected either `inline: \"...\"` or `path: \"...\"`".to_owned(),
            ));
        }
    };

    let mut out = TokenStream::new();
    for (span, dep_path) in dependency_paths {
        let include_src = format!(
            "const _: &[u8] = ::core::include_bytes!({});",
            Literal::string(&dep_path)
        );
        let dep_tokens: TokenStream = include_src.parse().map_err(|err| {
            (
                span,
                format!("bindgen!: failed to emit include_bytes dependency tracker: {err}"),
            )
        })?;
        out.extend(dep_tokens);
    }

    let body_tokens: TokenStream = generated.parse().map_err(|err| {
        (
            Span::call_site(),
            format!("bindgen!: failed to tokenize generated Rust bindings: {err}"),
        )
    })?;
    out.extend(body_tokens);
    Ok(out)
}

fn resolve_manifest_path(raw: &str) -> std::io::Result<PathBuf> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    match env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) if !dir.is_empty() => {
            let base = PathBuf::from(dir);
            if base.is_absolute() {
                Ok(base.join(p))
            } else {
                Ok(env::current_dir()?.join(base).join(p))
            }
        }
        _ => Ok(env::current_dir()?.join(p)),
    }
}

fn unwrap_invisible_group(tt: TokenTree) -> MacroResult<TokenTree> {
    let mut current = tt;
    while let TokenTree::Group(ref g) = current {
        if g.delimiter() != Delimiter::None {
            break;
        }
        let mut inner = g.stream().into_iter();
        let Some(first) = inner.next() else {
            return Err((
                g.span(),
                "bindgen!: unexpected empty transparent macro group".to_owned(),
            ));
        };
        if let Some(extra) = inner.next() {
            return Err((
                extra.span(),
                "bindgen!: expected single token inside transparent macro group".to_owned(),
            ));
        }
        current = first;
    }
    Ok(current)
}

fn parse_invocation(input: TokenStream) -> MacroResult<ParsedConfig> {
    let mut iter = input.into_iter().peekable();
    let Some(first) = iter.next() else {
        return Err((
            Span::call_site(),
            "bindgen!: expected a WIT string literal or `{ ... }` options table".to_owned(),
        ));
    };
    let first = unwrap_invisible_group(first)?;
    match first {
        TokenTree::Literal(lit) => {
            if let Some(extra) = iter.next() {
                return Err((
                    extra.span(),
                    format!("bindgen!: unexpected token `{extra}` after WIT string literal"),
                ));
            }
            let span = lit.span();
            let value = parse_string_literal(&lit)?;
            Ok(ParsedConfig {
                inline: Some((span, value)),
                path: None,
                opts: BindgenOptions::default(),
            })
        }
        TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
            if let Some(extra) = iter.next() {
                return Err((
                    extra.span(),
                    format!("bindgen!: unexpected trailing token `{extra}` after `{{ ... }}`"),
                ));
            }
            parse_options_fields(group.stream())
        }
        TokenTree::Ident(ident) => {
            let mut full = TokenStream::from(TokenTree::Ident(ident));
            full.extend(iter);
            parse_options_fields(full)
        }
        other => Err((
            other.span(),
            format!(
                "bindgen!: expected a WIT string literal or `{{ ... }}` options table, found `{other}`"
            ),
        )),
    }
}

fn parse_options_fields(stream: TokenStream) -> MacroResult<ParsedConfig> {
    let mut iter = stream.into_iter().peekable();
    let mut cfg = ParsedConfig {
        inline: None,
        path: None,
        opts: BindgenOptions::default(),
    };
    let mut seen_world = false;
    let mut seen_guest = false;
    let mut seen_async_exports = false;
    let mut seen_async_imports = false;
    let mut seen_derive_serde = false;
    let mut seen_module_prefix = false;

    while let Some(tok) = iter.next() {
        let tok = unwrap_invisible_group(tok)?;
        let TokenTree::Ident(key_ident) = tok else {
            return Err((
                tok.span(),
                format!("bindgen!: expected option name identifier, found `{tok}`"),
            ));
        };
        let key_span = key_ident.span();
        let key_name = key_ident.to_string();

        expect_colon(&mut iter, key_span, &key_name)?;

        match key_name.as_str() {
            "inline" => {
                if cfg.inline.is_some() {
                    return Err((key_span, "bindgen!: duplicate option `inline`".to_owned()));
                }
                let (val_span, val) = parse_string_value(&mut iter, key_span, "inline")?;
                cfg.inline = Some((val_span, val));
            }
            "path" => {
                if cfg.path.is_some() {
                    return Err((key_span, "bindgen!: duplicate option `path`".to_owned()));
                }
                let (val_span, val) = parse_string_value(&mut iter, key_span, "path")?;
                cfg.path = Some((val_span, val));
            }
            "world" => {
                if seen_world {
                    return Err((key_span, "bindgen!: duplicate option `world`".to_owned()));
                }
                seen_world = true;
                let (_, val) = parse_string_value(&mut iter, key_span, "world")?;
                cfg.opts.world = Some(val);
            }
            "guest" => {
                if seen_guest {
                    return Err((key_span, "bindgen!: duplicate option `guest`".to_owned()));
                }
                seen_guest = true;
                cfg.opts.guest = parse_bool_value(&mut iter, key_span, "guest")?;
            }
            "async_exports" => {
                if seen_async_exports {
                    return Err((
                        key_span,
                        "bindgen!: duplicate option `async_exports`".to_owned(),
                    ));
                }
                seen_async_exports = true;
                cfg.opts.async_exports = parse_bool_value(&mut iter, key_span, "async_exports")?;
            }
            "async_imports" => {
                if seen_async_imports {
                    return Err((
                        key_span,
                        "bindgen!: duplicate option `async_imports`".to_owned(),
                    ));
                }
                seen_async_imports = true;
                cfg.opts.async_imports = parse_bool_value(&mut iter, key_span, "async_imports")?;
            }
            "derive_serde" => {
                if seen_derive_serde {
                    return Err((
                        key_span,
                        "bindgen!: duplicate option `derive_serde`".to_owned(),
                    ));
                }
                seen_derive_serde = true;
                cfg.opts.derive_serde = parse_bool_value(&mut iter, key_span, "derive_serde")?;
            }
            "module_prefix" => {
                if seen_module_prefix {
                    return Err((
                        key_span,
                        "bindgen!: duplicate option `module_prefix`".to_owned(),
                    ));
                }
                seen_module_prefix = true;
                let (_, val) = parse_string_value(&mut iter, key_span, "module_prefix")?;
                cfg.opts.module_prefix = val;
            }
            other => {
                return Err((
                    key_span,
                    format!(
                        "bindgen!: unknown option `{other}`; expected one of `inline`, `path`, `world`, `guest`, `async_exports`, `async_imports`, `derive_serde`, `module_prefix`"
                    ),
                ));
            }
        }

        if let Some(next) = iter.peek() {
            match next {
                TokenTree::Punct(p) if p.as_char() == ',' => {
                    let _ = iter.next();
                }
                other => {
                    return Err((
                        other.span(),
                        format!(
                            "bindgen!: expected `,` after option `{key_name}`, found `{other}`"
                        ),
                    ));
                }
            }
        }
    }

    Ok(cfg)
}

fn expect_colon(
    iter: &mut Peekable<proc_macro::token_stream::IntoIter>,
    key_span: Span,
    key_name: &str,
) -> MacroResult<()> {
    let Some(tok) = iter.next() else {
        return Err((
            key_span,
            format!("bindgen!: expected `:` after option `{key_name}`"),
        ));
    };
    match tok {
        TokenTree::Punct(p) if p.as_char() == ':' && p.spacing() == Spacing::Alone => Ok(()),
        other => Err((
            other.span(),
            format!("bindgen!: expected `:` after option `{key_name}`, found `{other}`"),
        )),
    }
}

fn parse_string_value(
    iter: &mut Peekable<proc_macro::token_stream::IntoIter>,
    key_span: Span,
    key_name: &str,
) -> MacroResult<(Span, String)> {
    let Some(tok) = iter.next() else {
        return Err((
            key_span,
            format!("bindgen!: expected string literal for option `{key_name}`"),
        ));
    };
    let tok = unwrap_invisible_group(tok)?;
    let TokenTree::Literal(lit) = tok else {
        return Err((
            tok.span(),
            format!("bindgen!: expected string literal for option `{key_name}`, found `{tok}`"),
        ));
    };
    let span = lit.span();
    let val = parse_string_literal(&lit)?;
    Ok((span, val))
}

fn parse_bool_value(
    iter: &mut Peekable<proc_macro::token_stream::IntoIter>,
    key_span: Span,
    key_name: &str,
) -> MacroResult<bool> {
    let Some(tok) = iter.next() else {
        return Err((
            key_span,
            format!("bindgen!: expected `true` or `false` for option `{key_name}`"),
        ));
    };
    let tok = unwrap_invisible_group(tok)?;
    match tok {
        TokenTree::Ident(id) => match id.to_string().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err((
                id.span(),
                format!(
                    "bindgen!: expected `true` or `false` for option `{key_name}`, found `{other}`"
                ),
            )),
        },
        other => Err((
            other.span(),
            format!(
                "bindgen!: expected `true` or `false` for option `{key_name}`, found `{other}`"
            ),
        )),
    }
}

fn parse_string_literal(lit: &Literal) -> MacroResult<String> {
    let raw = lit.to_string();
    unescape_rust_string_literal(&raw).map_err(|msg| (lit.span(), format!("bindgen!: {msg}")))
}

fn unescape_rust_string_literal(raw: &str) -> Result<String, String> {
    if let Some(rest) = raw.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &rest[hashes..];
        let Some(inner_and_end) = after_hashes.strip_prefix('"') else {
            return Err(format!("expected string literal, found `{raw}`"));
        };
        for (idx, _) in inner_and_end.match_indices('"') {
            let after_quote = &inner_and_end[idx + 1..];
            if after_quote.len() >= hashes
                && after_quote.as_bytes()[..hashes].iter().all(|&b| b == b'#')
            {
                let trailing = &after_quote[hashes..];
                if !trailing.is_empty() {
                    return Err(format!(
                        "unexpected suffix `{trailing}` on raw string literal"
                    ));
                }
                let body = &inner_and_end[..idx];
                return Ok(body.replace("\r\n", "\n"));
            }
        }
        return Err("unterminated raw string literal".to_owned());
    }

    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Err(format!("expected string literal, found `{raw}`"));
    };

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' && chars.peek() == Some(&'\n') {
            let _ = chars.next();
            out.push('\n');
            continue;
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err("unterminated escape sequence in string literal".to_owned());
        };
        match esc {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '\\' => out.push('\\'),
            '0' => out.push('\0'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
                    let _ = chars.next();
                }
            }
            '\n' => {
                while matches!(chars.peek(), Some(' ' | '\t' | '\n' | '\r')) {
                    let _ = chars.next();
                }
            }
            'x' => {
                let hi = chars
                    .next()
                    .ok_or_else(|| "incomplete \\x escape in string literal".to_owned())?;
                let lo = chars
                    .next()
                    .ok_or_else(|| "incomplete \\x escape in string literal".to_owned())?;
                let hex = format!("{hi}{lo}");
                let byte = u8::from_str_radix(&hex, 16)
                    .map_err(|_| format!("invalid \\x escape `\\x{hex}` in string literal"))?;
                if byte > 0x7f {
                    return Err(format!(
                        "out-of-range ASCII escape `\\x{hex}` in string literal"
                    ));
                }
                out.push(byte as char);
            }
            'u' => {
                if chars.next() != Some('{') {
                    return Err("expected `{` after `\\u` in string literal".to_owned());
                }
                let mut hex = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '_' {
                        continue;
                    }
                    hex.push(c);
                }
                if !closed || hex.is_empty() || hex.len() > 6 {
                    return Err(format!(
                        "invalid unicode escape `\\u{{{hex}}}` in string literal"
                    ));
                }
                let code = u32::from_str_radix(&hex, 16).map_err(|_| {
                    format!("invalid unicode escape `\\u{{{hex}}}` in string literal")
                })?;
                let scalar = char::from_u32(code).ok_or_else(|| {
                    format!("invalid unicode scalar `\\u{{{hex}}}` in string literal")
                })?;
                out.push(scalar);
            }
            other => {
                return Err(format!(
                    "unsupported escape sequence `\\{other}` in string literal"
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::unescape_rust_string_literal;

    #[test]
    fn unescapes_standard_and_raw_rust_string_literals() {
        assert_eq!(unescape_rust_string_literal("\"hello\"").unwrap(), "hello");
        assert_eq!(
            unescape_rust_string_literal(r#""line1\n\t\"quoted\"\\\0\x41\u{1F600}""#).unwrap(),
            "line1\n\t\"quoted\"\\\0A\u{1F600}"
        );
        assert_eq!(
            unescape_rust_string_literal("r#\"package a:b;\nworld w {}\"#").unwrap(),
            "package a:b;\nworld w {}"
        );
        assert_eq!(
            unescape_rust_string_literal("\"foo\\\n    bar\"").unwrap(),
            "foobar"
        );
        assert!(unescape_rust_string_literal("b\"bytes\"").is_err());
        assert!(unescape_rust_string_literal("42").is_err());
        assert!(unescape_rust_string_literal("\"\\x80\"").is_err());
        // Multi-byte UTF-8 and ASCII suffixes on raw/standard strings must reject cleanly without panicking.
        assert!(unescape_rust_string_literal("r\"world foo {}\"é").is_err());
        assert!(unescape_rust_string_literal("r#\"world foo {}\"#é").is_err());
        assert!(unescape_rust_string_literal("r\"world foo {}\"suf").is_err());
        assert!(unescape_rust_string_literal("\"world foo {}\"é").is_err());
        assert_eq!(
            unescape_rust_string_literal("r#\"a \"quoted\" b\"#").unwrap(),
            "a \"quoted\" b"
        );
    }
}

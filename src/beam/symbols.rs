use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

pub const MAX_SYMBOL_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamSymbolOrigin {
    App,
    Dependency,
    ErtsVm,
    Bif,
    Nif,
    StandardLib,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamLanguage {
    Erlang,
    Elixir,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParsedBeamSymbol {
    pub raw: String,
    pub raw_escaped: String,
    pub display: String,
    pub group_key: String,
    pub search_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arity: Option<u32>,
    pub language: BeamLanguage,
    pub is_anonymous: bool,
    pub is_macro_wrapper: bool,
    pub is_quoted_atom: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jit_decoration: Option<String>,
    pub origin: BeamSymbolOrigin,
}

impl ParsedBeamSymbol {
    #[must_use]
    pub const fn is_elixir(&self) -> bool {
        matches!(self.language, BeamLanguage::Elixir)
    }
}

/// Parses an observed Erlang/Elixir/ERTS symbol into a normalized representation without
/// discarding raw identity, module version, atom quoting, or delimiter safety.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_beam_symbol(raw: &str, app_prefixes: &[&str]) -> ParsedBeamSymbol {
    let bounded = truncate_utf8(raw, MAX_SYMBOL_BYTES);
    let raw_escaped = escape_folded_frame(bounded);

    // Strip only verified JIT offset decorations (`+0x...` suffix or `beam_jit_` prefix marker).
    let (without_jit, jit_decoration) = strip_verified_jit_decoration(bounded);

    // Split optional hot-reload module version marker (`@v2`, `@old`, etc.) only on final `@`.
    let (base, module_version) = split_module_version(without_jit);

    let Some((mod_part, func_arity)) = split_module_and_func(base) else {
        let origin = classify_origin(None, base, app_prefixes);
        let base_escaped = escape_folded_frame(base);
        let version_tag = module_version
            .as_deref()
            .map_or(String::new(), |v| format!("@{v}"));
        return ParsedBeamSymbol {
            raw: bounded.to_owned(),
            raw_escaped,
            display: base.to_owned(),
            group_key: format!("raw:{base_escaped}{version_tag}"),
            search_keys: dedup_keys(vec![bounded.to_owned(), base.to_owned()]),
            module_raw: None,
            module_display: None,
            module_version,
            function_raw: None,
            function_display: None,
            arity: None,
            language: BeamLanguage::Erlang,
            is_anonymous: false,
            is_macro_wrapper: false,
            is_quoted_atom: false,
            jit_decoration,
            origin,
        };
    };

    let (func_part, arity) = split_func_and_arity(func_arity);
    let is_quoted_atom = (mod_part.starts_with('\'') && mod_part.ends_with('\''))
        || (func_part.starts_with('\'') && func_part.ends_with('\''));
    let unquoted_mod = unquote_atom(mod_part);
    let unquoted_func = unquote_atom(func_part);

    let is_elixir = unquoted_mod.starts_with("Elixir.");
    let module_display = unquoted_mod
        .strip_prefix("Elixir.")
        .unwrap_or(&unquoted_mod)
        .to_owned();
    let is_macro_wrapper = unquoted_func.starts_with("MACRO-");
    let is_anonymous = unquoted_func.contains("-fun-") || unquoted_func == "fn";
    let function_display = unquoted_func.clone();

    let sep = if is_elixir { "." } else { ":" };
    let display = match arity {
        Some(a) => format!("{module_display}{sep}{function_display}/{a}"),
        None => format!("{module_display}{sep}{function_display}"),
    };
    let version_tag = module_version
        .as_deref()
        .map_or(String::new(), |v| format!("@{v}"));
    // Length-prefix unquoted module and function components so equivalent quoted
    // and unquoted spellings (e.g. `'Elixir.Foo':bar/1` and `Elixir.Foo:bar/1`)
    // share identity while `'a:b':c/1` (`3:a:b:1:c:1`) and `a:'b:c'/1`
    // (`1:a:3:b:c:1`) remain distinct.
    let group_key = match arity {
        Some(a) => format!(
            "{}:{}:{a}{version_tag}",
            raw_component_key(&unquoted_mod),
            raw_component_key(&unquoted_func)
        ),
        None => format!(
            "{}:{}{version_tag}",
            raw_component_key(&unquoted_mod),
            raw_component_key(&unquoted_func)
        ),
    };
    let origin = classify_origin(Some(&unquoted_mod), &unquoted_func, app_prefixes);
    let search_keys = dedup_keys(vec![
        bounded.to_owned(),
        raw_escaped.clone(),
        display.clone(),
        group_key.clone(),
        format!("{unquoted_mod}:{unquoted_func}"),
    ]);

    ParsedBeamSymbol {
        raw: bounded.to_owned(),
        raw_escaped,
        display,
        group_key,
        search_keys,
        module_raw: Some(unquoted_mod),
        module_display: Some(module_display),
        module_version,
        function_raw: Some(unquoted_func),
        function_display: Some(function_display),
        arity,
        language: if is_elixir {
            BeamLanguage::Elixir
        } else {
            BeamLanguage::Erlang
        },
        is_anonymous,
        is_macro_wrapper,
        is_quoted_atom,
        jit_decoration,
        origin,
    }
}

fn raw_component_key(input: &str) -> String {
    format!("{}:{input}", input.len())
}

/// Returns `true` if `query` matches either the raw or normalized symbol identity.
#[must_use]
pub fn search_matches(symbol: &ParsedBeamSymbol, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    symbol.search_keys.iter().any(|key| key.contains(query))
}

/// Escapes folded-stack delimiters (`;`, `\r`, `\n`, `\t`, control chars).
#[must_use]
pub fn escape_folded_frame(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            ';' => out.push_str("\\x3b"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Escapes HTML metacharacters at SVG/HTML output boundaries.
#[must_use]
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// Escapes terminal control sequences (ANSI ESC, C0, C1, DEL).
#[must_use]
pub fn escape_terminal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == '\x1b' || ch.is_control() {
            let _ = write!(out, "\\x{:02x}", ch as u32);
        } else {
            out.push(ch);
        }
    }
    out
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn strip_verified_jit_decoration(input: &str) -> (&str, Option<String>) {
    if let Some((head, off)) = input.rsplit_once("+0x")
        && !off.is_empty()
        && off.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return (head, Some(format!("+0x{off}")));
    }
    (input, None)
}

fn split_module_version(input: &str) -> (&str, Option<String>) {
    if let Some((head, ver)) = input.rsplit_once('@')
        && !head.is_empty()
        && !ver.is_empty()
        && (ver == "old" || ver.starts_with('v') && ver[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return (head, Some(ver.to_owned()));
    }
    (input, None)
}

fn split_module_and_func(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    let mut in_quote = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && in_quote {
            escaped = true;
            continue;
        }
        if b == b'\'' {
            in_quote = !in_quote;
            continue;
        }
        if b == b':' && !in_quote {
            let left = &input[..i];
            let right = &input[i + 1..];
            if !left.is_empty() && !right.is_empty() {
                return Some((left, right));
            }
        }
    }
    None
}

fn split_func_and_arity(input: &str) -> (&str, Option<u32>) {
    // Handle slash operators such as `//2` or `////2` by parsing strictly after the final `/`.
    if let Some((head, tail)) = input.rsplit_once('/')
        && !head.is_empty()
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return match tail.parse::<u32>() {
            Ok(arity) => (head, Some(arity)),
            Err(_) => (input, None),
        };
    }
    (input, None)
}

fn unquote_atom(input: &str) -> String {
    let Some(inner) = input.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) else {
        return input.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            out.push('\\');
            break;
        };
        match esc {
            'b' => out.push('\x08'),
            'd' => out.push('\x7f'),
            'e' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            's' => out.push(' '),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '^' => {
                if let Some(ctrl) = chars.next() {
                    let b = ctrl as u32;
                    if ctrl == '?' {
                        out.push('\x7f');
                    } else if let Ok(byte) = u8::try_from(b)
                        && ctrl.is_ascii()
                    {
                        out.push(char::from(byte & 0x1f));
                    } else {
                        out.push(ctrl);
                    }
                } else {
                    out.push('^');
                }
            }
            'x' => decode_hex_atom_escape(&mut chars, &mut out),
            '0'..='7' => decode_octal_atom_escape(esc, &mut chars, &mut out),
            other => out.push(other),
        }
    }
    out
}

fn decode_hex_atom_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    if chars.peek() == Some(&'{') {
        chars.next();
        let mut hex = String::new();
        while let Some(&c) = chars.peek() {
            chars.next();
            if c == '}' {
                break;
            }
            hex.push(c);
        }
        if let Ok(code) = u32::from_str_radix(&hex, 16)
            && let Some(decoded) = char::from_u32(code)
        {
            out.push(decoded);
        } else {
            out.push_str("\\x{");
            out.push_str(&hex);
            out.push('}');
        }
        return;
    }
    let mut hex = String::with_capacity(2);
    for _ in 0..2 {
        if let Some(&c) = chars.peek()
            && c.is_ascii_hexdigit()
        {
            hex.push(c);
            chars.next();
        } else {
            break;
        }
    }
    if hex.len() == 2
        && let Ok(code) = u32::from_str_radix(&hex, 16)
        && let Some(decoded) = char::from_u32(code)
    {
        out.push(decoded);
    } else {
        out.push_str("\\x");
        out.push_str(&hex);
    }
}

fn decode_octal_atom_escape(
    first: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
) {
    let mut value = u32::from(first as u8 - b'0');
    for _ in 0..2 {
        if let Some(&c) = chars.peek()
            && ('0'..='7').contains(&c)
        {
            value = value * 8 + u32::from(c as u8 - b'0');
            chars.next();
        } else {
            break;
        }
    }
    if let Some(decoded) = char::from_u32(value) {
        out.push(decoded);
    }
}

fn classify_origin(module: Option<&str>, func: &str, app_prefixes: &[&str]) -> BeamSymbolOrigin {
    if let Some(m) = module {
        if app_prefixes.iter().any(|p| m.starts_with(p)) {
            return BeamSymbolOrigin::App;
        }
        if m == "erlang" && matches!(func, "apply" | "spawn" | "send" | "band" | "bxor") {
            return BeamSymbolOrigin::Bif;
        }
        if matches!(
            m,
            "gen_server" | "lists" | "maps" | "ets" | "timer" | "io" | "file" | "code"
        ) || m.starts_with("Elixir.Enum")
            || m.starts_with("Elixir.GenServer")
            || m.starts_with("Elixir.Kernel")
        {
            return BeamSymbolOrigin::StandardLib;
        }
        if m.ends_with("_nif") {
            return BeamSymbolOrigin::Nif;
        }
        return BeamSymbolOrigin::Dependency;
    }
    if func.starts_with("erts_") || func.starts_with("beam_jit_") {
        BeamSymbolOrigin::ErtsVm
    } else if func.contains("_nif_") || func.ends_with("_nif") {
        BeamSymbolOrigin::Nif
    } else {
        BeamSymbolOrigin::Unknown
    }
}

fn dedup_keys(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_elixir_and_erlang_mfas() {
        let ex = parse_beam_symbol(
            "Elixir.MyApp.Orders.Server:handle_call/3",
            &["Elixir.MyApp."],
        );
        assert_eq!(ex.display, "MyApp.Orders.Server.handle_call/3");
        assert_eq!(ex.module_raw.as_deref(), Some("Elixir.MyApp.Orders.Server"));
        assert_eq!(ex.function_raw.as_deref(), Some("handle_call"));
        assert_eq!(ex.arity, Some(3));
        assert!(ex.is_elixir());
        assert_eq!(ex.origin, BeamSymbolOrigin::App);
        assert!(search_matches(
            &ex,
            "Elixir.MyApp.Orders.Server:handle_call/3"
        ));
        assert!(search_matches(&ex, "MyApp.Orders.Server.handle_call/3"));

        let erl = parse_beam_symbol("gen_server:loop/7", &["Elixir.MyApp."]);
        assert_eq!(erl.display, "gen_server:loop/7");
        assert_eq!(erl.arity, Some(7));
        assert!(!erl.is_elixir());
        assert_eq!(erl.origin, BeamSymbolOrigin::StandardLib);
    }

    #[test]
    fn handles_generated_funs_macros_unicode_slashes_and_malformed_arity() {
        let fun = parse_beam_symbol("bench:'-run_phases_once/2-fun-0-'/1", &["bench"]);
        assert!(fun.is_anonymous);
        assert!(fun.is_quoted_atom);
        assert_eq!(fun.arity, Some(1));

        let mac = parse_beam_symbol("Elixir.MyApp.DSL:MACRO-route/4", &["Elixir.MyApp."]);
        assert!(mac.is_macro_wrapper);
        assert_eq!(mac.arity, Some(4));

        let unicode = parse_beam_symbol("Elixir.MyApp.Café:résumé/1", &["Elixir.MyApp."]);
        assert_eq!(unicode.display, "MyApp.Café.résumé/1");

        let slash = parse_beam_symbol("Elixir.Kernel://2", &[]);
        assert_eq!(slash.function_display.as_deref(), Some("/"));
        assert_eq!(slash.arity, Some(2));

        let triple_slash = parse_beam_symbol("Elixir.MyApp.Math:///2", &["Elixir.MyApp."]);
        assert_eq!(triple_slash.function_display.as_deref(), Some("//"));
        assert_eq!(triple_slash.arity, Some(2));

        let bad_arity = parse_beam_symbol("mod:fn/notanumber", &[]);
        assert_eq!(bad_arity.arity, None);
        assert_eq!(bad_arity.display, "mod:fn/notanumber");
    }

    #[test]
    fn separates_hot_reload_versions_and_colliding_display_names() {
        let v1 = parse_beam_symbol("Elixir.MyApp.Worker:run/1@v1+0x1a0", &["Elixir.MyApp."]);
        let v2 = parse_beam_symbol("Elixir.MyApp.Worker:run/1@v2+0x2b0", &["Elixir.MyApp."]);
        assert_eq!(v1.display, v2.display);
        assert_ne!(v1.group_key, v2.group_key);
        assert_eq!(v1.jit_decoration.as_deref(), Some("+0x1a0"));
        assert_eq!(v2.jit_decoration.as_deref(), Some("+0x2b0"));

        let elixir_mod = parse_beam_symbol("Elixir.Foo:bar/1", &[]);
        let erl_mod = parse_beam_symbol("Foo:bar/1", &[]);
        assert_ne!(elixir_mod.group_key, erl_mod.group_key);
        assert!(search_matches(&elixir_mod, "Elixir.Foo:bar/1"));
        assert!(!search_matches(&erl_mod, "Elixir.Foo:bar/1"));
    }

    #[test]
    fn quoted_mfa_delimiters_do_not_collide_after_normalization() {
        let left = parse_beam_symbol("'a:b':c/1", &[]);
        let right = parse_beam_symbol("a:'b:c'/1", &[]);
        assert_eq!(left.display, right.display);
        assert_ne!(left.group_key, right.group_key);

        let quoted_elixir = parse_beam_symbol("'Elixir.Foo':bar/1", &[]);
        let unquoted_elixir = parse_beam_symbol("Elixir.Foo:bar/1", &[]);
        assert_eq!(quoted_elixir.group_key, unquoted_elixir.group_key);

        let newline_atom = parse_beam_symbol("m:'a\\n'/1", &[]);
        let backslash_n_atom = parse_beam_symbol("m:'a\\\\n'/1", &[]);
        assert_ne!(newline_atom.group_key, backslash_n_atom.group_key);
        assert_eq!(newline_atom.function_raw.as_deref(), Some("a\n"));
        assert_eq!(backslash_n_atom.function_raw.as_deref(), Some("a\\n"));

        let off_a = parse_beam_symbol("erts_garbage_collect+0x10", &[]);
        let off_b = parse_beam_symbol("erts_garbage_collect+0x20", &[]);
        assert_eq!(off_a.display, off_b.display);
        assert_eq!(off_a.group_key, off_b.group_key);
    }

    #[test]
    fn escapes_folded_html_and_terminal_boundaries() {
        let nasty = "mod:'a;b\nc':<tag>&\"\x1b[31m";
        let folded = escape_folded_frame(nasty);
        assert!(!folded.contains(';'));
        assert!(!folded.contains('\n'));
        assert!(!folded.contains('\x1b'));

        let html = escape_html("<script>&\"'");
        assert_eq!(html, "&lt;script&gt;&amp;&quot;&#x27;");

        let term = escape_terminal("ok\x1b[31m\n");
        assert!(!term.contains('\x1b'));
        assert!(!term.contains('\n'));
    }
}

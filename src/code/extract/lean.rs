//! Pure Lean 4 declaration extractor for the `code` faculty.
//!
//! No `Pile`, `Storage`, `Collection` or `TribleSet` types appear here. The
//! entry point [`extract_lean`] is total: malformed constructs (such as an
//! unterminated block comment or string literal) record `parse_error` without
//! failing ingestion.

use std::collections::BTreeSet;

use crate::schemas::code::{ItemKind, Visibility};

use super::{
    join_prose, non_empty, truncate_chars, Extracted, ExtractedItem, MAX_BANNER_LINES,
    MAX_SIGNATURE_CHARS,
};

#[derive(Clone, Debug, Eq, PartialEq)]
enum TokKind {
    Ident,
    Punct,
    Literal,
    /// `/-! ... -/` module documentation comment.
    ModuleDoc,
    /// `/-- ... -/` declaration documentation comment.
    DeclDoc,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokKind,
    text: String,
    start_byte: usize,
    end_byte: usize,
    /// 1-based line number of the first character.
    line: u64,
    /// 0-based char column of the first character.
    col: u64,
    /// 1-based line number of the last character.
    end_line: u64,
    /// 0-based char column just past the last character.
    end_col: u64,
    /// Delimiter nesting depth `()[]{}` BEFORE this token.
    delim_depth: usize,
    /// True when this is the first non-comment code token on its line.
    line_start: bool,
}

/// Lean 4 keywords excluded from `mentions`, matching Rust's keyword filter.
const LEAN_KEYWORDS: &[&str] = &[
    "_",
    "abbrev",
    "attribute",
    "axiom",
    "by",
    "case",
    "class",
    "coinductive",
    "def",
    "deriving",
    "do",
    "elab",
    "elab_rules",
    "else",
    "end",
    "example",
    "extends",
    "false",
    "for",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "inductive",
    "infix",
    "infixl",
    "infixr",
    "instance",
    "lemma",
    "let",
    "local",
    "macro",
    "macro_rules",
    "match",
    "mutual",
    "namespace",
    "noncomputable",
    "nonrec",
    "notation",
    "of",
    "opaque",
    "open",
    "partial",
    "postfix",
    "prefix",
    "private",
    "protected",
    "return",
    "scoped",
    "section",
    "set_option",
    "show",
    "structure",
    "syntax",
    "then",
    "theorem",
    "true",
    "universe",
    "unsafe",
    "variable",
    "where",
    "with",
];

fn is_lean_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

fn is_lean_ident_cont(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '!' | '?')
}

fn tokenize_lean(source: &str) -> (Vec<Token>, Option<String>) {
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut line: u64 = 1;
    let mut col: u64 = 0;
    let mut delim_depth: usize = 0;
    let mut line_has_code = false;
    let mut tokens = Vec::new();
    let mut parse_error: Option<String> = None;

    let byte_at = |idx: usize| -> usize {
        if idx < len {
            chars[idx].0
        } else {
            source.len()
        }
    };

    let advance = |idx: &mut usize, line: &mut u64, col: &mut u64| -> char {
        let ch = chars[*idx].1;
        *idx += 1;
        if ch == '\n' {
            *line += 1;
            *col = 0;
        } else {
            *col += 1;
        }
        ch
    };

    while i < len {
        let ch = chars[i].1;
        if ch.is_whitespace() {
            if ch == '\n' {
                line_has_code = false;
            }
            advance(&mut i, &mut line, &mut col);
            continue;
        }

        // Line comment: `-- ...`
        if ch == '-' && i + 1 < len && chars[i + 1].1 == '-' {
            while i < len && chars[i].1 != '\n' {
                advance(&mut i, &mut line, &mut col);
            }
            continue;
        }

        // Nested block comment: `/- ... -/`, `/-! ... -/`, `/-- ... -/`
        if ch == '/' && i + 1 < len && chars[i + 1].1 == '-' {
            let start_byte = byte_at(i);
            let start_line = line;
            let start_col = col;
            advance(&mut i, &mut line, &mut col); // '/'
            advance(&mut i, &mut line, &mut col); // '-'
            let doc_kind = if i < len && chars[i].1 == '!' {
                advance(&mut i, &mut line, &mut col);
                Some(TokKind::ModuleDoc)
            } else if i < len && chars[i].1 == '-' && !(i + 1 < len && chars[i + 1].1 == '/') {
                advance(&mut i, &mut line, &mut col);
                Some(TokKind::DeclDoc)
            } else {
                None
            };
            let content_start = byte_at(i);
            let mut content_end = content_start;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if chars[i].1 == '/' && i + 1 < len && chars[i + 1].1 == '-' {
                    depth += 1;
                    advance(&mut i, &mut line, &mut col);
                    advance(&mut i, &mut line, &mut col);
                } else if chars[i].1 == '-' && i + 1 < len && chars[i + 1].1 == '/' {
                    depth -= 1;
                    if depth == 0 {
                        content_end = byte_at(i);
                    }
                    advance(&mut i, &mut line, &mut col);
                    advance(&mut i, &mut line, &mut col);
                } else {
                    advance(&mut i, &mut line, &mut col);
                }
            }
            if depth > 0 {
                if parse_error.is_none() {
                    parse_error = Some(format!(
                        "unterminated Lean block comment starting at line {start_line}"
                    ));
                }
                content_end = source.len();
            }
            if let Some(kind) = doc_kind {
                let raw = source.get(content_start..content_end).unwrap_or("");
                let cleaned = clean_lean_doc(raw);
                tokens.push(Token {
                    kind,
                    text: cleaned,
                    start_byte,
                    end_byte: byte_at(i),
                    line: start_line,
                    col: start_col,
                    end_line: line,
                    end_col: col,
                    delim_depth,
                    line_start: false,
                });
            }
            continue;
        }

        let start_byte = byte_at(i);
        let start_line = line;
        let start_col = col;
        let is_line_start = !line_has_code;
        let depth_before = delim_depth;

        // String literal: `"..."`
        if ch == '"' {
            advance(&mut i, &mut line, &mut col);
            let mut closed = false;
            while i < len {
                let c = advance(&mut i, &mut line, &mut col);
                if c == '\\' && i < len {
                    advance(&mut i, &mut line, &mut col);
                } else if c == '"' {
                    closed = true;
                    break;
                }
            }
            if !closed && parse_error.is_none() {
                parse_error = Some(format!(
                    "unterminated Lean string literal starting at line {start_line}"
                ));
            }
            line_has_code = true;
            let end_byte = byte_at(i);
            tokens.push(Token {
                kind: TokKind::Literal,
                text: source[start_byte..end_byte].to_owned(),
                start_byte,
                end_byte,
                line: start_line,
                col: start_col,
                end_line: line,
                end_col: col,
                delim_depth: depth_before,
                line_start: is_line_start,
            });
            continue;
        }

        // Char literal `'c'` or `'\n'` (only when closed on same line without whitespace).
        if ch == '\'' {
            if let Some(close_idx) = scan_char_literal(&chars, i) {
                while i <= close_idx {
                    advance(&mut i, &mut line, &mut col);
                }
                line_has_code = true;
                let end_byte = byte_at(i);
                tokens.push(Token {
                    kind: TokKind::Literal,
                    text: source[start_byte..end_byte].to_owned(),
                    start_byte,
                    end_byte,
                    line: start_line,
                    col: start_col,
                    end_line: line,
                    end_col: col,
                    delim_depth: depth_before,
                    line_start: is_line_start,
                });
                continue;
            }
        }

        // Guillemet-escaped identifier: `«...»`
        if ch == '«' {
            advance(&mut i, &mut line, &mut col);
            let mut closed = false;
            while i < len {
                let c = advance(&mut i, &mut line, &mut col);
                if c == '»' {
                    closed = true;
                    break;
                }
            }
            if !closed && parse_error.is_none() {
                parse_error = Some(format!(
                    "unterminated Lean escaped identifier starting at line {start_line}"
                ));
            }
            line_has_code = true;
            let end_byte = byte_at(i);
            tokens.push(Token {
                kind: TokKind::Ident,
                text: source[start_byte..end_byte].to_owned(),
                start_byte,
                end_byte,
                line: start_line,
                col: start_col,
                end_line: line,
                end_col: col,
                delim_depth: depth_before,
                line_start: is_line_start,
            });
            continue;
        }

        // Numeric literal
        if ch.is_ascii_digit() {
            while i < len && (chars[i].1.is_ascii_alphanumeric() || chars[i].1 == '_') {
                advance(&mut i, &mut line, &mut col);
            }
            line_has_code = true;
            let end_byte = byte_at(i);
            tokens.push(Token {
                kind: TokKind::Literal,
                text: source[start_byte..end_byte].to_owned(),
                start_byte,
                end_byte,
                line: start_line,
                col: start_col,
                end_line: line,
                end_col: col,
                delim_depth: depth_before,
                line_start: is_line_start,
            });
            continue;
        }

        // Identifier / keyword
        if is_lean_ident_start(ch) {
            advance(&mut i, &mut line, &mut col);
            while i < len && is_lean_ident_cont(chars[i].1) {
                advance(&mut i, &mut line, &mut col);
            }
            line_has_code = true;
            let end_byte = byte_at(i);
            tokens.push(Token {
                kind: TokKind::Ident,
                text: source[start_byte..end_byte].to_owned(),
                start_byte,
                end_byte,
                line: start_line,
                col: start_col,
                end_line: line,
                end_col: col,
                delim_depth: depth_before,
                line_start: is_line_start,
            });
            continue;
        }

        // Delimiters & punctuation
        if matches!(ch, '(' | '[' | '{' | '⟨') {
            delim_depth += 1;
        } else if matches!(ch, ')' | ']' | '}' | '⟩') {
            delim_depth = delim_depth.saturating_sub(1);
        }
        advance(&mut i, &mut line, &mut col);
        // Join common 2-char operators (never joining closing/opening delimiters).
        if i < len {
            let next = chars[i].1;
            let pair = matches!(
                (ch, next),
                (':', '=')
                    | ('-', '>')
                    | ('=', '>')
                    | (':', ':')
                    | ('&', '&')
                    | ('|', '|')
                    | ('!', '=')
                    | ('<', '=')
                    | ('>', '=')
                    | ('+', '+')
                    | ('<', '-')
            );
            if pair {
                advance(&mut i, &mut line, &mut col);
            }
        }
        line_has_code = true;
        let end_byte = byte_at(i);
        tokens.push(Token {
            kind: TokKind::Punct,
            text: source[start_byte..end_byte].to_owned(),
            start_byte,
            end_byte,
            line: start_line,
            col: start_col,
            end_line: line,
            end_col: col,
            delim_depth: depth_before,
            line_start: is_line_start,
        });
    }

    (tokens, parse_error)
}

fn scan_char_literal(chars: &[(usize, char)], start: usize) -> Option<usize> {
    let len = chars.len();
    if start + 2 >= len || chars[start].1 != '\'' {
        return None;
    }
    if chars[start + 1].1 == '\\' {
        let mut j = start + 2;
        while j < len && j <= start + 7 {
            let c = chars[j].1;
            if c == '\n' {
                return None;
            }
            if c == '\'' && j > start + 2 {
                return Some(j);
            }
            j += 1;
        }
        None
    } else if chars[start + 1].1 != '\n' && chars[start + 1].1 != '\'' && chars[start + 2].1 == '\''
    {
        Some(start + 2)
    } else {
        None
    }
}

fn clean_lean_doc(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn lean_banner_above(lines: &[&str], line: u64) -> String {
    if line <= 1 {
        return String::new();
    }
    let mut collected: Vec<String> = Vec::new();
    let mut blanks = 0usize;
    let mut cursor = (line - 1) as usize;
    while cursor > 0 {
        cursor -= 1;
        let trimmed = lines[cursor].trim();
        if trimmed.is_empty() {
            blanks += 1;
            if blanks > 1 || !collected.is_empty() {
                break;
            }
            continue;
        }
        if trimmed.starts_with("@[") {
            continue;
        }
        if let Some(text) = trimmed.strip_prefix("--") {
            collected.push(text.trim().to_owned());
            if collected.len() >= MAX_BANNER_LINES {
                break;
            }
            continue;
        }
        break;
    }
    collected.reverse();
    collected.join("\n")
}

#[derive(Clone, Debug)]
struct DeclHeader {
    kind: ItemKind,
    name: Option<String>,
    visibility: Visibility,
    /// Index of the declaration keyword (`def`, `theorem`, ...) in `code_tokens`.
    kw_idx: usize,
    /// True for `namespace`.
    is_namespace: bool,
    /// True for `import`.
    is_import: bool,
    /// First segment of an `import` path, if any.
    import_root: Option<String>,
}

const MODIFIER_KEYWORDS: &[&str] = &[
    "private",
    "protected",
    "noncomputable",
    "partial",
    "unsafe",
    "nonrec",
    "scoped",
    "local",
];

const NON_ITEM_COMMANDS: &[&str] = &[
    "section",
    "end",
    "open",
    "variable",
    "universe",
    "set_option",
    "attribute",
    "mutual",
    "deriving",
    "export",
    "prelude",
    "init_quot",
    "builtin_initialize",
    "initialize",
];

/// Read a `.`-joined Lean qualified name starting at `idx`, returning `(name, next_idx)`.
fn read_qualified_name(tokens: &[Token], mut idx: usize) -> Option<(String, usize)> {
    let first = tokens.get(idx)?;
    if first.kind != TokKind::Ident {
        return None;
    }
    let mut name = first.text.clone();
    idx += 1;
    while idx + 1 < tokens.len()
        && tokens[idx].kind == TokKind::Punct
        && tokens[idx].text == "."
        && tokens[idx + 1].kind == TokKind::Ident
    {
        name.push('.');
        name.push_str(&tokens[idx + 1].text);
        idx += 2;
    }
    Some((name, idx))
}

/// Skip an `@[...]` attribute block starting at `idx`, returning the index past `]`.
fn skip_attr_block(tokens: &[Token], idx: usize) -> Option<usize> {
    if tokens.get(idx)?.text != "@" || tokens.get(idx + 1)?.text != "[" {
        return None;
    }
    let base_depth = tokens[idx].delim_depth;
    let mut j = idx + 2;
    while j < tokens.len() {
        if tokens[j].text == "]" && tokens[j].delim_depth == base_depth + 1 {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn parse_decl_header(tokens: &[Token], start: usize) -> Option<DeclHeader> {
    let mut idx = start;
    let mut visibility = Visibility::Public;

    loop {
        if let Some(after) = skip_attr_block(tokens, idx) {
            idx = after;
            continue;
        }
        let tok = tokens.get(idx)?;
        if tok.kind == TokKind::Ident && MODIFIER_KEYWORDS.contains(&tok.text.as_str()) {
            match tok.text.as_str() {
                "private" => visibility = Visibility::Private,
                "protected" => visibility = Visibility::Restricted,
                _ => {}
            }
            idx += 1;
            continue;
        }
        break;
    }

    let kw = tokens.get(idx)?;
    if kw.kind != TokKind::Ident {
        return None;
    }

    match kw.text.as_str() {
        "def" | "abbrev" | "theorem" | "lemma" | "opaque" | "axiom" => {
            let name = read_qualified_name(tokens, idx + 1).map(|(n, _)| n);
            Some(DeclHeader {
                kind: ItemKind::Fn,
                name,
                visibility,
                kw_idx: idx,
                is_namespace: false,
                is_import: false,
                import_root: None,
            })
        }
        "example" => Some(DeclHeader {
            kind: ItemKind::Fn,
            name: None,
            visibility,
            kw_idx: idx,
            is_namespace: false,
            is_import: false,
            import_root: None,
        }),
        "structure" => {
            let name = read_qualified_name(tokens, idx + 1).map(|(n, _)| n);
            Some(DeclHeader {
                kind: ItemKind::Struct,
                name,
                visibility,
                kw_idx: idx,
                is_namespace: false,
                is_import: false,
                import_root: None,
            })
        }
        "inductive" | "coinductive" => {
            let name = read_qualified_name(tokens, idx + 1).map(|(n, _)| n);
            Some(DeclHeader {
                kind: ItemKind::Enum,
                name,
                visibility,
                kw_idx: idx,
                is_namespace: false,
                is_import: false,
                import_root: None,
            })
        }
        "class" => {
            // `class inductive Foo` is an inductive typeclass; treat both as Trait.
            let name_pos = if tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind == TokKind::Ident && t.text == "inductive")
            {
                idx + 2
            } else {
                idx + 1
            };
            let name = read_qualified_name(tokens, name_pos).map(|(n, _)| n);
            Some(DeclHeader {
                kind: ItemKind::Trait,
                name,
                visibility,
                kw_idx: idx,
                is_namespace: false,
                is_import: false,
                import_root: None,
            })
        }
        "instance" => {
            // `instance [prio] name : Type` vs anonymous `instance : Type` / `instance [Inst] : Type`
            let mut j = idx + 1;
            let name = if let Some((cand, after)) = read_qualified_name(tokens, j) {
                let next = tokens.get(after).map(|t| t.text.as_str());
                if matches!(next, Some(":" | "(" | "{" | "[" | "where")) {
                    Some(cand)
                } else {
                    None
                }
            } else {
                // Skip optional `(priority := ...)` before an explicit instance name.
                if tokens.get(j).is_some_and(|t| t.text == "(") {
                    let base = tokens[j].delim_depth;
                    j += 1;
                    while j < tokens.len()
                        && !(tokens[j].text == ")" && tokens[j].delim_depth == base + 1)
                    {
                        j += 1;
                    }
                    j = (j + 1).min(tokens.len());
                    read_qualified_name(tokens, j).and_then(|(cand, after)| {
                        let next = tokens.get(after).map(|t| t.text.as_str());
                        matches!(next, Some(":" | "(" | "{" | "[" | "where")).then_some(cand)
                    })
                } else {
                    None
                }
            };
            Some(DeclHeader {
                kind: ItemKind::Impl,
                name,
                visibility,
                kw_idx: idx,
                is_namespace: false,
                is_import: false,
                import_root: None,
            })
        }
        "namespace" => {
            let name = read_qualified_name(tokens, idx + 1).map(|(n, _)| n);
            Some(DeclHeader {
                kind: ItemKind::Mod,
                name,
                visibility: Visibility::Public,
                kw_idx: idx,
                is_namespace: true,
                is_import: false,
                import_root: None,
            })
        }
        "import" => {
            let name = read_qualified_name(tokens, idx + 1).map(|(n, _)| n);
            let root = name
                .as_deref()
                .and_then(|n| n.split('.').next())
                .map(str::to_owned);
            Some(DeclHeader {
                kind: ItemKind::Use,
                name,
                visibility: Visibility::Private,
                kw_idx: idx,
                is_namespace: false,
                is_import: true,
                import_root: root,
            })
        }
        "macro" | "macro_rules" | "syntax" | "notation" | "elab" | "elab_rules" | "infix"
        | "infixl" | "infixr" | "prefix" | "postfix" => Some(DeclHeader {
            kind: ItemKind::Macro,
            name: None,
            visibility,
            kw_idx: idx,
            is_namespace: false,
            is_import: false,
            import_root: None,
        }),
        _ => None,
    }
}

fn is_end_scope_name(tokens: &[Token], idx: usize) -> bool {
    let Some(tok) = tokens.get(idx) else {
        return false;
    };
    if tok.kind != TokKind::Ident {
        return false;
    }
    if LEAN_KEYWORDS.contains(&tok.text.as_str())
        || MODIFIER_KEYWORDS.contains(&tok.text.as_str())
        || NON_ITEM_COMMANDS.contains(&tok.text.as_str())
    {
        return false;
    }
    parse_decl_header(tokens, idx).is_none()
}

fn is_non_item_boundary(tokens: &[Token], idx: usize) -> bool {
    let Some(tok) = tokens.get(idx) else {
        return false;
    };
    if tok.kind == TokKind::Ident && NON_ITEM_COMMANDS.contains(&tok.text.as_str()) {
        return true;
    }
    // Hash commands: `#check`, `#eval`, `#print`, `#reduce`, `#guard_msgs`, etc.
    if tok.kind == TokKind::Punct
        && tok.text == "#"
        && tokens
            .get(idx + 1)
            .is_some_and(|n| n.kind == TokKind::Ident)
    {
        return true;
    }
    false
}

fn lean_tokens_and_mentions(slice: &[Token]) -> (String, BTreeSet<String>) {
    let mut normalized = String::new();
    for (i, tok) in slice.iter().enumerate() {
        if i > 0 {
            normalized.push(' ');
        }
        normalized.push_str(&tok.text);
    }

    let mut mentions = BTreeSet::new();
    let mut at = 0usize;
    while at < slice.len() {
        if slice[at].kind != TokKind::Ident {
            at += 1;
            continue;
        }
        let mut segments = vec![slice[at].text.clone()];
        let mut cursor = at + 1;
        while cursor + 1 < slice.len()
            && slice[cursor].kind == TokKind::Punct
            && slice[cursor].text == "."
            && slice[cursor + 1].kind == TokKind::Ident
        {
            segments.push(slice[cursor + 1].text.clone());
            cursor += 2;
        }
        for seg in &segments {
            if !seg.is_empty() && !LEAN_KEYWORDS.contains(&seg.as_str()) {
                mentions.insert(seg.clone());
            }
        }
        for len in 2..=segments.len() {
            mentions.insert(segments[..len].join("."));
        }
        at = cursor.max(at + 1);
    }
    (normalized, mentions)
}

fn lean_signature_slice(source: &str, start_byte: usize, end_byte: usize) -> String {
    let end = end_byte.min(source.len());
    let start = start_byte.min(end);
    let Some(slice) = source.get(start..end) else {
        return String::new();
    };
    let mut head = String::new();
    for line in slice.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        if !head.is_empty() && trimmed.starts_with('|') {
            break;
        }
        if !head.is_empty() {
            head.push(' ');
        }
        head.push_str(trimmed);
        if trimmed.contains(":=") || trimmed.ends_with("where") || trimmed.contains(" where ") {
            break;
        }
    }
    if let Some(at) = head.find(":=") {
        head.truncate(at);
    } else if let Some(at) = head.find(" where") {
        head.truncate(at);
    }
    truncate_chars(head.trim().to_owned(), MAX_SIGNATURE_CHARS)
}

#[derive(Clone, Debug)]
enum ScopeEntry {
    Namespace { item_idx: usize, start_tok: usize },
    Section,
    Mutual,
}

#[derive(Clone, Debug)]
struct OpenDecl {
    start_tok: usize,
    start_col: u64,
    header: DeclHeader,
    doc: String,
    parent: Option<usize>,
}

/// Extract declarations, imports, docs, normalized tokens and mentions from Lean 4 source.
pub(super) fn extract_lean(source: &str) -> Extracted {
    let (raw_tokens, parse_error) = tokenize_lean(source);
    let lines: Vec<&str> = source.lines().collect();

    let mut module_docs: Vec<String> = Vec::new();
    // Separate code tokens while tracking any doc comment immediately before each code token.
    let mut code_tokens: Vec<Token> = Vec::new();
    let mut doc_before: Vec<Option<String>> = Vec::new();
    let mut pending_doc: Vec<String> = Vec::new();

    for tok in raw_tokens {
        match tok.kind {
            TokKind::ModuleDoc => {
                if !tok.text.is_empty() {
                    module_docs.push(tok.text);
                }
                pending_doc.clear();
            }
            TokKind::DeclDoc => {
                if !tok.text.is_empty() {
                    pending_doc.push(tok.text);
                }
            }
            TokKind::Ident | TokKind::Punct | TokKind::Literal => {
                let doc = if pending_doc.is_empty() {
                    None
                } else {
                    Some(std::mem::take(&mut pending_doc).join("\n"))
                };
                code_tokens.push(tok);
                doc_before.push(doc);
            }
        }
    }

    let mut out = Extracted {
        doc: non_empty(module_docs.join("\n\n")),
        parse_error,
        ..Extracted::default()
    };

    let mut scope_stack: Vec<ScopeEntry> = Vec::new();
    let mut open_decl: Option<OpenDecl> = None;

    let current_ns_parent = |stack: &[ScopeEntry]| -> Option<usize> {
        stack.iter().rev().find_map(|entry| match entry {
            ScopeEntry::Namespace { item_idx, .. } => Some(*item_idx),
            _ => None,
        })
    };

    let flush_decl = |open: &mut Option<OpenDecl>,
                      end_tok_exclusive: usize,
                      code_tokens: &[Token],
                      out: &mut Extracted| {
        let Some(decl) = open.take() else {
            return;
        };
        if end_tok_exclusive <= decl.start_tok {
            return;
        }
        let slice = &code_tokens[decl.start_tok..end_tok_exclusive];
        let first = &slice[0];
        let last = &slice[slice.len() - 1];
        let kw_tok = &code_tokens[decl.header.kw_idx];
        let (normalized, mentions) = lean_tokens_and_mentions(slice);
        let signature = lean_signature_slice(source, kw_tok.start_byte, last.end_byte);
        let banner = lean_banner_above(&lines, first.line);
        let doc = join_prose([decl.doc, banner]);
        if let Some(root) = decl.header.import_root {
            out.import_roots.insert(root);
        }
        out.items.push(ExtractedItem {
            kind: decl.header.kind,
            name: decl.header.name,
            tokens: normalized,
            signature,
            doc: non_empty(doc),
            visibility: decl.header.visibility,
            mentions,
            field_types: BTreeSet::new(),
            alias_types: BTreeSet::new(),
            span: (first.line, first.col, last.end_line, last.end_col),
            parent: decl.parent,
        });
    };

    let mut i = 0usize;
    while i < code_tokens.len() {
        let tok = &code_tokens[i];
        let can_start_boundary = tok.line_start
            && tok.delim_depth == 0
            && match &open_decl {
                Some(open) => tok.col <= open.start_col,
                None => true,
            };

        if can_start_boundary {
            // Check `end [Name]` first so it closes both any open decl and its scope.
            // Lean permits `end` with a scope name on the next line, so do not
            // require same-line; instead avoid consuming a keyword or command that
            // starts the following declaration after a bare `end`.
            if tok.kind == TokKind::Ident && tok.text == "end" {
                flush_decl(&mut open_decl, i, &code_tokens, &mut out);
                let end_end = if is_end_scope_name(&code_tokens, i + 1) {
                    read_qualified_name(&code_tokens, i + 1)
                        .map(|(_, next)| next)
                        .unwrap_or(i + 1)
                } else {
                    i + 1
                };
                if let Some(scope) = scope_stack.pop() {
                    if let ScopeEntry::Namespace {
                        item_idx,
                        start_tok,
                        ..
                    } = scope
                    {
                        let slice = &code_tokens[start_tok..end_end];
                        let last = &slice[slice.len() - 1];
                        let (normalized, mentions) = lean_tokens_and_mentions(slice);
                        let item = &mut out.items[item_idx];
                        item.tokens = normalized;
                        item.mentions = mentions;
                        item.span.2 = last.end_line;
                        item.span.3 = last.end_col;
                    }
                }
                i = end_end;
                continue;
            }

            if let Some(header) = parse_decl_header(&code_tokens, i) {
                flush_decl(&mut open_decl, i, &code_tokens, &mut out);
                let doc = doc_before[i].clone().unwrap_or_default();
                let parent = current_ns_parent(&scope_stack);
                if header.is_namespace {
                    let kw_tok = &code_tokens[header.kw_idx];
                    let end_hdr = read_qualified_name(&code_tokens, header.kw_idx + 1)
                        .map(|(_, next)| next)
                        .unwrap_or(header.kw_idx + 1);
                    let last = &code_tokens[end_hdr - 1];
                    let (normalized, mentions) = lean_tokens_and_mentions(&code_tokens[i..end_hdr]);
                    let signature = lean_signature_slice(source, kw_tok.start_byte, last.end_byte);
                    let banner = lean_banner_above(&lines, tok.line);
                    let full_doc = join_prose([doc, banner]);
                    let item_idx = out.items.len();
                    out.items.push(ExtractedItem {
                        kind: ItemKind::Mod,
                        name: header.name.clone(),
                        tokens: normalized,
                        signature,
                        doc: non_empty(full_doc),
                        visibility: Visibility::Public,
                        mentions,
                        field_types: BTreeSet::new(),
                        alias_types: BTreeSet::new(),
                        span: (tok.line, tok.col, last.end_line, last.end_col),
                        parent,
                    });
                    scope_stack.push(ScopeEntry::Namespace {
                        item_idx,
                        start_tok: i,
                    });
                    i = end_hdr;
                    continue;
                }
                if header.is_import {
                    // Single-line `import A.B` ends at end of its line.
                    let mut end_imp = i + 1;
                    while end_imp < code_tokens.len() && code_tokens[end_imp].line == tok.line {
                        end_imp += 1;
                    }
                    open_decl = Some(OpenDecl {
                        start_tok: i,
                        start_col: tok.col,
                        header,
                        doc,
                        parent,
                    });
                    flush_decl(&mut open_decl, end_imp, &code_tokens, &mut out);
                    i = end_imp;
                    continue;
                }
                let advance_to = header.kw_idx + 1;
                open_decl = Some(OpenDecl {
                    start_tok: i,
                    start_col: tok.col,
                    header,
                    doc,
                    parent,
                });
                i = advance_to;
                continue;
            }

            if is_non_item_boundary(&code_tokens, i) {
                flush_decl(&mut open_decl, i, &code_tokens, &mut out);
                if tok.kind == TokKind::Ident {
                    if tok.text == "section" {
                        scope_stack.push(ScopeEntry::Section);
                    } else if tok.text == "mutual" {
                        scope_stack.push(ScopeEntry::Mutual);
                    }
                }
                i += 1;
                continue;
            }
        }
        i += 1;
    }

    flush_decl(&mut open_decl, code_tokens.len(), &code_tokens, &mut out);

    // Any unclosed `namespace` extends to the last code token of the file.
    if let Some(last) = code_tokens.last() {
        for scope in scope_stack {
            if let ScopeEntry::Namespace {
                item_idx,
                start_tok,
                ..
            } = scope
            {
                let slice = &code_tokens[start_tok..];
                let (normalized, mentions) = lean_tokens_and_mentions(slice);
                let item = &mut out.items[item_idx];
                item.tokens = normalized;
                item.mentions = mentions;
                item.span.2 = last.end_line;
                item.span.3 = last.end_col;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named<'a>(extracted: &'a Extracted, name: &str) -> &'a ExtractedItem {
        extracted
            .items
            .iter()
            .find(|item| item.name.as_deref() == Some(name))
            .unwrap_or_else(|| {
                let names: Vec<_> = extracted
                    .items
                    .iter()
                    .map(|item| (item.kind, item.name.as_deref()))
                    .collect();
                panic!("no Lean item named `{name}`; found {names:?}")
            })
    }

    #[test]
    fn extracts_lean_declarations_docs_imports_and_namespaces() {
        let src = r#"/-!
# Ordering faculty
Module-level doc.
-/
import Init.Data.List
import Std.Data.HashMap

namespace Goals

/-- Sort rows deterministically. -/
@[export sort_goals]
def sortGoals (xs : List Nat) : List Nat :=
  xs

private theorem sort_len (xs : List Nat) : (sortGoals xs).length = xs.length := by
  rfl

structure Row where
  id : Nat
  score : Nat

inductive Verdict
  | keep
  | drop

class Measurable (α : Type) where
  weight : α → Nat

instance instMeasurableNat : Measurable Nat where
  weight n := n

end Goals
"#;
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_none(), "{:?}", ex.parse_error);
        assert!(ex.doc.as_deref().unwrap().contains("Ordering faculty"));
        assert!(ex.import_roots.contains("Init"));
        assert!(ex.import_roots.contains("Std"));

        let ns = named(&ex, "Goals");
        assert_eq!(ns.kind, ItemKind::Mod);
        assert_eq!(ns.span.0, 8);
        assert_eq!(ns.span.2, 32);
        let ns_idx = ex
            .items
            .iter()
            .position(|it| it.name.as_deref() == Some("Goals"))
            .unwrap();

        let sort_goals = named(&ex, "sortGoals");
        assert_eq!(sort_goals.kind, ItemKind::Fn);
        assert_eq!(sort_goals.visibility, Visibility::Public);
        assert_eq!(sort_goals.parent, Some(ns_idx));
        assert_eq!(
            sort_goals.doc.as_deref(),
            Some("Sort rows deterministically.")
        );
        assert_eq!(
            sort_goals.signature,
            "def sortGoals (xs : List Nat) : List Nat"
        );
        // Span starts at `@[export sort_goals]` so `code show --source` keeps the attribute.
        assert_eq!(sort_goals.span.0, 11);
        assert_eq!(sort_goals.span.2, 13);

        let thm = named(&ex, "sort_len");
        assert_eq!(thm.kind, ItemKind::Fn);
        assert_eq!(thm.visibility, Visibility::Private);
        assert!(thm.mentions.contains("sortGoals"));
        assert!(thm.mentions.contains("length"));

        assert_eq!(named(&ex, "Row").kind, ItemKind::Struct);
        assert_eq!(named(&ex, "Verdict").kind, ItemKind::Enum);
        assert_eq!(named(&ex, "Measurable").kind, ItemKind::Trait);
        assert_eq!(named(&ex, "instMeasurableNat").kind, ItemKind::Impl);
    }

    #[test]
    fn nested_comments_and_strings_never_create_phantom_declarations() {
        let src = r#"/- outer comment
  /- nested comment with
def phantom1 : Nat := 1
  -/
theorem phantom2 : True := trivial
-/
-- def phantom3 : Nat := 3
def realFn (s : String) : String :=
  "def phantom4 : Nat := 4"
"#;
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_none(), "{:?}", ex.parse_error);
        let names: Vec<_> = ex
            .items
            .iter()
            .filter_map(|it| it.name.as_deref())
            .collect();
        assert_eq!(names, vec!["realFn"]);
    }

    #[test]
    fn token_identity_ignores_whitespace_comments_and_docs_but_tracks_code_and_attrs() {
        let a = "def f (x : Nat) : Nat := x + 1\n";
        let b = "/-- doc prose -/\ndef f   (x : Nat) : Nat :=\n  -- inline note\n  x + 1\n";
        let c = "@[export f_c]\ndef f (x : Nat) : Nat := x + 1\n";
        let ex_a = extract_lean(a);
        let ex_b = extract_lean(b);
        let ex_c = extract_lean(c);
        assert_eq!(named(&ex_a, "f").tokens, named(&ex_b, "f").tokens);
        assert_ne!(named(&ex_a, "f").tokens, named(&ex_c, "f").tokens);
    }

    #[test]
    fn section_end_does_not_close_enclosing_namespace() {
        let src = r#"namespace Outer
section Helpers
def insideSection : Nat := 1
end Helpers
def afterSection : Nat := 2
end Outer
"#;
        let ex = extract_lean(src);
        let outer_idx = ex
            .items
            .iter()
            .position(|it| it.name.as_deref() == Some("Outer"))
            .unwrap();
        assert_eq!(named(&ex, "insideSection").parent, Some(outer_idx));
        assert_eq!(named(&ex, "afterSection").parent, Some(outer_idx));
    }

    #[test]
    fn primed_identifiers_are_not_misread_as_char_literals() {
        let src = "def step' (x' : Nat) : Nat := x' + 1\n";
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_none());
        let item = named(&ex, "step'");
        assert!(item.mentions.contains("x'"));
    }

    #[test]
    fn bare_end_does_not_eat_following_declaration() {
        let src = r#"namespace Goals
section
def beforeEnd : Nat := 1
end
def afterEnd : Nat := 2
end
private def topLevel : Nat := 3
"#;
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_none());
        let goals_idx = ex
            .items
            .iter()
            .position(|it| it.name.as_deref() == Some("Goals"))
            .unwrap();
        assert_eq!(named(&ex, "beforeEnd").parent, Some(goals_idx));
        assert_eq!(named(&ex, "afterEnd").parent, Some(goals_idx));
        assert_eq!(named(&ex, "topLevel").parent, None);
        assert_eq!(named(&ex, "topLevel").visibility, Visibility::Private);
        assert_eq!(named(&ex, "Goals").span.2, 6);
    }

    #[test]
    fn multiline_end_with_namespace_name_closes_namespace() {
        let src = r#"namespace Goals
def beforeEnd : Nat := 1
end
Goals
def afterEnd : Nat := 2
"#;
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_none());
        let goals_idx = ex
            .items
            .iter()
            .position(|it| it.name.as_deref() == Some("Goals"))
            .unwrap();
        assert_eq!(named(&ex, "Goals").span.0, 1);
        assert_eq!(named(&ex, "Goals").span.2, 4);
        assert_eq!(named(&ex, "beforeEnd").parent, Some(goals_idx));
        assert_eq!(named(&ex, "afterEnd").parent, None);
    }

    #[test]
    fn unterminated_block_comment_records_parse_error_without_panicking() {
        let src = "def ok : Nat := 1\n/- oops never closed\n";
        let ex = extract_lean(src);
        assert!(ex.parse_error.is_some());
        assert_eq!(named(&ex, "ok").kind, ItemKind::Fn);
    }
}

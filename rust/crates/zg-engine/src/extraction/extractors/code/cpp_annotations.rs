//! Mask C/C++ declaration annotation macros before parsing.
//!
//! Declarations spell nullability or lock annotations as macros beside the
//! declarator (`Arena* PROTOBUF_NULLABLE arena`,
//! `VersionSet* const versions_ GUARDED_BY(mutex_);`). Those tokens sit where
//! the C++ grammar expects a type or declarator, so tree-sitter recovers with
//! `ERROR` nodes that lose the function, member or parameter the declaration
//! names. Replacing such macro tokens with spaces of the same byte length lets
//! the grammar read the declaration as written while every node keeps its
//! original byte offset, so slices of the original source still spell the
//! macro verbatim.

/// A lexical token that only needs its identifier/punctuation shape and byte
/// range; numeric tokens never take part in the declaration patterns.
struct Token<'a> {
    text: &'a [u8],
    start: usize,
    end: usize,
    ident: bool,
}

/// Replaces annotation-macro tokens in `source` with equal-length spaces.
///
/// Only declaration-local shapes are masked:
/// - a macro identifier (with optional argument list) between a pointer or
///   reference and the declarator it qualifies:
///   `Type* MACRO name`, `Type* const MACRO name`, `Type* MACRO(arg) name`;
/// - an all-caps annotation call after a declarator name and before `;`, `,`,
///   `=` or `)` (`versions_ GUARDED_BY(mutex_);`).
///
/// Whitespace and newlines are preserved, so byte offsets and line numbers are
/// unchanged and the result can be reparsed into a tree over the original
/// source.
pub(crate) fn mask_annotation_macros(source: &str) -> String {
    let tokens = tokenize(source);
    let mut mask = vec![false; source.len()];
    let mut masked = false;

    for index in 0..tokens.len() {
        let token = &tokens[index];
        if token.text == b"*" || token.text == b"&" {
            let mut next = index + 1;
            while next < tokens.len() && is_cv_qualifier(tokens[next].text) {
                next += 1;
            }
            if let Some(range) = pointer_annotation_range(&tokens, next) {
                for slot in &mut mask[range.0..range.1] {
                    *slot = true;
                }
                masked = true;
            }
            continue;
        }
        if let Some(range) = trailing_annotation_range(&tokens, index) {
            for slot in &mut mask[range.0..range.1] {
                *slot = true;
            }
            masked = true;
        }
    }

    if !masked {
        return source.to_owned();
    }
    let mut bytes = source.as_bytes().to_vec();
    for (index, masked_byte) in mask.into_iter().enumerate() {
        if masked_byte {
            bytes[index] = b' ';
        }
    }
    String::from_utf8(bytes).expect("masked tokens are ASCII, so UTF-8 stays valid")
}

/// The macro range between `*`/`&` and the declarator name: one identifier
/// (optionally combined with a qualifier keyword) followed by the name, or a
/// macro call followed by the name.
fn pointer_annotation_range(tokens: &[Token<'_>], next: usize) -> Option<(usize, usize)> {
    let candidate = tokens.get(next)?;
    if !is_plain_identifier(candidate) {
        return None;
    }
    let after = tokens.get(next + 1)?;
    if is_plain_identifier(after) {
        // `Type* name MACRO(...)`: the trailing annotation starts after the
        // declarator name, so the first identifier is that name rather than a
        // macro sitting between the type and it.
        if tokens.get(next + 2).is_some_and(|token| token.text == b"(") {
            return None;
        }
        return Some((candidate.start, candidate.end));
    }
    if after.text == b"(" {
        let close = matching_paren(tokens, next + 1)?;
        if tokens.get(close + 1).is_some_and(is_plain_identifier) {
            return Some((candidate.start, tokens[close].end));
        }
    }
    None
}

/// The trailing annotation call a declarator carries before the declaration
/// ends: `versions_ GUARDED_BY(mutex_);`.
fn trailing_annotation_range(tokens: &[Token<'_>], index: usize) -> Option<(usize, usize)> {
    let declarator = tokens.get(index)?;
    if !is_plain_identifier(declarator) {
        return None;
    }
    let macro_name = tokens.get(index + 1)?;
    if !is_annotation_name(macro_name) || tokens.get(index + 2)?.text != b"(" {
        return None;
    }
    let close = matching_paren(tokens, index + 2)?;
    let terminator = tokens.get(close + 1)?.text;
    if matches!(terminator, b";" | b"," | b"=" | b")") {
        return Some((macro_name.start, tokens[close].end));
    }
    None
}

/// The matching `)` of the `(` at `open`, skipping nested groups.
fn matching_paren(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            b"(" => depth += 1,
            b")" => {
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_plain_identifier(token: &Token<'_>) -> bool {
    token.ident && std::str::from_utf8(token.text).is_ok_and(|word| !is_cpp_keyword(word))
}

fn is_cv_qualifier(text: &[u8]) -> bool {
    matches!(
        text,
        b"const" | b"volatile" | b"restrict" | b"__restrict" | b"__restrict__"
    )
}

/// Whether a token looks like an annotation macro invocation name: all caps
/// with digits or underscores (`GUARDED_BY`, `ABSL_MUST_USE_RESULT`).
fn is_annotation_name(token: &Token<'_>) -> bool {
    token.ident
        && !is_cpp_keyword(std::str::from_utf8(token.text).unwrap_or(""))
        && !token.text.iter().any(u8::is_ascii_lowercase)
        && token.text.iter().any(u8::is_ascii_uppercase)
}

fn is_cpp_keyword(word: &str) -> bool {
    matches!(
        word,
        "alignas"
            | "alignof"
            | "and"
            | "and_eq"
            | "asm"
            | "auto"
            | "bitand"
            | "bitor"
            | "bool"
            | "break"
            | "case"
            | "catch"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "class"
            | "compl"
            | "concept"
            | "const"
            | "consteval"
            | "constexpr"
            | "constinit"
            | "const_cast"
            | "continue"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "decltype"
            | "default"
            | "delete"
            | "do"
            | "double"
            | "dynamic_cast"
            | "else"
            | "enum"
            | "explicit"
            | "export"
            | "extern"
            | "false"
            | "float"
            | "for"
            | "friend"
            | "goto"
            | "if"
            | "inline"
            | "int"
            | "long"
            | "mutable"
            | "namespace"
            | "new"
            | "noexcept"
            | "not"
            | "not_eq"
            | "nullptr"
            | "operator"
            | "or"
            | "or_eq"
            | "private"
            | "protected"
            | "public"
            | "register"
            | "reinterpret_cast"
            | "requires"
            | "return"
            | "short"
            | "signed"
            | "sizeof"
            | "static"
            | "static_assert"
            | "static_cast"
            | "struct"
            | "switch"
            | "template"
            | "this"
            | "thread_local"
            | "throw"
            | "true"
            | "try"
            | "typedef"
            | "typeid"
            | "typename"
            | "union"
            | "unsigned"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "wchar_t"
            | "while"
            | "xor"
            | "xor_eq"
    )
}

/// Lexes identifiers and punctuation while skipping whitespace, comments,
/// literals and preprocessor directive lines.
fn tokenize(source: &str) -> Vec<Token<'_>> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut line_start = true;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\n' {
            line_start = true;
            index += 1;
            continue;
        }
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if byte == b'#' && line_start {
            index = skip_directive(bytes, index);
            continue;
        }
        line_start = false;
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        if byte == b'"' || byte == b'\'' {
            index = skip_literal(bytes, index, byte);
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            tokens.push(Token {
                text: &bytes[start..index],
                start,
                end: index,
                ident: true,
            });
            continue;
        }
        if byte.is_ascii_digit() {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || matches!(bytes[index], b'_' | b'.' | b'\''))
            {
                index += 1;
            }
            tokens.push(Token {
                text: &bytes[start..index],
                start,
                end: index,
                ident: false,
            });
            continue;
        }
        tokens.push(Token {
            text: &bytes[index..index + 1],
            start: index,
            end: index + 1,
            ident: false,
        });
        index += 1;
    }
    tokens
}

fn skip_directive(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        if bytes[index] == b'\\' && bytes.get(index + 1) == Some(&b'\n') {
            index += 2;
            continue;
        }
        if bytes[index] == b'\n' {
            return index + 1;
        }
        index += 1;
    }
    index
}

fn skip_literal(bytes: &[u8], mut index: usize, quote: u8) -> usize {
    index += 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] == quote {
            return index + 1;
        }
        index += 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::mask_annotation_macros;

    fn blanked(source: &str, removed: &[&str]) -> String {
        removed.iter().fold(source.to_owned(), |text, token| {
            text.replace(token, &" ".repeat(token.len()))
        })
    }

    #[test]
    fn masks_pointer_and_trailing_annotations() {
        for source in [
            "void Clear(Arena* PROTOBUF_NULLABLE arena);",
            "extern Registry* PROTOBUF_NULLABLE g_fallback;",
            "Arena* const PROTOBUF_NONNULL arena = owner;",
            "VersionSet* const versions_ GUARDED_BY(mutex_);",
            "for (Widget* PROTOBUF_NONNULL w : ws) w->Draw();",
        ] {
            let tokens: Vec<&str> = source
                .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .filter(|word| word.contains("PROTOBUF") || word == &"GUARDED_BY")
                .collect();
            let expected = if source.contains("GUARDED_BY") {
                blanked(source, &["GUARDED_BY(mutex_)"])
            } else {
                blanked(source, &tokens)
            };
            assert_eq!(mask_annotation_macros(source), expected, "source: {source}");
        }
    }

    #[test]
    fn leaves_ordinary_declarations_untouched() {
        let source = "struct OS_HANDLE { void Close() {} };\n\
                      void Shut(OS_HANDLE* const h) { h->Close(); }\n\
                      void m() { Arena* arena = owner; foo(bar); }\n";
        assert_eq!(mask_annotation_macros(source), source);
    }
}

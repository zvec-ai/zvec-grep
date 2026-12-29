//! Query-local structural signals; source text references are not name matches.
use std::{borrow::Cow, collections::HashSet};

use super::Policy;
use crate::domain::{CodeMetadata, FileFormat, Language, SymbolType};

#[derive(Default)]
// These independent features may all apply at once.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct QueryFeatures {
    query_tokens: HashSet<String>,
    scope_names: HashSet<String>,
    file_stems: HashSet<String>,
    pub(super) paths: Vec<String>,
    explicit_names: Vec<String>,
    pub(super) usages: bool,
    pub(super) tests: bool,
    pub(super) examples: bool,
    pub(super) dependencies: bool,
    pub(super) generated: bool,
    requested_kind: Option<SymbolType>,
    pure_symbol: bool,
    whole_queries: Vec<String>,
    implementations: bool,
}

impl QueryFeatures {
    #[cfg(test)]
    pub(super) fn new(query: &str) -> Self {
        Self::from_queries(&[query])
    }

    pub(super) fn from_queries(queries: &[&str]) -> Self {
        let mut features = Self::from_text(&queries.join("\n"));
        for query in queries {
            features.collect_anchors(query);
            features.whole_queries.push(normalize_literal(query));
        }
        features
    }

    fn from_text(query: &str) -> Self {
        let identifiers = identifiers(query);
        let lower = query.to_lowercase();
        let words = identifiers
            .iter()
            .map(|s| s.to_lowercase())
            .collect::<Vec<_>>();
        let has = |word: &str| words.iter().any(|s| s == word);
        let mut explicit_names = query
            .split('`')
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .flat_map(|(_, s)| identifiers_in(s))
            .collect::<Vec<_>>();
        explicit_names.extend(
            identifiers
                .iter()
                .filter(|s| {
                    identifiers.len() == 1
                        || s.contains(['_', ':', '.'])
                        || s.chars().any(char::is_uppercase)
                })
                .cloned(),
        );
        explicit_names.sort();
        explicit_names.dedup();
        let requested_kind = [
            ("class", SymbolType::Class),
            ("function", SymbolType::Function),
            ("interface", SymbolType::Interface),
            ("trait", SymbolType::Interface),
            ("enum", SymbolType::Enum),
            ("alias", SymbolType::Alias),
            ("constant", SymbolType::Value),
            ("field", SymbolType::Value),
        ]
        .into_iter()
        .find_map(|(word, kind)| has(word).then_some(kind));
        Self {
            implementations: has("implementations")
                || lower.contains("实现类")
                || lower.contains("所有实现"),
            pure_symbol: identifiers.len() == 1
                && explicit_names.iter().any(|name| {
                    query.contains('`')
                        || name.contains(['_', ':', '.'])
                        || name.chars().any(char::is_uppercase)
                }),
            whole_queries: Vec::new(),
            query_tokens: identifiers
                .iter()
                .flat_map(|s| tokens(s))
                .filter(|s| informative(s))
                .collect(),
            paths: Vec::new(),
            scope_names: HashSet::new(),
            file_stems: HashSet::new(),
            explicit_names,
            requested_kind,
            usages: ["usage", "usages", "callers", "references"]
                .iter()
                .any(|word| has(word))
                || ["调用方", "谁调用", "谁使用", "引用位置"]
                    .iter()
                    .any(|s| lower.contains(s)),
            tests: [
                "unit test",
                "unit tests",
                "integration test",
                "integration tests",
                "e2e test",
                "e2e tests",
                "end-to-end test",
                "test case",
                "test cases",
                "test file",
                "test files",
                "tests for",
                "tests of",
                "单元测试",
                "测试用例",
                "测试文件",
            ]
            .iter()
            .any(|s| lower.contains(s)),
            examples: [
                "example", "examples", "fixture", "fixtures", "mock", "mocks",
            ]
            .iter()
            .any(|word| has(word))
                || lower.contains("示例"),
            dependencies: ["vendor", "thirdparty", "third_party", "node_modules"]
                .iter()
                .any(|word| has(word))
                || lower.contains("third-party")
                || lower.contains("third party")
                || lower.contains("dependency source")
                || lower.contains("依赖库")
                || lower.contains("第三方"),
            generated: lower.contains("generated code") || lower.contains("生成代码"),
        }
    }

    pub(super) fn describe(&self) -> Vec<String> {
        let mut features = Vec::new();
        if !self.explicit_names.is_empty() {
            features.push("identifier".to_owned());
        }
        if !self.paths.is_empty() {
            features.push("path".to_owned());
        }
        for (enabled, name) in [
            (self.pure_symbol, "pure_symbol"),
            (self.implementations, "implementations"),
            (self.usages, "usages"),
            (self.tests, "tests"),
            (self.examples, "examples"),
            (self.dependencies, "dependencies"),
            (self.generated, "generated"),
        ] {
            if enabled {
                features.push(name.to_owned());
            }
        }
        features
    }

    /// Return indices of whole routes matching the symbol's declaration or call-site spelling.
    pub(super) fn directly_named_query_indices(&self, code: &CodeMetadata) -> Vec<usize> {
        let Some(name) = code.symbol_name.as_deref().filter(|name| !name.is_empty()) else {
            return Vec::new();
        };
        let mut spellings = Vec::with_capacity(4);
        let name = name.replace('.', "::");
        spellings.push(name.clone());
        let qualified = if let Some(scope) = code.declaring_scope() {
            let scope = scope.replace('.', "::");
            if code.language == Some(Language::Rust) && scope.contains('<') {
                let owner = rust_scope_without_arguments(&scope);
                if !owner.is_empty() {
                    spellings.push(format!("{owner}::{name}"));
                }
            }
            let qualified = format!("{scope}::{name}");
            spellings.push(qualified.clone());
            qualified
        } else {
            name
        };
        if let Some(package) = code.package.as_deref().filter(|p| !p.is_empty()) {
            spellings.push(format!("{}::{qualified}", package.replace('.', "::")));
        }
        self.whole_queries
            .iter()
            .enumerate()
            .filter_map(|(index, query)| {
                spellings
                    .iter()
                    .any(|spelling| {
                        query == spelling
                            || (code.symbol_type == Some(SymbolType::Function)
                                && query.strip_suffix("()") == Some(spelling))
                    })
                    .then_some(index)
            })
            .collect()
    }

    /// Match an entire route against the symbol's declaration or call-site spelling.
    pub(super) fn directly_names_symbol(&self, code: &CodeMetadata) -> bool {
        !self.directly_named_query_indices(code).is_empty()
    }

    #[cfg(test)]
    pub(super) fn symbol_bonus(&self, code: &CodeMetadata) -> (&'static str, f64, f64) {
        self.symbol_bonus_with(code, Policy::CURRENT)
    }

    pub(super) fn symbol_bonus_with(
        &self,
        code: &CodeMetadata,
        policy: Policy,
    ) -> (&'static str, f64, f64) {
        let Some(name) = code.symbol_name.as_deref().filter(|s| !s.is_empty()) else {
            return ("none", 0.0, 0.0);
        };
        let scope = code
            .declaring_scope()
            .unwrap_or_default()
            .replace('.', "::");
        let name = name.replace('.', "::");
        let qualified = if scope.is_empty() {
            name.clone()
        } else {
            format!("{scope}::{name}")
        };
        let mut best = ("none", 0.0_f64);
        for query_name in &self.explicit_names {
            let query_name = query_name.replace('.', "::");
            let bonus = if query_name.contains("::") && query_name == qualified {
                ("qualified_exact", 0.35)
            } else if query_name == name && informative(&query_name) {
                ("exact", 0.25)
            } else if query_name.to_lowercase() == name.to_lowercase() && informative(&query_name) {
                ("case_folded", 0.10)
            } else {
                ("none", 0.0)
            };
            if bonus.1 > best.1 {
                best = bonus;
            }
        }
        if best.1 == 0.0 {
            let name_tokens = tokens(&name);
            let matched_query_terms = |token: &str| {
                informative(token)
                    && self
                        .query_tokens
                        .iter()
                        .any(|query_token| related(query_token, token))
            };
            let matched = name_tokens
                .iter()
                .filter(|s| matched_query_terms(s))
                .count();
            if matched > 0 {
                // Bound conversion by the identifier token count rather than query length.
                let numerator = f64::from(u32::try_from(matched).unwrap_or(u32::MAX));
                let denominator =
                    f64::from(u32::try_from(name_tokens.len()).unwrap_or(u32::MAX)).max(1.0);
                best = ("tokens", 0.10 * numerator / denominator);
                if policy.weak_names {
                    let query_size = count_as_f64(self.query_tokens.len()).max(1.0);
                    let distinct = name_tokens
                        .iter()
                        .filter(|s| matched_query_terms(s))
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    let coverage = (count_as_f64(distinct) / query_size).min(1.0);
                    // Weak property names need query coverage; explicit constants stay exact.
                    let reliability = if code.symbol_type == Some(SymbolType::Value)
                        && self.requested_kind != Some(SymbolType::Value)
                    {
                        0.25
                    } else {
                        1.0
                    };
                    best.1 *= coverage.sqrt() * reliability;
                }
            } else if !scope.is_empty() && self.explicit_names.iter().any(|s| s == &scope) {
                best = ("scope", 0.03);
            }
        }
        let definition = self.definition_bonus_for(best.0, code, policy);
        (best.0, best.1, definition)
    }

    fn definition_bonus_for(&self, match_kind: &str, code: &CodeMetadata, policy: Policy) -> f64 {
        let definition = if self.usages || !matches!(match_kind, "exact" | "qualified_exact") {
            0.0
        } else if let Some(requested) = self.requested_kind {
            if code.symbol_type == Some(requested) {
                0.10
            } else {
                0.0
            }
        } else if matches!(
            code.symbol_type,
            Some(
                SymbolType::Class
                    | SymbolType::Function
                    | SymbolType::Interface
                    | SymbolType::Alias
                    | SymbolType::Enum
                    | SymbolType::Module
            )
        ) {
            0.10
        } else {
            0.0
        };
        if policy.definition_intent && definition > 0.0 {
            if self.implementations && code.symbol_type == Some(SymbolType::Interface) {
                0.0
            } else if self.pure_symbol {
                0.85
            } else if self.explicit_names.len() == 1 {
                0.40
            } else {
                definition
            }
        } else {
            definition
        }
    }

    pub(super) fn names_function_file_or_scope(
        &self,
        path: &str,
        scope: Option<&str>,
        symbol: Option<&str>,
    ) -> bool {
        if scope.is_some_and(|scope| {
            let scope = scope_type_name(scope);
            let matches = |target: &str| {
                scope
                    .strip_suffix(target)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with("::"))
            };
            self.scope_names.iter().any(|target| {
                matches(target)
                    || target
                        .rsplit_once("::")
                        .is_some_and(|(owner, member)| Some(member) == symbol && matches(owner))
            })
        }) {
            return true;
        }
        let path = path.replace('\\', "/");
        self.paths
            .iter()
            .any(|literal| path_matches(&path, literal))
            || (!self.file_stems.is_empty()
                && std::path::Path::new(&path)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| self.file_stems.contains(&normalized_stem(stem))))
    }

    /// Match query terms against the file stem and nearby directories, once per term.
    pub(super) fn path_affinity(&self, path: &str) -> f64 {
        let normalized = path.replace('\\', "/");
        if self
            .paths
            .iter()
            .any(|query| path_matches(&normalized, query))
        {
            return 1.0;
        }
        let parts = normalized.split('/').collect::<Vec<_>>();
        let file = parts.last().copied().unwrap_or_default();
        let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        let stem_tokens = tokens(stem)
            .into_iter()
            .filter(|s| path_word(s))
            .collect::<Vec<_>>();
        let directory_tokens = parts
            .iter()
            .rev()
            .skip(1)
            .take(2)
            .flat_map(|part| tokens(part))
            .filter(|s| path_word(s))
            .collect::<Vec<_>>();
        let query_tokens = self
            .query_tokens
            .iter()
            .filter(|s| path_word(s))
            .collect::<Vec<_>>();
        if query_tokens.is_empty() {
            return 0.0;
        }
        let sum = query_tokens
            .iter()
            .map(|word| {
                if stem_tokens.iter().any(|part| related(word, part)) {
                    1.0
                } else if directory_tokens.iter().any(|part| related(word, part)) {
                    0.5
                } else {
                    0.0
                }
            })
            .sum::<f64>();
        sum / count_as_f64(query_tokens.len()).max(1.0)
    }

    pub(super) fn prefers_behavioral_symbols(&self) -> bool {
        !self.pure_symbol
            && self.requested_kind != Some(SymbolType::Value)
            && self.query_tokens.len() >= 3
    }

    /// Precomputed fast matcher for pool-local IDF coverage (at most 64 informative terms).
    pub(super) fn lexical_matcher(&self) -> LexicalMatcher {
        let mut terms = self
            .query_tokens
            .iter()
            .filter(|word| !lexical_stopword(word))
            .cloned()
            .collect::<Vec<_>>();
        terms.sort();
        terms.truncate(64);
        LexicalMatcher::new(terms)
    }
}

/// First-byte-indexed matcher for fast, exact `CamelCase`/`snake_case` inflection scanning.
pub(super) struct LexicalMatcher {
    terms: Vec<String>,
    ascii_first_byte: [u64; 128],
    non_ascii_mask: u64,
    all_bits: u64,
}

impl LexicalMatcher {
    fn new(terms: Vec<String>) -> Self {
        let mut ascii_first_byte = [0_u64; 128];
        let mut non_ascii_mask = 0_u64;
        for (index, term) in terms.iter().enumerate() {
            let bit = 1_u64 << index;
            if let Some(&first) = term.as_bytes().first() {
                if first < 128 {
                    ascii_first_byte[usize::from(first)] |= bit;
                } else {
                    non_ascii_mask |= bit;
                }
            }
        }
        let all_bits = if terms.len() >= 64 {
            u64::MAX
        } else {
            (1_u64 << terms.len()) - 1
        };
        Self {
            terms,
            ascii_first_byte,
            non_ascii_mask,
            all_bits,
        }
    }

    pub(super) fn term_count(&self) -> usize {
        self.terms.len()
    }

    /// Scan `text` for `CamelCase`/`snake_case` tokens matching query terms via `related()`.
    pub(super) fn mark_text(
        &self,
        text: &str,
        matched: &mut u64,
        ascii_buf: &mut Vec<u8>,
        unicode_buf: &mut String,
    ) {
        if self.terms.is_empty() || text.is_empty() || *matched == self.all_bits {
            return;
        }
        if text.is_ascii() {
            self.mark_ascii_bytes(text.as_bytes(), matched, ascii_buf);
        } else {
            self.mark_unicode_text(text, matched, unicode_buf);
        }
    }

    fn mark_ascii_bytes(&self, bytes: &[u8], matched: &mut u64, buf: &mut Vec<u8>) {
        buf.clear();
        let len = bytes.len();
        let mut prev: Option<u8> = None;
        for i in 0..len {
            let b = bytes[i];
            if !b.is_ascii_alphanumeric() {
                if !buf.is_empty() {
                    self.mark_ascii_word(buf, matched);
                    buf.clear();
                    if *matched == self.all_bits {
                        return;
                    }
                }
                prev = Some(b);
                continue;
            }
            let boundary = b.is_ascii_uppercase()
                && prev.is_some_and(|p| {
                    p.is_ascii_lowercase()
                        || (p.is_ascii_uppercase()
                            && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase))
                });
            if boundary && !buf.is_empty() {
                self.mark_ascii_word(buf, matched);
                buf.clear();
                if *matched == self.all_bits {
                    return;
                }
            }
            buf.push(b.to_ascii_lowercase());
            prev = Some(b);
        }
        if !buf.is_empty() {
            self.mark_ascii_word(buf, matched);
            buf.clear();
        }
    }

    #[inline]
    fn mark_ascii_word(&self, word: &[u8], matched: &mut u64) {
        if word.len() < 3 {
            return;
        }
        let first = word[0];
        if first >= 128 {
            return;
        }
        let mut candidates = self.ascii_first_byte[usize::from(first)] & !*matched;
        while candidates != 0 {
            let index = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            let term = self.terms[index].as_bytes();
            if related_ascii(term, word) {
                *matched |= 1_u64 << index;
            }
        }
    }

    fn mark_unicode_text(&self, text: &str, matched: &mut u64, buf: &mut String) {
        buf.clear();
        let mut prev: Option<char> = None;
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if !c.is_alphanumeric() {
                if !buf.is_empty() {
                    self.mark_unicode_word(buf, matched);
                    buf.clear();
                    if *matched == self.all_bits {
                        return;
                    }
                }
                prev = Some(c);
                continue;
            }
            let boundary = c.is_uppercase()
                && prev.is_some_and(|p| {
                    p.is_lowercase()
                        || (p.is_uppercase() && chars.peek().is_some_and(|n| n.is_lowercase()))
                });
            if boundary && !buf.is_empty() {
                self.mark_unicode_word(buf, matched);
                buf.clear();
                if *matched == self.all_bits {
                    return;
                }
            }
            for lower in c.to_lowercase() {
                buf.push(lower);
            }
            prev = Some(c);
        }
        if !buf.is_empty() {
            self.mark_unicode_word(buf, matched);
            buf.clear();
        }
    }

    fn mark_unicode_word(&self, word: &str, matched: &mut u64) {
        if word.is_ascii() {
            self.mark_ascii_word(word.as_bytes(), matched);
            return;
        }
        if word.chars().count() < 3 {
            return;
        }
        let mut candidates = self.non_ascii_mask & !*matched;
        while candidates != 0 {
            let index = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            if related(&self.terms[index], word) {
                *matched |= 1_u64 << index;
            }
        }
    }
}

impl QueryFeatures {
    fn collect_anchors(&mut self, query: &str) {
        // Quoted spans are atomic: spaces in a path and comparisons outside the
        // span must not change what the user explicitly named.
        for (index, span) in query.split('`').enumerate() {
            let quoted = index % 2 == 1;
            if quoted && let Some(path) = literal_path(span) {
                self.paths.push(path.to_owned());
                continue;
            }
            let delimiter = |c: char| c.is_whitespace() || matches!(c, ',' | ';');
            let mut start = 0;
            let mut end = 0;
            let mut initial_query = (index == 0).then_some(query.trim());
            for chunk in span.split_inclusive(delimiter) {
                let previous = end;
                end += chunk.len();
                if let Some(path) = literal_path(chunk.trim_end_matches(delimiter)) {
                    self.collect_names(&span[start..previous], quoted, initial_query.take());
                    self.paths.push(path.to_owned());
                    start = end;
                }
            }
            self.collect_names(&span[start..], quoted, initial_query);
        }
    }

    fn collect_names(&mut self, query: &str, quoted: bool, initial_query: Option<&str>) {
        let mut generic_names = HashSet::new();
        let query = without_anchor_arguments(query, Some(&mut generic_names));
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let mut standalone_names = HashSet::new();
        let delimiter = |c: char| c.is_whitespace() || "`'\"(),;[]{}".contains(c);
        let terms = query.split_inclusive(delimiter).filter_map(|part| {
            let term = part.trim_end_matches(delimiter);
            (!term.is_empty()).then_some((term, part.ends_with('(')))
        });
        for (i, (term, is_call)) in terms.enumerate() {
            // Paths and recognized filenames have already been matched as a whole.
            let php = is_call && php_method(term);
            let words =
                term.split(|c| !(is_word(c) || matches!(c, ':' | '.') || (php && c == '\\')));
            for (j, raw) in words.filter(|word| word.chars().any(is_word)).enumerate() {
                let word = raw.trim_matches([':', '.']);
                if raw.contains("::") || word.contains('.') {
                    // An unknown dotted name can denote either a literal filename or a member.
                    if !is_call && word.contains('.') && !word.contains("::") {
                        self.paths.push(word.to_owned());
                    }
                    let qualified = normalize_qualified_name(word);
                    // An explicit call identifies its owner regardless of method capitalization.
                    // An uncalled qualified type (Outer.Inner) retains its full scope.
                    if let Some((owner, member)) = qualified.rsplit_once("::")
                        && !raw.ends_with("::")
                        && (is_call
                            || (member.starts_with(char::is_lowercase)
                                && owner
                                    .rsplit("::")
                                    .next()
                                    .is_some_and(|name| name.starts_with(char::is_uppercase))))
                    {
                        self.scope_names.insert(owner.to_owned());
                    }
                    self.scope_names.insert(qualified);
                } else if (quoted && query.trim() == word) || generic_names.contains(word)
                || word.contains('_')
                || word.chars().skip(1).any(char::is_uppercase)
                // A capitalized first word in a sentence is often just prose.
                || ((initial_query.is_none_or(|route| route == word) || i > 0 || j > 0) && word.starts_with(char::is_uppercase))
                {
                    standalone_names.insert(word);
                }
            }
        }
        for name in standalone_names {
            if name.chars().count() >= 3 {
                let stem = normalized_stem(name);
                if !stem.is_empty() {
                    self.file_stems.insert(stem);
                }
            }
            self.scope_names.insert(name.to_owned());
        }
    }
}

fn php_method(name: &str) -> bool {
    let identifier =
        |word: &str| !word.is_empty() && word.chars().all(|c| c.is_alphanumeric() || c == '_');
    name.contains('\\')
        && name.rsplit_once("::").is_some_and(|(owner, member)| {
            identifier(member)
                && owner
                    .strip_prefix('\\')
                    .unwrap_or(owner)
                    .split('\\')
                    .all(identifier)
        })
}

fn strip_source_location(term: &str) -> &str {
    let is_positive_int = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.bytes().any(|b| b != b'0')
    };
    let Some((before_last, last)) = term.rsplit_once(':') else {
        return term;
    };
    if !is_positive_int(last) || before_last.is_empty() || before_last.ends_with([':', '/', '\\']) {
        return term;
    }
    if let Some((before_prev, prev)) = before_last.rsplit_once(':')
        && is_positive_int(prev)
    {
        if before_prev.is_empty()
            || before_prev.ends_with([':', '/', '\\'])
            || before_prev
                .rsplit_once(':')
                .is_some_and(|(_, prior)| is_positive_int(prior))
        {
            return term;
        }
        return before_prev;
    }
    before_last
}

fn literal_path(term: &str) -> Option<&str> {
    let term = term
        .trim()
        .trim_matches(['\'', '"'])
        .trim_end_matches(['.', '?', '!', ':', ',', ';']);
    let term = [('(', ')'), ('[', ']'), ('{', '}')]
        .into_iter()
        .find_map(|(open, close)| term.strip_prefix(open)?.strip_suffix(close))
        .unwrap_or(term);
    if term
        .split_once('(')
        .is_some_and(|(name, _)| php_method(name))
    {
        return None;
    }
    let term = strip_source_location(term);
    (term.contains(['/', '\\'])
        || (term.contains('.')
            && !term.contains('(')
            && FileFormat::from_file_name(term.as_ref()) != [FileFormat::Unknown]))
    .then_some(term)
}

/// Keep the qualified type name from extracted scopes such as `jsonc::Parser<'a>`.
fn scope_type_name(scope: &str) -> Cow<'_, str> {
    let name = without_anchor_arguments(scope, None);
    if name.contains('.') {
        Cow::Owned(name.replace('.', "::"))
    } else {
        name
    }
}

/// Keep the owner of type arguments and grouped selectors (e.g. `Router::{send, recv}`).
/// Record explicit types so the sentence-initial filter accepts `Vec<T>` and `Repo[T]`.
fn without_anchor_arguments<'a>(
    text: &'a str,
    mut query_names: Option<&mut HashSet<&'a str>>,
) -> Cow<'a, str> {
    if !text.contains(['<', '[', '{']) {
        return Cow::Borrowed(text);
    }
    let mut result = String::new();
    let mut copied = 0;
    let mut prefix = "";
    let mut name = "";
    let mut closers = Vec::new();
    for (i, ch) in text.char_indices() {
        match ch {
            '<' | '[' | '{' => {
                let closer = match ch {
                    '<' => '>',
                    '[' => ']',
                    _ => '}',
                };
                if !closers.is_empty() {
                    closers.push(closer);
                    continue;
                }
                let before = &text[copied..i];
                if ch == '{' && !before.ends_with("::") {
                    continue;
                }
                prefix = if ch == '{' {
                    before
                } else {
                    before.trim_end().trim_end_matches("::")
                };
                name = prefix
                    .trim_end_matches("::")
                    .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or_default();
                // A spaced comparison in prose should leave the following terms visible.
                if query_names.is_none()
                    || (!name.is_empty()
                        && (!before.ends_with(char::is_whitespace)
                            || name.starts_with(char::is_uppercase)))
                {
                    closers.push(closer);
                }
            }
            '>' | ']' | '}'
                if closers.last() == Some(&ch) && !(ch == '>' && text[..i].ends_with('-')) =>
            {
                closers.pop();
                if closers.is_empty() {
                    if let Some(names) = query_names.as_deref_mut() {
                        names.insert(name);
                    }
                    result.push_str(prefix);
                    copied = i + 1;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        result.push_str(&text[copied..]);
        Cow::Owned(result)
    }
}

fn normalized_stem(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn path_matches(normalized: &str, query: &str) -> bool {
    let query = query.replace('\\', "/");
    if let Some(relative) = query.strip_prefix("./") {
        return normalized.strip_prefix("./").unwrap_or(normalized) == relative;
    }
    normalized == query
        || normalized
            .strip_suffix(&query)
            .is_some_and(|prefix| prefix.ends_with('/'))
}

fn count_as_f64(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

fn path_word(word: &str) -> bool {
    informative(word)
        && !matches!(
            word,
            "src"
                | "lib"
                | "index"
                | "mod"
                | "main"
                | "test"
                | "tests"
                | "spec"
                | "examples"
                | "vendor"
                | "node_modules"
                | "into"
                | "onto"
                | "can"
                | "its"
                | "not"
                | "when"
                | "where"
        )
}

fn related_ascii(a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let short_len = short.len();
    let long_len = long.len();
    if short_len < 4 || long_len - short_len > 4 {
        return false;
    }
    if long.starts_with(short) && long_len - short_len <= 3 {
        return true;
    }
    if long_len >= 5 {
        let prefix = short
            .iter()
            .zip(long.iter())
            .take_while(|(x, y)| x == y)
            .count();
        return prefix >= 4 && prefix + 1 >= short_len;
    }
    false
}

fn related(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return related_ascii(a.as_bytes(), b.as_bytes());
    }
    if a == b {
        return true;
    }
    // A narrow prefix allowance handles plurals and short inflections, not substrings.
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let short_chars = short.chars().count();
    let long_chars = long.chars().count();
    if short_chars >= 4 && long.starts_with(short) && long_chars - short_chars <= 3 {
        return true;
    }
    // Handle common English verb/noun inflections like caching<->cache,
    // utilities<->utility, creation<->create, compressed<->compress.
    if short_chars >= 4 && long_chars >= 5 && long_chars - short_chars <= 4 {
        let prefix = common_prefix_chars(short, long);
        return prefix >= 4 && prefix + 1 >= short_chars;
    }
    false
}

fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

fn lexical_stopword(word: &str) -> bool {
    matches!(
        word,
        "where"
            | "when"
            | "what"
            | "which"
            | "while"
            | "who"
            | "why"
            | "how"
            | "does"
            | "did"
            | "has"
            | "have"
            | "had"
            | "are"
            | "was"
            | "were"
            | "can"
            | "could"
            | "should"
            | "would"
            | "will"
            | "may"
            | "might"
            | "must"
            | "the"
            | "and"
            | "for"
            | "from"
            | "with"
            | "this"
            | "that"
            | "these"
            | "those"
            | "into"
            | "onto"
            | "its"
            | "their"
            | "there"
            | "then"
            | "than"
            | "not"
            | "but"
            | "also"
            | "such"
            | "each"
            | "other"
            | "between"
            | "including"
            | "used"
            | "using"
            | "find"
            | "locate"
            | "code"
            | "implementation"
            | "implemented"
            | "logic"
            | "behavior"
            | "production"
            | "existing"
            | "file"
            | "files"
            | "field"
            | "fields"
            | "method"
            | "methods"
            | "function"
            | "functions"
            | "class"
            | "classes"
            | "struct"
            | "structs"
            | "declaration"
            | "definition"
    )
}

// An impl scope can contain nested type arguments, e.g. `Cache<Vec<T>>`.
fn rust_scope_without_arguments(scope: &str) -> String {
    let mut depth = 0_usize;
    let mut owner = String::new();
    for (offset, ch) in scope.char_indices() {
        match ch {
            '<' => depth += 1,
            // A function pointer can appear inside a type argument.
            '>' if !scope[..offset].ends_with('-') => depth = depth.saturating_sub(1),
            _ if depth == 0 => owner.push(ch),
            _ => {}
        }
    }
    owner
}

fn normalize_qualified_name(name: &str) -> String {
    name.trim_start_matches('\\').replace(['.', '\\'], "::")
}

fn normalize_literal(query: &str) -> String {
    let query = query.trim();
    let literal = query
        .strip_prefix('`')
        .and_then(|quoted| quoted.strip_suffix('`'))
        .unwrap_or(query);
    let bare = literal.strip_suffix("()").unwrap_or(literal);
    if php_method(bare) {
        let normalized = normalize_qualified_name(bare);
        return if literal.ends_with("()") {
            format!("{normalized}()")
        } else {
            normalized
        };
    }
    literal.replace('.', "::")
}

fn identifiers(query: &str) -> Vec<String> {
    let mut result = identifiers_in(query).collect::<Vec<_>>();
    result.sort();
    result.dedup();
    result
}

fn identifiers_in(query: &str) -> impl Iterator<Item = String> + '_ {
    query
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$' | ':' | '.'))
        .map(|s| s.trim_matches([':', '.']))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn informative(s: &str) -> bool {
    s.chars().count() >= 3
        && !matches!(
            s.to_lowercase().as_str(),
            "get"
                | "set"
                | "new"
                | "the"
                | "and"
                | "for"
                | "how"
                | "does"
                | "are"
                | "with"
                | "from"
                | "this"
                | "that"
                | "class"
                | "function"
                | "interface"
        )
}

fn tokens(s: &str) -> Vec<String> {
    let chars = s.chars().collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !word.is_empty() {
                result.push(std::mem::take(&mut word).to_lowercase());
            }
            continue;
        }
        let boundary = c.is_uppercase()
            && i > 0
            && (chars[i - 1].is_lowercase()
                || (chars[i - 1].is_uppercase()
                    && chars.get(i + 1).is_some_and(|next| next.is_lowercase())));
        if boundary && !word.is_empty() {
            result.push(std::mem::take(&mut word).to_lowercase());
        }
        word.push(c);
    }
    if !word.is_empty() {
        result.push(word.to_lowercase());
    }
    result
}

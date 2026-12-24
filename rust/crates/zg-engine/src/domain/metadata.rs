use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use super::{
    LocalPageLocation, MediaProjectionStatus, MediaRenderStatus, WordDocumentPaginationStatus,
    WordMediaKind,
};

// Keep variants in alphabetical order.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntityMetadata {
    Code(CodeMetadata),
    Markdown(MarkdownMetadata),
    Word(WordMetadata),
}

impl EntityMetadata {
    /// Returns the metadata fields stored separately in the underlying storage
    /// and available for query filtering across all entity kinds.
    pub(crate) fn index_schema() -> impl Iterator<Item = IndexField> {
        [
            CodeMetadata::INDEX_FIELDS,
            MarkdownMetadata::INDEX_FIELDS,
            WordMetadata::INDEX_FIELDS,
        ]
        .into_iter()
        .flatten()
        .copied()
    }
}

// --- Index ---

/// Declares the fields available to metadata filters.
pub(crate) trait IndexedMetadata {
    const INDEX_FIELDS: &'static [IndexField];
}

/// A metadata field stored separately in the underlying storage for query filtering.
///
/// The field name must match its serialized JSON key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IndexField {
    String(&'static str),
}

impl IndexField {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::String(name) => name,
        }
    }
}

// --- Code ---

// Every flag here is an independent fact extraction decided once and the
// resolver reads directly; grouping them would hide which rule reads what.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate extracted fact read by a different rule"
)]
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodeMetadata {
    pub symbol_type: Option<SymbolType>,
    pub symbol_name: Option<String>,
    pub scope: Option<String>,
    /// Declaration syntax without comments, attributes, decorators or implementation bodies.
    /// Literal types and parameter defaults remain part of the declaration.
    pub signature: Option<String>,
    pub documentation: Option<String>,
    pub visibility: Option<Visibility>,
    pub language: Option<Language>,
    /// Declared parameter count of function-shaped symbols, with the
    /// implicit receiver excluded.
    pub arity: Option<usize>,
    /// Whether the symbol is importable from outside its module.
    #[serde(default)]
    pub is_exported: bool,
    /// True for pure declarations (C/C++ prototypes, in-class member
    /// declarations) that never carry a body. Name-based binding prefers the
    /// definition when both exist for the same symbol; a lone declaration is
    /// the only known location and stays bindable.
    #[serde(default)]
    pub is_declaration: bool,
    /// The declaration depends on a C# compilation condition not known to the index.
    /// It remains searchable and participates in shadowing, but is not a proven call target.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_conditional: bool,
    /// A Rust module or its inline parent can redirect the conventional file path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_rust_path_override: bool,
    /// The `package` a Java or Kotlin source declares, empty for the default package.
    /// `None` for languages without the declaration and for indexes written
    /// before the field existed. Import binding needs it because a Java
    /// symbol's name carries no package, so the name alone cannot tell
    /// `my.List` from `java.util.List`.
    #[serde(default)]
    pub package: Option<String>,
    /// True for a C/C++ declaration with internal linkage: a member of an
    /// unnamed namespace, or a file-scope `static` one. Such an entity has a
    /// name in its own translation unit only, so a reference from another
    /// file that matches it by name matched a different declaration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_internal_linkage: bool,
    /// True for the entity that introduces a type's name (a class, struct,
    /// interface, enum, or trait declaration). An `impl` block carries the
    /// implemented type's name too, so a name index cannot tell the type from
    /// its implementation without this fact; the resolver needs it to name the
    /// one class a member call belongs to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declares_type: bool,
    /// Name this symbol is another spelling of, when its initializer is a bare
    /// name (`export const dispatch = send`). A call through the symbol reaches
    /// the aliased one, so an import that binds this symbol must follow the
    /// alias rather than settle on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
    /// Properties an object literal initializer binds, in the literal's own
    /// order, with a later property replacing an earlier one of its key
    /// (`{ run() {}, run: right }` states `run -> right`). A member call on
    /// this symbol reaches the value its key last named.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub object_members: Vec<MemberAlias>,
    /// Value a later property of the same key replaces this declaration with
    /// (`{ run() {}, run: right }` states `right` on the method's entity). A
    /// call through that key reaches the replacement, not this declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overwritten_by: Option<String>,
    /// Names an `export { local as exported }` clause republishes this
    /// declaration under. The clause is a statement of its own, so this is the
    /// only evidence that the exported name reaches this declaration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exported_as: Vec<String>,
}

/// One property of an object literal and the value it binds.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MemberAlias {
    pub name: String,
    pub target: String,
}

impl CodeMetadata {
    pub(crate) const SYMBOL_NAME: IndexField = IndexField::String("symbol_name");
    pub(crate) const SYMBOL_TYPE: IndexField = IndexField::String("symbol_type");

    pub(crate) fn declaring_scope(&self) -> Option<&str> {
        // Older Go indexes stored the last generic argument as the method scope.
        // Their signatures still contain the declared receiver, e.g. (q *Queue[Item]).
        if self.language == Some(Language::Go)
            && let Some(receiver) = self.signature.as_deref().and_then(go_generic_receiver)
        {
            return Some(receiver);
        }
        self.scope.as_deref()
    }

    pub(crate) fn qualified_scope(&self) -> Option<Cow<'_, str>> {
        let scope = self.declaring_scope()?;
        Some(match self.package.as_deref() {
            None | Some("") => Cow::Borrowed(scope),
            Some(package) => Cow::Owned(format!("{package}.{scope}")),
        })
    }
}

impl IndexedMetadata for CodeMetadata {
    const INDEX_FIELDS: &'static [IndexField] = &[Self::SYMBOL_NAME, Self::SYMBOL_TYPE];
}

fn go_generic_receiver(signature: &str) -> Option<&str> {
    let declaration = signature
        .strip_prefix("func")?
        .trim_start()
        .strip_prefix('(')?;
    let (receiver, _) = declaration.split_once(')')?;
    let (base, _) = receiver.split_once('[')?;
    base.trim_end()
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .filter(|name| !name.is_empty())
}

// Keep variants in alphabetical order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolType {
    Alias,
    Class,
    Enum,
    Function,
    Interface,
    Module,
    Value,
}

impl SymbolType {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Alias => "alias",
            Self::Class => "class",
            Self::Enum => "enum",
            Self::Function => "function",
            Self::Interface => "interface",
            Self::Module => "module",
            Self::Value => "value",
        }
    }
}

// Keep variants in alphabetical order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    C,
    Cpp,
    CSharp,
    Go,
    Java,
    JavaScript,
    Kotlin,
    Php,
    Python,
    Rust,
    TypeScript,
}

#[allow(dead_code)]
impl Language {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::CSharp => "csharp",
            Self::Go => "go",
            Self::Java => "java",
            Self::JavaScript => "javascript",
            Self::Kotlin => "kotlin",
            Self::Php => "php",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
        }
    }
}

// Keep variants in alphabetical order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Internal,
    Private,
    Protected,
    Public,
}

#[allow(dead_code)]
impl Visibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Private => "private",
            Self::Protected => "protected",
            Self::Public => "public",
        }
    }
}

// --- Markdown ---

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MarkdownMetadata {
    pub heading: Option<String>,
    pub level: Option<usize>,
    pub scope: Option<String>,
}

impl IndexedMetadata for MarkdownMetadata {
    const INDEX_FIELDS: &'static [IndexField] = &[];
}

// --- Word ---

/// Structural unit kind for a Word (`.docx`) entity.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordUnitKind {
    #[default]
    Section,
    Body,
    Table,
    Formula,
    Footnote,
    Endnote,
    MediaProxy,
    Media,
}

/// Canonical OOXML container part reported in structured Word (`.docx`) locations.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordLocationPart {
    #[default]
    Body,
    Table,
    Header,
    Footer,
    Footnote,
    Comment,
    Textbox,
}

impl WordLocationPart {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::Table => "table",
            Self::Header => "header",
            Self::Footer => "footer",
            Self::Footnote => "footnote",
            Self::Comment => "comment",
            Self::Textbox => "textbox",
        }
    }
}

/// Lightweight attachment reference stored on a Word section/body/proxy entity linking it
/// to a persisted file-level [`super::MediaOccurrence`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordAttachedMedia {
    pub occurrence_id: String,
    pub kind: WordMediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_linear: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_label: Option<String>,
    pub location: LocalPageLocation,
    pub render_status: MediaRenderStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_status: Option<MediaProjectionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_byte_offset: Option<usize>,
}

/// External hyperlink metadata preserved on a Word entity (D13).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordEntityHyperlink {
    pub start: usize,
    pub end: usize,
    pub url: String,
}

/// Footnote or endnote citation site inside a Word section/body entity (D13).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordNoteCitation {
    pub note_id: i64,
    pub is_endnote: bool,
    pub byte_offset: usize,
}

/// Persisted structured cell provenance for a Word table (D14 / v2.2 §3.4 / T07).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordTableCellMeta {
    pub row_index: u32,
    pub col_index: u32,
    pub row_span: u32,
    pub col_span: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_master: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_logical_header: bool,
    /// Entity-local UTF-8 byte range (`start..end`) of this cell's canonical text.
    pub start: usize,
    pub end: usize,
}

/// Persisted structured Word table record preserving multi-table sections, merges,
/// logical header rows, and nested child table parent coordinates (D14 / v2.2 §3.4 / T07).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordTableMeta {
    pub table_id: u32,
    /// One-based ordinal among direct `<w:tbl>` children of `word/document.xml <w:body>`,
    /// aligned with `python-docx` (`doc.tables[body_table_index - 1]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_table_index: Option<u32>,
    pub col_count: u32,
    pub logical_header_rows: u32,
    /// Parent `(table_id, row_index, col_index)` when nested inside another table cell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_cell: Option<(u32, u32, u32)>,
    /// Entity-local UTF-8 byte range of the rendered table.
    pub start: usize,
    pub end: usize,
    /// Entity-local UTF-8 byte range of contiguous logical header rows (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_range: Option<(usize, usize)>,
    /// Bounded logical header text carried across entity partitions when a long table spans
    /// multiple untitled body entities so continuation fragments retain vector header context (D15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_header_text: Option<String>,
    /// Entity-local rendered row ranges `(row_index, is_logical_header, start, end)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_ranges: Vec<(u32, bool, usize, usize)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<WordTableCellMeta>,
}

/// Structural metadata stored alongside a Word (`.docx`) entity.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WordMetadata {
    pub heading: Option<String>,
    pub level: Option<usize>,
    /// Ancestor heading path joined by `::` (same convention as [`MarkdownMetadata::scope`]).
    pub scope: Option<String>,
    /// Owning section breadcrumb for media/formula/proxy entities without injecting
    /// heading text into retrieval proxy vector prefixes (D16 / D22).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_section_path: Option<String>,
    #[serde(default)]
    pub unit_kind: WordUnitKind,
    /// True for retrieval-only proxy entities (e.g. text-only formula/alt-text proxies) that
    /// must be skipped by `--rg` literal search (v2.2 §7.2 / T13).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retrieval_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_header_rows: Option<u32>,
    /// Full structured table provenance for every table (including multi-table sections
    /// and nested tables) inside this entity (D14).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<WordTableMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached_media: Vec<WordAttachedMedia>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hyperlinks: Vec<WordEntityHyperlink>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub note_citations: Vec<WordNoteCitation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pagination_status: Option<WordDocumentPaginationStatus>,
    /// Canonical Word container part (`body | table | header | footer | footnote | comment | textbox`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_part: Option<WordLocationPart>,
    /// Inclusive one-based `<w:body>/<w:p>` paragraph range aligned with `python-docx`
    /// (`doc.paragraphs[start - 1 .. end]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_para_range: Option<(u32, u32)>,
    /// One-based `<w:body>/<w:tbl>` ordinal aligned with `python-docx` (`doc.tables[index - 1]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_table_index: Option<u32>,
    /// Inclusive one-based row range (`r1-6`) within the owning table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_row_range: Option<(u32, u32)>,
    /// One-based cached page derived strictly from `<w:lastRenderedPageBreak/>`, omitted when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approx_page: Option<u32>,
    /// Comment author when `location_part == Some(WordLocationPart::Comment)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

impl WordMetadata {
    /// Ordered heading breadcrumb segments from root ancestor to current section heading.
    #[must_use]
    pub fn section_path_segments(&self) -> Vec<String> {
        let mut segments = Vec::new();
        if let Some(scope) = self.scope.as_deref() {
            for seg in scope.split("::") {
                let trimmed = seg.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_owned());
                }
            }
        }
        if let Some(heading) = self.heading.as_deref() {
            let trimmed = heading.trim();
            if !trimmed.is_empty() {
                segments.push(trimmed.to_owned());
            }
        }
        if segments.is_empty()
            && let Some(owner) = self.owner_section_path.as_deref()
        {
            let sep = if owner.contains(" > ") {
                " > "
            } else if owner.contains(" → ") {
                " → "
            } else {
                "::"
            };
            for seg in owner.split(sep) {
                let trimmed = seg.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_owned());
                }
            }
        }
        segments
    }

    /// Formatted display breadcrumb (`scope > heading`, `heading`, `scope`, or `owner_section_path`).
    #[must_use]
    pub fn section_path(&self) -> Option<String> {
        let segments = self.section_path_segments();
        (!segments.is_empty()).then(|| segments.join(" > "))
    }

    /// Effective Word container part, inferring cleanly from `unit_kind` for legacy persisted records.
    #[must_use]
    pub fn effective_part(&self) -> WordLocationPart {
        if let Some(part) = self.location_part {
            return part;
        }
        match self.unit_kind {
            WordUnitKind::Table => WordLocationPart::Table,
            WordUnitKind::Footnote | WordUnitKind::Endnote => WordLocationPart::Footnote,
            WordUnitKind::Section
            | WordUnitKind::Body
            | WordUnitKind::Formula
            | WordUnitKind::MediaProxy
            | WordUnitKind::Media => WordLocationPart::Body,
        }
    }

    /// Compact `python-docx`-aligned structural index (e.g. `p#42-45`, `table#2 r1-6`, `fn#1`).
    #[must_use]
    pub fn location_index(&self) -> Option<String> {
        match self.effective_part() {
            WordLocationPart::Body => self.body_para_range.map(|(start, end)| {
                if start == end {
                    format!("p#{start}")
                } else {
                    format!("p#{start}-{end}")
                }
            }),
            WordLocationPart::Table => {
                let table_num = self
                    .body_table_index
                    .or_else(|| self.table_id.map(|id| id.saturating_add(1)));
                let rows = self.table_row_range.map(|(start, end)| {
                    if start == end {
                        format!("r{start}")
                    } else {
                        format!("r{start}-{end}")
                    }
                });
                match (table_num, rows) {
                    (Some(t), Some(r)) => Some(format!("table#{t} {r}")),
                    (Some(t), None) => Some(format!("table#{t}")),
                    (None, Some(r)) => Some(r),
                    (None, None) => None,
                }
            }
            WordLocationPart::Footnote => self.note_id.map(|id| {
                if self.unit_kind == WordUnitKind::Endnote {
                    format!("en#{id}")
                } else {
                    format!("fn#{id}")
                }
            }),
            WordLocationPart::Comment
            | WordLocationPart::Header
            | WordLocationPart::Footer
            | WordLocationPart::Textbox => None,
        }
    }

    /// Single-line structural location label (without approximate or verified page suffix), e.g.:
    /// - `3. 违约责任 > 3.2.1 赔偿上限 | body p#42-45`
    /// - `3. 违约责任 > 3.2.1 赔偿上限 | table#2 r1-6`
    /// - `3. 违约责任 > 3.2.1 赔偿上限 | comment by Legal`
    #[must_use]
    pub fn location_label(&self) -> String {
        let part = self.effective_part();
        let index = self.location_index();
        let part_segment = match part {
            WordLocationPart::Body => match index {
                Some(idx) => format!("body {idx}"),
                None => "body".to_owned(),
            },
            WordLocationPart::Table => index.unwrap_or_else(|| "table".to_owned()),
            WordLocationPart::Comment => match self.author.as_deref().map(str::trim) {
                Some(author) if !author.is_empty() => format!("comment by {author}"),
                _ => "comment".to_owned(),
            },
            WordLocationPart::Footnote => match index {
                Some(idx) => format!("footnote {idx}"),
                None => "footnote".to_owned(),
            },
            WordLocationPart::Header => "header".to_owned(),
            WordLocationPart::Footer => "footer".to_owned(),
            WordLocationPart::Textbox => "textbox".to_owned(),
        };
        match self.section_path() {
            Some(section) => format!("{section} | {part_segment}"),
            None => part_segment,
        }
    }
}

impl IndexedMetadata for WordMetadata {
    const INDEX_FIELDS: &'static [IndexField] = &[];
}

#[cfg(test)]
mod tests {
    use super::{CodeMetadata, MemberAlias, SymbolType};

    /// The facts only the resolver reads. Retrieval never looks at them, so
    /// storing a default for each of them would cost every record the fields of
    /// the few files that use them.
    const GRAPH_FACTS: [&str; 6] = [
        "has_internal_linkage",
        "declares_type",
        "alias_of",
        "object_members",
        "overwritten_by",
        "exported_as",
    ];

    #[test]
    fn graph_facts_are_stored_only_when_set() {
        let plain = serde_json::to_value(CodeMetadata::default()).expect("encode metadata");
        for field in GRAPH_FACTS {
            assert!(
                plain.get(field).is_none(),
                "{field} is omitted while it holds its default"
            );
        }

        // A record written before the fields existed decodes to the defaults.
        let older: CodeMetadata = serde_json::from_value(serde_json::json!({"symbol_name": "run"}))
            .expect("decode an older record");
        assert_eq!(
            older,
            CodeMetadata {
                symbol_name: Some("run".to_owned()),
                ..CodeMetadata::default()
            }
        );

        let stated = CodeMetadata {
            symbol_type: Some(SymbolType::Value),
            symbol_name: Some("api".to_owned()),
            has_internal_linkage: true,
            declares_type: true,
            alias_of: Some("send".to_owned()),
            object_members: vec![MemberAlias {
                name: "run".to_owned(),
                target: "right".to_owned(),
            }],
            overwritten_by: Some("right".to_owned()),
            exported_as: vec!["publicApi".to_owned()],
            ..CodeMetadata::default()
        };
        let encoded = serde_json::to_value(&stated).expect("encode stated metadata");
        for field in GRAPH_FACTS {
            assert!(encoded.get(field).is_some(), "{field} is stored when set");
        }
        assert_eq!(
            serde_json::from_value::<CodeMetadata>(encoded).expect("decode stated metadata"),
            stated,
            "a stored fact survives the round trip"
        );
    }
}

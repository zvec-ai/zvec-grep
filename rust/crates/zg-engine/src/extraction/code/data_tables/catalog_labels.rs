use tree_sitter::Node;

use super::unparenthesize;
use crate::{
    domain::{ByteRange, Range},
    extraction::ExtractedEntityFragment,
};

/// A forwarded string-keyed record catalog keeps its complete Value entity.
/// Index its literal keys, source-spelled labels and name references. Other
/// mappings keep the usual content fragments, including ordinary alias maps.
pub(super) fn fragments(
    declaration: Node<'_>,
    source: &str,
    max: usize,
) -> Option<Vec<ExtractedEntityFragment>> {
    let table = unparenthesize(declaration.named_child(0)?.child_by_field_name("right")?)?;
    let mut labels = Vec::new();
    let base = declaration.start_byte();
    let mut emit = |node: Node<'_>| -> Option<()> {
        if source[node.byte_range()].encode_utf16().nth(max).is_some() {
            return None;
        }
        labels.push(ExtractedEntityFragment {
            range: Range::Byte(
                ByteRange::new(
                    (node.start_byte() - base) as u64,
                    (node.end_byte() - base) as u64,
                )
                .expect("catalog label belongs to the declaration"),
            ),
        });
        Some(())
    };
    for pair in table
        .named_children(&mut table.walk())
        .filter(|n| !n.is_extra())
    {
        let key = plain_string(pair.child_by_field_name("key")?, source)?;
        emit(key)?;
        let record = unparenthesize(pair.child_by_field_name("value")?)?;
        if !matches!(record.kind(), "tuple" | "dictionary") {
            return None;
        }
        let mut pending = Vec::new();
        for field in record
            .named_children(&mut record.walk())
            .filter(|n| !n.is_extra())
        {
            if record.kind() == "dictionary" {
                plain_string(field.child_by_field_name("key")?, source)?;
                pending.push(field.child_by_field_name("value")?);
            } else {
                pending.push(field);
            }
        }
        if pending.len() < 2 {
            return None;
        }
        pending.reverse();
        let (mut has_prose, mut has_label) = (false, false);
        while let Some(field) = pending.pop() {
            match field.kind() {
                "string" => {
                    if let Some(content) = plain_string(field, source) {
                        let value = &source[content.byte_range()];
                        if identifier_like(value) {
                            emit(content)?;
                            has_label = true;
                        } else {
                            has_prose |= value.split_whitespace().nth(1).is_some();
                        }
                    }
                }
                "identifier" | "attribute" => {
                    // The table validator already accepted this bare or qualified name.
                    emit(field)?;
                    has_label = true;
                }
                "concatenated_string" => {
                    has_prose |= field
                        .named_children(&mut field.walk())
                        .filter_map(|part| plain_string(part, source))
                        .any(|s| source[s.byte_range()].split_whitespace().nth(1).is_some());
                }
                // Index nested record values, leaving structural field names out.
                "pair" => pending.push(field.child_by_field_name("value")?),
                _ => {
                    let start = pending.len();
                    pending.extend(
                        field
                            .named_children(&mut field.walk())
                            .filter(|n| !n.is_extra()),
                    );
                    pending[start..].reverse();
                }
            }
        }
        if !has_prose || !has_label {
            return None;
        }
    }
    (!labels.is_empty()).then_some(labels)
}

fn plain_string<'tree>(node: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    let mut parts = node.named_children(&mut cursor);
    let opening = parts.next()?;
    if source[opening.byte_range()].contains(['b', 'B']) {
        return None;
    }
    let content = parts.next()?;
    (content.kind() == "string_content" && parts.next()?.kind() == "string_end").then_some(content)
}

fn identifier_like(value: &str) -> bool {
    value.starts_with(|ch: char| ch == '_' || ch.is_alphabetic())
        && value.split(['-', '.']).all(|part| {
            !part.is_empty() && part.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Content, EntityMetadata, FileFormat},
        extraction::{ChunkOptions, code, test_source},
    };

    fn searchable_parts<'a>(body: &str, declaration: &'a str) -> Vec<&'a str> {
        let source = test_source(FileFormat::Python, "library.py", body);
        let expected = Content::Code(declaration.to_owned());
        let output = code::extract_for_indexing(&source, ChunkOptions::default(), false)
            .expect("Python extraction");
        let table = output
            .fragments
            .iter()
            .find(|entity| entity.content == expected)
            .expect("complete table entity");
        assert!(matches!(&table.metadata, Some(EntityMetadata::Code(m)) if m.is_literal_table));
        let Range::Text(span) = table.source_range else {
            panic!("expected table coordinates");
        };
        assert_eq!(
            &body[span.start_byte_offset()..span.end_byte_offset()],
            declaration
        );
        table
            .fragments
            .iter()
            .map(|fragment| match fragment.range {
                Range::Full => declaration,
                Range::Byte(range) => {
                    let start = usize::try_from(range.start_offset()).expect("start");
                    let end = usize::try_from(range.end_offset()).expect("end");
                    &declaration[start..end]
                }
                _ => panic!("expected a source-backed table fragment"),
            })
            .collect()
    }

    #[test]
    fn direct_and_spread_catalogs_project_source_keys_labels_and_references() {
        let table = concat!(
            "TABLE = {\n",
            "    'E1': ('🍇 long message', 'not-callable', cfg.labels.EXAMPLE),\n",
            "    r'ENC': {'name': 'iso-8859-1', 'message': 'Unsupported text encoding',\n",
            "             'alias': 'v.2', 'severity': Severity.WARNING},\n}",
        );
        for binding in ["(TABLE)", "{**(TABLE)}"] {
            let body = format!("# header 🍇\n{table}\nclass Owner:\n    msgs: dict = {binding}\n");
            assert_eq!(
                searchable_parts(&body, table),
                [
                    "E1",
                    "not-callable",
                    "cfg.labels.EXAMPLE",
                    "ENC",
                    "iso-8859-1",
                    "v.2",
                    "Severity.WARNING"
                ],
            );
        }
    }

    #[test]
    fn ordinary_records_and_bytes_keys_preserve_the_full_declaration() {
        for entry in [
            "'a': 'an-alias'",
            "'a': ('name', 'another-name')",
            "'a': ('some prose', 'one--2')",
            "b'PING': ('Check availability', 'ping')",
            "'GET': ('Fetch a value', 'get'), rB'PUT': ('Save a value', 'put')",
        ] {
            let table = format!("TABLE = {{{entry}}}");
            let body = format!("{table}\nclass Owner:\n    items = TABLE\n");
            assert_eq!(searchable_parts(&body, &table), [table.as_str()], "{entry}");
        }
    }

    #[test]
    fn ambiguous_bindings_preserve_catalog_prose() {
        let table = "TABLE = {'key': ('some prose', 'label')}";
        for other in [
            "def shadow(TABLE): pass",
            "TABLE = {3: 4}",
            "__all__ = ['TABLE']",
            "from provider import *",
            "def read(): return TABLE['key']",
            "class Other:\n    derived = {'key': TABLE}",
            "class Other:\n    if enabled: alias = TABLE",
        ] {
            let body = format!("{table}\nclass Owner:\n    catalog = TABLE\n{other}\n");
            assert_eq!(searchable_parts(&body, table), [table], "{other}");
        }
    }

    #[test]
    fn class_read_before_the_table_does_not_establish_forwarding() {
        let table = "dict = {'E1': ('some prose', 'tag')}";
        let body = format!("class Factory:\n    make = dict\n{table}\n");
        assert_eq!(searchable_parts(&body, table), [table]);
        let with_owner = format!("{body}class Owner:\n    catalog = dict\n");
        assert_eq!(searchable_parts(&with_owner, table), ["E1", "tag"]);
    }
}

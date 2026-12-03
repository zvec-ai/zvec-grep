//! Opt-in recovery of state-changing evidence displaced by graph ranking.
use std::{borrow::Cow, collections::HashSet, path::Path, sync::LazyLock};

use tree_sitter::{Node, Parser};

use super::{
    super::pipeline::{ResolvedSearchRoute, SearchHit},
    pool_select::rendered_item_bytes,
};
use crate::{
    api::context::{options::ContextRouteMode, result::SearchRecallTrace},
    domain::{Content, EntityId, EntityMetadata, FileFormat, SymbolType},
};

const RECALL_WINDOW: usize = 20;
static STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "the a an is was and of in out on into as at with by how what where when why who does do which are should can could for to from it its using used between while this that be through after before then each all both would need during them their there one"
        .split_ascii_whitespace()
        .collect()
});

pub(in crate::pipelines::indexed_search) struct Request {
    names: HashSet<String>,
    terms: HashSet<String>,
    dual_route_hits: HashSet<EntityId>,
}

impl Request {
    pub(in crate::pipelines::indexed_search) fn new<'a>(
        routes: &[ResolvedSearchRoute],
        recall: impl Iterator<Item = (&'a EntityId, &'a [SearchRecallTrace])>,
    ) -> Option<Self> {
        let [a, b] = routes else { return None };
        if a.mode == b.mode || a.query != b.query {
            return None;
        }
        let query = &a.query;
        let mut names = HashSet::new();
        let mut terms = HashSet::new();
        for (start, word) in identifiers(query) {
            let end = start + word.len();
            let lowercase = word.to_ascii_lowercase();
            if word.contains('_')
                || word.bytes().skip(1).any(|byte| byte.is_ascii_uppercase())
                || query[end..].trim_start().starts_with('(')
                || (query[..start].ends_with('`') && query[end..].starts_with('`'))
            {
                names.insert(lowercase.clone());
            }
            if word.len() >= 3 && !STOP_WORDS.contains(lowercase.as_str()) {
                terms.insert(lowercase);
            }
        }
        if names.is_empty() {
            return None;
        }
        let dual_route_hits: HashSet<_> = recall
            .filter(|(_, traces)| {
                [ContextRouteMode::Fts, ContextRouteMode::Vector]
                    .into_iter()
                    .all(|mode| {
                        traces.iter().any(|trace| {
                            trace.path == mode
                                && trace.found
                                && trace.rank.is_some_and(|rank| rank <= RECALL_WINDOW)
                        })
                    })
            })
            .map(|(id, _)| id.clone())
            .collect();
        (!dual_route_hits.is_empty()).then_some(Self {
            names,
            terms,
            dual_route_hits,
        })
    }

    pub(super) fn restore<'a>(
        &self,
        ordinary: &[SearchHit],
        selected: &'a mut [SearchHit],
    ) -> Option<&'a SearchHit> {
        let evictable: Vec<_> = selected
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, hit)| {
                hit.rank > 1
                    && hit
                        .graph_evidence
                        .as_ref()
                        .is_some_and(|evidence| !evidence.hops.is_empty())
                    && !contains_hit(ordinary, hit)
                    && selected
                        .iter()
                        .any(|other| other.rank != hit.rank && other.file.id() == hit.file.id())
            })
            .map(|(index, _)| index)
            .collect();
        if evictable.is_empty() {
            return None;
        }
        let candidates: Vec<_> = ordinary
            .iter()
            .enumerate()
            .filter(|(_, hit)| {
                matches!(hit.entity.metadata(), Some(EntityMetadata::Code(code))
                    if code.symbol_name.is_some() && code.symbol_type == Some(SymbolType::Function))
                    && self.dual_route_hits.contains(hit.entity.id())
                    && !contains_hit(selected, hit)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }

        let before: Vec<_> = ordinary.iter().map(|hit| self.evidence(hit)).collect();
        let after: Vec<_> = selected.iter().map(|hit| self.evidence(hit)).collect();
        let ordinary_bytes = ordinary
            .iter()
            .map(|hit| item_bytes(hit, hit.rank))
            .sum::<usize>();
        let selected_bytes = selected
            .iter()
            .map(|hit| item_bytes(hit, hit.rank))
            .sum::<usize>();
        let budget = ordinary_bytes.max(selected_bytes);
        for (source, candidate) in candidates {
            let evidence = &before[source];
            let adds_unique_operation = evidence.operations.iter().any(|operation| {
                !after
                    .iter()
                    .any(|other| other.operations.contains(operation))
                    && !before.iter().enumerate().any(|(index, other)| {
                        index != source && other.operations.contains(operation)
                    })
            });
            if !adds_unique_operation {
                continue;
            }
            for &victim in &evictable {
                let rank = selected[victim].rank;
                if selected_bytes - item_bytes(&selected[victim], rank)
                    + item_bytes(candidate, rank)
                    > budget
                    || !after[victim].preserved_by(
                        std::iter::once(evidence).chain(
                            after
                                .iter()
                                .enumerate()
                                .filter_map(|(index, other)| (index != victim).then_some(other)),
                        ),
                    )
                {
                    continue;
                }
                let mut hit = candidate.clone();
                hit.rank = rank;
                if let Some(ranking) = hit.trace.as_mut().and_then(|trace| trace.ranking.as_mut()) {
                    ranking.rank = rank;
                    ranking.policy.push_str("+hybrid_evidence_guard");
                }
                selected[victim] = hit;
                return Some(&selected[victim]);
            }
        }
        None
    }

    fn evidence(&self, hit: &SearchHit) -> Evidence {
        let Content::Code(source) = hit.entity.content() else {
            return Evidence::default();
        };
        let mut terms = HashSet::new();
        let mut has_state_name = false;
        for (_, word) in identifiers(source) {
            let lowercase = if word.bytes().any(|byte| byte.is_ascii_uppercase()) {
                Cow::Owned(word.to_ascii_lowercase())
            } else {
                Cow::Borrowed(word)
            };
            has_state_name |= self.names.contains(lowercase.as_ref());
            if let Some(term) = self.terms.get(lowercase.as_ref()) {
                terms.insert(term.clone());
            }
        }
        let path = hit.file.relative_path().as_path();
        let operations = if has_state_name {
            path.file_name().map_or_else(HashSet::new, |name| {
                FileFormat::from_file_name(name)
                    .into_iter()
                    .find(|&format| crate::extraction::code_grammar(format, path).is_some())
                    .map_or_else(HashSet::new, |format| {
                        operation_signatures(format, path, source, &self.names)
                    })
            })
        } else {
            HashSet::new()
        };
        Evidence { terms, operations }
    }
}

fn contains_hit(hits: &[SearchHit], target: &SearchHit) -> bool {
    hits.iter().any(|hit| {
        hit.file.id() == target.file.id()
            && hit.entity.source_range() == target.entity.source_range()
    })
}

// Count plain compact Top-K items, including the graph provenance line.
fn item_bytes(hit: &SearchHit, rank: usize) -> usize {
    rendered_item_bytes(hit, rank)
        + hit
            .graph_evidence
            .as_ref()
            .and_then(|evidence| evidence.compact_label())
            .map_or(0, |label| "via: \n".len() + label.len())
}

#[derive(Default)]
struct Evidence {
    terms: HashSet<String>,
    operations: HashSet<(String, Operation)>,
}

impl Evidence {
    fn preserved_by<'a>(&self, survivors: impl Iterator<Item = &'a Self> + Clone) -> bool {
        self.terms
            .iter()
            .all(|term| survivors.clone().any(|hit| hit.terms.contains(term)))
            && self
                .operations
                .iter()
                .all(|op| survivors.clone().any(|hit| hit.operations.contains(op)))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Operation {
    Initialize,
    Update,
    Delete,
}

fn identifiers(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, _) = chars.find(|(_, ch)| ch.is_ascii_alphabetic() || *ch == '_')?;
        while chars
            .next_if(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '_')
            .is_some()
        {}
        let end = chars.peek().map_or(text.len(), |(index, _)| *index);
        Some((start, &text[start..end]))
    })
}

fn operation_signatures(
    format: FileFormat,
    path: &Path,
    source: &str,
    names: &HashSet<String>,
) -> HashSet<(String, Operation)> {
    let Some(language) = crate::extraction::code_grammar(format, path) else {
        return HashSet::new();
    };
    let mut parser = Parser::new();
    let Ok(()) = parser.set_language(&language) else {
        return HashSet::new();
    };
    let Some(tree) = parser.parse(source, None) else {
        return HashSet::new();
    };
    let mut operations = HashSet::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        pending.extend(node.named_children(&mut node.walk()));
        if !node.is_error() && !node.is_missing() {
            collect_operation(node, format, source.as_bytes(), names, &mut operations);
        }
    }
    operations
}

fn collect_operation(
    node: Node<'_>,
    format: FileFormat,
    source: &[u8],
    names: &HashSet<String>,
    operations: &mut HashSet<(String, Operation)>,
) {
    use Operation::{Delete, Initialize, Update};
    let (target, operation) = match node.kind() {
        "assignment"
        | "assignment_expression"
        | "assignment_statement"
        | "augmented_assignment"
        | "augmented_assignment_expression"
        | "update_expression"
        | "inc_statement"
        | "dec_statement" => (
            node.child_by_field_name("left")
                .or_else(|| node.child_by_field_name("argument"))
                .or_else(|| node.named_child(0)),
            Update,
        ),
        "pair"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "object")
                && node.child_by_field_name("value").is_some() =>
        {
            (node.child_by_field_name("key"), Initialize)
        }
        "keyed_element"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "literal_value") =>
        {
            (
                node.child_by_field_name("key")
                    .or_else(|| node.named_child(0)),
                Initialize,
            )
        }
        "call_expression"
            if format == FileFormat::Go
                && node.child_by_field_name("function").is_some_and(|func| {
                    func.kind() == "identifier" && func.utf8_text(source) == Ok("delete")
                }) =>
        {
            (
                node.child_by_field_name("arguments")
                    .filter(|args| args.named_child_count() == 2)
                    .and_then(|args| args.named_child(0)),
                Delete,
            )
        }
        "unary_expression"
            if node
                .child_by_field_name("operator")
                .is_some_and(|op| op.kind() == "delete") =>
        {
            (node.child_by_field_name("argument"), Delete)
        }
        "delete_statement" => {
            for target in node.named_children(&mut node.walk()) {
                collect_target(target, Delete, source, names, operations);
            }
            return;
        }
        _ => return,
    };
    if let Some(target) = target {
        collect_target(target, operation, source, names, operations);
    }
}

fn collect_target(
    target: Node<'_>,
    operation: Operation,
    source: &[u8],
    names: &HashSet<String>,
    operations: &mut HashSet<(String, Operation)>,
) {
    let child = match target.kind() {
        "identifier"
        | "property_identifier"
        | "field_identifier"
        | "shorthand_property_identifier_pattern" => {
            if let Ok(name) = target.utf8_text(source) {
                let name = name.to_ascii_lowercase();
                if names.contains(&name) {
                    operations.insert((name, operation));
                }
            }
            return;
        }
        "attribute"
        | "member_expression"
        | "selector_expression"
        | "field_expression"
        | "field_access" => ["property", "field", "attribute"]
            .into_iter()
            .find_map(|field| target.child_by_field_name(field))
            .or_else(|| target.named_children(&mut target.walk()).last()),
        "subscript" | "subscript_expression" | "index_expression" | "element_access_expression" => {
            ["operand", "object", "value"]
                .into_iter()
                .find_map(|field| target.child_by_field_name(field))
                .or_else(|| target.named_child(0))
        }
        "expression_list" | "pattern_list" | "tuple_pattern" | "list_pattern"
        | "literal_element" => {
            for child in target.named_children(&mut target.walk()) {
                collect_target(child, operation, source, names, operations);
            }
            return;
        }
        _ => return,
    };
    if let Some(child) = child {
        collect_target(child, operation, source, names, operations);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_tracks_deletion_and_writes_without_counting_lookups() {
        let names = HashSet::from(["cache".to_owned(), "other".to_owned()]);
        let source = "package p\nfunc reset() {\n delete(s.cache, id)\n s.cache[id] = value\n v := s.other[id]\n}";
        assert_eq!(
            operation_signatures(FileFormat::Go, Path::new("cache.go"), source, &names),
            HashSet::from([
                ("cache".to_owned(), Operation::Delete),
                ("cache".to_owned(), Operation::Update)
            ]),
        );
    }

    #[test]
    fn typescript_distinguishes_object_initializers_from_type_fields_and_reads() {
        let names = HashSet::from(["currentid".to_owned(), "otherid".to_owned()]);
        let source = "type State = { otherId: number };\nfunction make() {\n const s = { currentId: 0 };\n return { s, value: old.otherId };\n}";
        assert_eq!(
            operation_signatures(
                FileFormat::TypeScript,
                Path::new("state.ts"),
                source,
                &names
            ),
            HashSet::from([("currentid".to_owned(), Operation::Initialize)]),
        );
    }
}

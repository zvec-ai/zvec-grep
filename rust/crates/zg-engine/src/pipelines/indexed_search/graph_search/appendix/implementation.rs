use std::{ops::Range, path::Path};

use tree_sitter::{Language, Node, Parser};

use crate::{
    EngineResult,
    api::context::result::{ContentRange, GraphEvidence},
    domain::{Content, Direction, EdgeProvenance, Entity, FileId, GraphEdgeKind},
    pipelines::indexed_search::{
        ranking::QueryFeatures,
        storage::{SearchSnapshotVisitor, SearchStorage},
    },
    storage::ReadView,
};

use super::super::ExpandedHop;
use super::{
    MAX_BYTES, MAX_ITEM_BYTES, MAX_ITEMS, MAX_PER_FILE, SearchAppendix, Selection, candidate_trace,
    fallback::calculation_focus, project_rows,
};

const MAX_CALLER_BYTES: usize = 1536;
const MAX_INCOMING_CALLS: usize = 8;

pub(super) struct Candidate<'a> {
    pub(super) entity: &'a Entity,
    pub(super) path: &'a Path,
    pub(super) hop: &'a ExpandedHop,
    pub(super) in_pool: bool,
    pub(super) evidence: GraphEvidence,
}

pub(super) struct Shown<'a> {
    pub(super) entity: &'a Entity,
    pub(super) start: u64,
    pub(super) end: u64,
}

pub(super) fn append(
    shown: &[Shown<'_>],
    candidates: &[Candidate<'_>],
    query: &QueryFeatures,
    storage: &dyn SearchStorage,
    selection: &mut Selection<'_>,
    output: &mut SearchAppendix,
) {
    if selection.count >= MAX_ITEMS {
        return;
    }
    let budget = (MAX_BYTES - output.text.len()).min(MAX_ITEM_BYTES);
    for shown in shown {
        let file = shown.entity.file_id();
        if selection.files.get(&file).copied().unwrap_or(0) >= MAX_PER_FILE {
            continue;
        }
        let mut matching = candidates.iter().filter(|candidate| {
            &candidate.hop.from_id == shown.entity.id() && candidate.entity.file_id() == file
        });
        let Some(candidate) = matching.next() else {
            continue;
        };
        if matching.next().is_some() || !visible_forwarding_call(shown, candidate) {
            continue;
        }
        let Some(focus) = calculation_focus(candidate.entity, query) else {
            continue;
        };
        let mut evidence = candidate.evidence.clone();
        let Some(call) = evidence.hops.pop() else {
            continue;
        };
        evidence.hops = vec![call];
        evidence.pattern = "forwarded_implementation".into();
        let projection = project_rows(
            candidate.entity,
            candidate.path,
            Some(&evidence),
            budget,
            Some((focus, 4)),
        )
        .or_else(|| {
            project_rows(
                candidate.entity,
                candidate.path,
                Some(&evidence),
                budget,
                Some((focus, 0)),
            )
        });
        let Some(projection) = projection.filter(|p| !selection.covers(file, p)) else {
            continue;
        };

        let mut corroboration = Corroboration {
            candidate,
            file,
            confirmed: false,
        };
        match storage.visit_snapshot(true, &mut corroboration) {
            Ok(true) if corroboration.confirmed => {}
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(%error, "Could not verify appendix implementation");
                continue;
            }
        }
        if !output.loaded_pool_sha256.is_empty() {
            output.candidates.push(candidate_trace(
                candidate.entity,
                candidate.path,
                candidate.in_pool,
                evidence.graph_score,
                "shown",
                vec![EdgeProvenance::FileLocal.as_str().into()],
                Some(evidence),
            ));
        }
        selection.push(file, &projection, output);
        return;
    }
}

struct Corroboration<'a> {
    candidate: &'a Candidate<'a>,
    file: FileId,
    confirmed: bool,
}

impl SearchSnapshotVisitor for Corroboration<'_> {
    fn visit(&mut self, view: &ReadView<'_>) -> EngineResult<()> {
        let hop = self.candidate.hop;
        let edges = view.neighborhood_paged(
            hop.to_id.as_str(),
            Direction::In,
            &[GraphEdgeKind::Calls],
            0,
            MAX_INCOMING_CALLS,
        )?;
        let mut has_forwarder = false;
        let mut other_callers = Vec::new();
        for entry in edges {
            let edge = entry.edge;
            if edge.provenance != EdgeProvenance::FileLocal || edge.line.is_none() {
                continue;
            }
            if edge.source == hop.from_id.as_str() {
                has_forwarder |= edge.line == hop.call_line;
            } else if edge.source != hop.to_id.as_str() {
                other_callers.push(crate::domain::EntityId::from_string(edge.source));
            }
        }
        if has_forwarder && !other_callers.is_empty() {
            self.confirmed = view
                .visible_endpoint_files(&other_callers)?
                .values()
                .any(|file| file.id() == self.file);
        }
        Ok(())
    }
}

fn visible_forwarding_call(shown: &Shown<'_>, candidate: &Candidate<'_>) -> bool {
    let Content::Code(source) = shown.entity.content() else {
        return false;
    };
    let range = ContentRange::from_entity(shown.entity);
    let (Some(first_line), Some(offset), Some(call_line), Some(hop)) = (
        range.start_line(),
        range.start_byte_offset(),
        candidate.hop.call_line,
        candidate.evidence.hops.last(),
    ) else {
        return false;
    };
    let Some((line, name)) = forwarding_call(source, candidate.path, &hop.to_symbol) else {
        return false;
    };
    first_line + line == call_line
        && offset as u64 + name.start as u64 >= shown.start
        && offset as u64 + name.end as u64 <= shown.end
}

/// Confirm a direct returned call, optionally preceded by simple early-return guards.
/// Unsupported syntax or argument computations are left to the ordinary appendix.
fn forwarding_call(source: &str, path: &Path, target: &str) -> Option<(usize, Range<usize>)> {
    if source.len() > MAX_CALLER_BYTES {
        return None;
    }
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let language: Language = match extension.as_str() {
        "c" => tree_sitter_c::LANGUAGE.into(),
        "cc" | "cpp" | "cxx" | "hpp" => tree_sitter_cpp::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let function = only_statement(root)?;
    if function.kind() != "function_definition" {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let mut statements = body
        .named_children(&mut cursor)
        .filter(|node| !node.is_extra());
    let mut tail = statements.next()?;
    for next in statements {
        if !early_return_guard(tail) {
            return None;
        }
        tail = next;
    }
    if tail.kind() != "return_statement" {
        return None;
    }
    let call = only_statement(tail)?;
    if !matches!(call.kind(), "call_expression" | "call") {
        return None;
    }
    let name = call.child_by_field_name("function")?;
    let arguments = call.child_by_field_name("arguments")?;
    if name.kind() != "identifier" || name.utf8_text(source.as_bytes()).ok()? != target {
        return None;
    }
    let mut cursor = arguments.walk();
    arguments
        .named_children(&mut cursor)
        .filter(|node| !node.is_extra())
        .all(passive_value)
        .then(|| (name.start_position().row, name.byte_range()))
}

fn only_statement(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    let mut children = node
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra());
    let only = children.next()?;
    children.next().is_none().then_some(only)
}

fn early_return_guard(node: Node<'_>) -> bool {
    if node.kind() != "if_statement" || node.child_by_field_name("alternative").is_some() {
        return false;
    }
    let Some(condition) = node.child_by_field_name("condition") else {
        return false;
    };
    let Some(mut branch) = node.child_by_field_name("consequence") else {
        return false;
    };
    if matches!(branch.kind(), "compound_statement" | "block") {
        let Some(statement) = only_statement(branch) else {
            return false;
        };
        branch = statement;
    }
    passive_condition(condition)
        && branch.kind() == "return_statement"
        && only_statement(branch).is_some_and(|value| {
            matches!(
                value.kind(),
                "number_literal" | "integer" | "null" | "none" | "true" | "false"
            )
        })
}

fn passive_condition(node: Node<'_>) -> bool {
    if matches!(
        node.kind(),
        "parenthesized_expression" | "binary_expression" | "comparison_operator"
    ) {
        let mut cursor = node.walk();
        node.named_children(&mut cursor).all(passive_condition)
    } else {
        passive_value(node)
    }
}

fn passive_value(node: Node<'_>) -> bool {
    match node.kind() {
        "identifier" | "field_identifier" | "number_literal" | "integer" | "null" | "nullptr"
        | "none" | "true" | "false" => true,
        "cast_expression" => node.child_by_field_name("value").is_some_and(passive_value),
        "parenthesized_expression" | "field_expression" | "attribute" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor).all(passive_value)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_transparent_forwarder_has_a_visible_call_site() {
        let source = "\
int entry(state *ctx, int input) {
    if (ctx == NULL) { return 1; }
    return calculate(input, ctx->offset, (double *)ctx->scratch);
}";
        let (line, name) = forwarding_call(source, Path::new("engine.c"), "calculate").unwrap();
        assert_eq!(line, 2);
        assert_eq!(&source[name], "calculate");
        let source =
            "def entry(x):\n    if x is None:\n        return 1\n    return calculate(x)\n";
        assert_eq!(
            forwarding_call(source, Path::new("engine.py"), "calculate")
                .unwrap()
                .0,
            3
        );
    }

    #[test]
    fn meaningful_work_or_ambiguous_dispatch_stays_at_the_caller() {
        for source in [
            "int entry(int x) { return calculate(x + 1); }",
            "int entry(int x) { return calculate(x) + 1; }",
            "int entry(int x) { adjust(&x); return calculate(x); }",
            "int entry(int x) { if (x) return alternate(x); return calculate(x); }",
            "int entry(int x) { if (check(x)) return 1; return calculate(x); }",
            "int entry(int x) { return (*calculate)(x); }",
        ] {
            assert!(
                forwarding_call(source, Path::new("engine.c"), "calculate").is_none(),
                "{source}"
            );
        }
    }
}

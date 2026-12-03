//! Replace one rendered Python declaration with source supported by a resolved call.
use super::super::blocked_by_test_barrier;
use super::{
    MAX_ITEM_BYTES, MAX_LINES, MAX_PER_FILE, Projection, Selection, project_limited_rows,
    projection_label,
};
use crate::{
    EngineResult,
    api::context::{options::QueryFilter, result::ContentRange},
    domain::{Content, Direction, Entity, EntityId, EntityMetadata, GraphEdgeKind},
    pipelines::indexed_search::{
        graph_search::display_symbol_name,
        pipeline::{ResolvedSearchRoute, SearchHit},
        storage::SearchSnapshotVisitor,
    },
    storage::{
        ReadView,
        types::{StorageSearchFilter, StoredEntity},
    },
};
use std::{collections::HashSet, ops::Range, path::Path};
use tree_sitter::{Node, Parser, Tree};

pub(super) struct Slot<'a> {
    pub entity: &'a Entity,
    pub origin: Option<String>,
    pub range: Range<usize>,
}

pub(super) struct Lookup<'a, 's> {
    pub slots: &'a [Slot<'a>],
    pub primary: &'a [SearchHit],
    pub overrides: crate::pipelines::indexed_search::ranking::Roles,
    pub selection: &'a Selection<'s>,
    pub routes: &'a [ResolvedSearchRoute],
    pub filter: &'a QueryFilter,
    pub storage_filter: Option<&'a StorageSearchFilter>,
    pub root: &'a Path,
    pub replacement: Option<(&'a Slot<'a>, StoredEntity, Projection)>,
}

fn code(entity: &Entity) -> Option<&str> {
    match entity.content() {
        Content::Code(s) => Some(s),
        _ => None,
    }
}

fn method(entity: &Entity) -> Option<(&str, &str)> {
    let EntityMetadata::Code(meta) = entity.metadata()? else {
        return None;
    };
    Some((meta.scope.as_deref()?, meta.symbol_name.as_deref()?))
}

fn parse(source: &str) -> Option<Tree> {
    if source.len() > 32 * 1024 {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

fn children(n: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..n.named_child_count())
        .filter_map(move |i| n.named_child(u32::try_from(i).ok()?))
        .filter(|c| !c.is_extra())
}

fn definition(tree: &Tree) -> Option<Node<'_>> {
    let mut roots = children(tree.root_node());
    let mut f = roots.next()?;
    if roots.next().is_some() {
        return None;
    }
    if f.kind() == "decorated_definition" {
        f = f.child_by_field_name("definition")?;
    }
    (f.kind() == "function_definition").then_some(f)
}

fn body(tree: &Tree) -> Option<Node<'_>> {
    definition(tree)?.child_by_field_name("body")
}

fn text<'a>(n: Node<'_>, source: &'a str) -> &'a str {
    &source[n.byte_range()]
}

fn empty_method(s: &str) -> bool {
    if s.len() > 4096 || !s.contains("NotImplementedError") {
        return false;
    }
    let Some(tree) = parse(s) else { return false };
    let Some(b) = body(&tree) else { return false };
    let mut stmts = children(b).skip_while(|n| {
        n.kind() == "expression_statement" && n.named_child(0).is_some_and(|x| x.kind() == "string")
    });
    let Some(raise) = stmts.next() else {
        return false;
    };
    stmts.next().is_none()
        && raise.kind() == "raise_statement"
        && raise
            .named_child(0)
            .is_some_and(|x| matches!(text(x, s), "NotImplementedError" | "NotImplementedError()"))
}

pub(super) fn is_stub(entity: &Entity) -> bool {
    method(entity).is_some() && code(entity).is_some_and(empty_method)
}

/// Only examine this method's own statements, excluding nested declarations.
fn descend<'a>(n: Node<'a>, f: &mut impl FnMut(Node<'a>)) {
    if matches!(
        n.kind(),
        "class_definition" | "function_definition" | "lambda" | "decorated_definition"
    ) {
        return;
    }
    f(n);
    for child in children(n) {
        descend(child, f);
    }
}

fn calls_self(n: Node<'_>, s: &str, name: &str) -> bool {
    n.kind() == "call"
        && n.child_by_field_name("function").is_some_and(|attr| {
            attr.kind() == "attribute"
                && attr
                    .child_by_field_name("object")
                    .is_some_and(|x| text(x, s) == "self")
                && attr
                    .child_by_field_name("attribute")
                    .is_some_and(|x| text(x, s) == name)
        })
}

fn fixed_options(s: &str, method: &str, line: usize) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(tree) = parse(s)
        && let Some(b) = body(&tree)
    {
        descend(b, &mut |n| {
            if n.start_position().row == line
                && calls_self(n, s, method)
                && let Some(args) = n.child_by_field_name("arguments")
            {
                for kw in children(args).filter(|a| a.kind() == "keyword_argument") {
                    if let (Some(key), Some(value)) = (
                        kw.child_by_field_name("name"),
                        kw.child_by_field_name("value"),
                    ) && matches!(
                        value.kind(),
                        "true" | "false" | "none" | "integer" | "float"
                    ) {
                        keys.push(text(key, s).to_owned());
                    }
                }
            }
        });
    }
    keys
}

fn condition(s: &str, options: &[String]) -> Option<(usize, usize)> {
    let tree = parse(s)?;
    let function = definition(&tree)?;
    let mut parameters = HashSet::new();
    for node in children(function.child_by_field_name("parameters")?) {
        if node.kind() == "positional_separator" {
            parameters.clear();
        }
        let name = match node.kind() {
            "identifier" => Some(node),
            "default_parameter" | "typed_default_parameter" => node.child_by_field_name("name"),
            "typed_parameter" => node
                .named_child(0)
                .filter(|child| child.kind() == "identifier"),
            _ => None,
        };
        if let Some(name) = name
            .map(|name| text(name, s))
            .filter(|name| options.iter().any(|key| key == name))
        {
            parameters.insert(name);
        }
    }
    if parameters.is_empty() {
        return None;
    }
    let mut best = None;
    descend(function.child_by_field_name("body")?, &mut |n| {
        if matches!(n.kind(), "if_statement" | "elif_clause")
            && let Some(mut test) = n.child_by_field_name("condition")
        {
            // Charge the predicate itself. Outer grouping can start several comment
            // lines before the first operand and end on a line containing only "):".
            while test.kind() == "parenthesized_expression" {
                let Some(inner) = children(test).next() else {
                    return;
                };
                test = inner;
            }
            let mut hits = HashSet::new();
            parameter_reads(test, s, &parameters, &mut hits);
            if !hits.is_empty() && best.is_none_or(|(prev, _, _)| hits.len() > prev) {
                best = Some((
                    hits.len(),
                    test.start_position().row,
                    test.end_position().row,
                ));
            }
        }
    });
    best.map(|(_, lo, hi)| (lo, hi))
}

fn parameter_reads<'s>(
    node: Node<'_>,
    source: &'s str,
    parameters: &HashSet<&str>,
    hits: &mut HashSet<&'s str>,
) {
    match node.kind() {
        "lambda"
        | "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension"
        | "generator_expression" => return,
        "identifier" => {
            let name = text(node, source);
            if parameters.contains(name) {
                hits.insert(name);
            }
        }
        _ => {}
    }
    // Attribute names and keyword labels are not reads of a local parameter.
    let non_read = match node.kind() {
        "attribute" => node.child_by_field_name("attribute"),
        "keyword_argument" | "named_expression" => node.child_by_field_name("name"),
        _ => None,
    };
    for child in children(node).filter(|child| Some(*child) != non_read) {
        parameter_reads(child, source, parameters, hits);
    }
}

fn consumed_return(s: &str, method: &str, line: usize) -> Option<(usize, usize)> {
    let tree = parse(s)?;
    let stmts: Vec<_> = children(body(&tree)?).collect();
    for pair in stmts.windows(2) {
        let Some(assign) = pair[0].named_child(0).filter(|a| a.kind() == "assignment") else {
            continue;
        };
        let (Some(lhs), Some(rhs)) = (
            assign.child_by_field_name("left"),
            assign.child_by_field_name("right"),
        ) else {
            continue;
        };
        if lhs.kind() != "identifier"
            || rhs.start_position().row != line
            || !calls_self(rhs, s, method)
        {
            continue;
        }
        let mut used = false;
        descend(pair[1], &mut |n| {
            if n.kind() == "identifier"
                && text(n, s) == text(lhs, s)
                && !n.parent().is_some_and(|p| {
                    p.child_by_field_name("left") == Some(n)
                        || p.child_by_field_name("attribute") == Some(n)
                        || p.child_by_field_name("name") == Some(n)
                })
            {
                used = true;
            }
        });
        if used {
            return Some((pair[0].start_position().row, pair[1].end_position().row));
        }
    }
    None
}

fn fetch(view: &ReadView<'_>, id: &str) -> EngineResult<Option<StoredEntity>> {
    let id = EntityId::from_string(id.to_owned());
    Ok(view
        .fetch_stored_entities(std::slice::from_ref(&id))?
        .remove(&id))
}

fn parent(view: &ReadView<'_>, id: &str) -> EngineResult<Option<String>> {
    let edges = view.neighborhood_paged(id, Direction::In, &[GraphEdgeKind::Contains], 0, 2)?;
    Ok(match edges.as_slice() {
        [e] => Some(e.edge.source.clone()),
        _ => None,
    })
}

fn concrete(view: &ReadView<'_>, stub: &Entity, name: &str) -> EngineResult<Option<StoredEntity>> {
    let Some(owner) = parent(view, stub.id().as_str())? else {
        return Ok(None);
    };
    let subs = view.neighborhood_paged(&owner, Direction::In, &[GraphEdgeKind::Extends], 0, 2)?;
    let [implementation] = subs.as_slice() else {
        return Ok(None);
    };
    let child = EntityId::from_string(implementation.edge.source.clone());
    let Some(file) = view
        .visible_endpoint_files(std::slice::from_ref(&child))?
        .remove(&child)
    else {
        return Ok(None);
    };
    let filter = StorageSearchFilter {
        file_ids: Some(vec![file.id()]),
        ..Default::default()
    };
    let ids = view.find_symbol_entity_ids(name, Some(&filter))?;
    if ids.len() > 32 {
        return Ok(None);
    }
    let mut members = Vec::new();
    for id in ids {
        if parent(view, id.as_str())?.as_deref() == Some(child.as_str()) {
            members.push(id);
        }
    }
    let [id] = members.as_slice() else {
        return Ok(None);
    };
    fetch(view, id.as_str())
}

impl<'a> Lookup<'a, '_> {
    fn choose(
        &mut self,
        slot: &'a Slot<'a>,
        target: StoredEntity,
        rows: (usize, usize),
        via: &str,
    ) -> bool {
        let path = target.file.relative_path().as_path();
        let file = target.file.id();
        if rows.1 < rows.0
            || rows.1 - rows.0 >= MAX_LINES
            || (file != slot.entity.file_id()
                && self.selection.files.get(&file).copied().unwrap_or(0) >= MAX_PER_FILE)
            || blocked_by_test_barrier(path, self.overrides, false)
        {
            return false;
        }
        let budget = slot.range.len().min(MAX_ITEM_BYTES);
        let Some(start) = ContentRange::from_entity(&target.entity).start_line() else {
            return false;
        };
        let Some(via) = projection_label(via) else {
            return false;
        };
        let via = format!("    via: {via}\n");
        let Some(mut p) = project_limited_rows(
            &target.entity,
            path,
            None,
            budget.saturating_sub(via.len()),
            Some((start + rows.0, 0)),
            rows.1 - rows.0 + 1,
        ) else {
            return false;
        };
        if p.last_line != start + rows.1 || self.selection.covers(file, &p) {
            return false;
        }
        let Some(header) = p.text.find('\n') else {
            return false;
        };
        p.text.insert_str(header + 1, &via);
        self.replacement = Some((slot, target, p));
        true
    }

    fn try_override(
        &mut self,
        view: &ReadView<'_>,
        slot: &'a Slot<'a>,
        name: &str,
    ) -> EngineResult<bool> {
        let Some(origin) = slot.origin.as_deref().and_then(|s| s.rsplit('.').next()) else {
            return Ok(false);
        };
        for entry in self.primary.iter().take(20) {
            let e = &entry.entity;
            let Some((scope, entry_name)) = method(e) else {
                continue;
            };
            if entry_name != origin {
                continue;
            }
            let Some(s) = code(e) else { continue };
            let Some(start) = ContentRange::from_entity(e).start_line() else {
                continue;
            };
            let calls = view.neighborhood_paged(
                e.id().as_str(),
                Direction::Out,
                &[GraphEdgeKind::Calls],
                0,
                16,
            )?;
            for call in calls {
                if call
                    .edge
                    .metadata
                    .get("rawText")
                    .and_then(|v| v.as_str())
                    .is_some_and(|raw| raw.strip_prefix("self.") != Some(name))
                {
                    continue;
                }
                let Some(line) = call.edge.line.and_then(|l| l.checked_sub(start)) else {
                    continue;
                };
                let options = fixed_options(s, name, line);
                if options.is_empty() {
                    continue;
                }
                let Some(base) = fetch(view, &call.edge.target)? else {
                    continue;
                };
                if method(&base.entity) != Some((scope, name))
                    || !is_stub(&base.entity)
                    || base.file.id() != entry.file.id()
                {
                    continue;
                }
                let Some(target) = concrete(view, &base.entity, name)? else {
                    continue;
                };
                let Some(rows) = code(&target.entity).and_then(|s| condition(s, &options)) else {
                    continue;
                };
                let via = format!(
                    "{} -> {} (override)",
                    display_symbol_name(e),
                    display_symbol_name(&target.entity)
                );
                if self.allowed(view, &target)? && self.choose(slot, target, rows, &via) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn allowed(&self, view: &ReadView<'_>, target: &StoredEntity) -> EngineResult<bool> {
        let Some((_, name)) = method(&target.entity) else {
            return Ok(false);
        };
        if self.storage_filter.is_some()
            && !view
                .find_symbol_entity_ids(name, self.storage_filter)?
                .contains(target.entity.id())
        {
            return Ok(false);
        }
        let matcher = crate::file_selection::GlobMatcher::new(self.root, &self.filter.globs)?;
        let types = crate::file_selection::file_types(
            &self.filter.file_types,
            &self.filter.excluded_file_types,
        )?;
        let format =
            crate::pipelines::indexed_search::format_filter::compile_format_filter(self.filter);
        Ok(super::super::expand::file_matches_query_filter(
            self.filter,
            &matcher,
            &types,
            format.as_ref(),
            &target.file,
        ) && (self.filter.symbol_types.is_empty()
            || matches!(target.entity.metadata(),Some(EntityMetadata::Code(m)) if m.symbol_type.is_some_and(|t|self.filter.symbol_types.contains(&t)))))
    }

    fn try_consumer(
        &mut self,
        view: &ReadView<'_>,
        slot: &'a Slot<'a>,
        owner: &str,
        name: &str,
    ) -> EngineResult<bool> {
        let calls = view.neighborhood_paged(
            slot.entity.id().as_str(),
            Direction::In,
            &[GraphEdgeKind::Calls],
            0,
            17,
        )?;
        if calls.len() > 16 {
            return Ok(false);
        }
        let mut choices = Vec::new();
        for call in calls {
            let Some(line) = call.edge.line else { continue };
            let Some(item) = fetch(view, &call.edge.source)? else {
                continue;
            };
            if item.entity.file_id() != slot.entity.file_id() {
                continue;
            }
            let Some((scope, caller)) = method(&item.entity) else {
                continue;
            };
            if scope != owner {
                continue;
            }
            let hits = caller
                .split('_')
                .filter(|part| {
                    part.len() >= 3
                        && self.routes.iter().any(|r| {
                            r.query.split(|c: char| !c.is_alphanumeric()).any(|w| {
                                w.eq_ignore_ascii_case(part)
                                    || w.strip_suffix("ing")
                                        .is_some_and(|w| w.eq_ignore_ascii_case(part))
                            })
                        })
                })
                .count();
            if hits == 0 {
                continue;
            }
            let Some(start) = ContentRange::from_entity(&item.entity).start_line() else {
                continue;
            };
            if let Some(rows) = line
                .checked_sub(start)
                .and_then(|l| consumed_return(code(&item.entity)?, name, l))
            {
                choices.push((hits, item, rows));
            }
        }
        choices.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.entity.id().as_str().cmp(b.1.entity.id().as_str()))
        });
        for (_, item, rows) in choices {
            let via = format!("uses return of {owner}.{name}");
            if self.allowed(view, &item)? && self.choose(slot, item, rows, &via) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl SearchSnapshotVisitor for Lookup<'_, '_> {
    fn visit(&mut self, view: &ReadView<'_>) -> EngineResult<()> {
        for slot in self.slots {
            if let Some((owner, name)) = method(slot.entity)
                && (self.try_override(view, slot, name)?
                    || self.try_consumer(view, slot, owner, name)?)
            {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_only_a_pure_stub_and_show_a_real_use() {
        assert!(empty_method(
            "def load(self):\n    raise NotImplementedError()"
        ));
        assert!(!empty_method(
            "def load(self):\n    if self.ready:\n        raise NotImplementedError()"
        ));
        assert_eq!(
            consumed_return(
                "def draw(self):\n    data = self.load()\n    buf.append(data)",
                "load",
                1
            ),
            Some((1, 2))
        );
        assert!(
            consumed_return(
                "def draw(self):\n    data = self.load()\n    data = other()",
                "load",
                1
            )
            .is_none()
        );
    }

    #[test]
    fn only_a_literal_call_option_selects_a_condition() {
        let options = fixed_options(
            "def run(self):\n    return self.apply(active=True, size=n)",
            "apply",
            1,
        );
        assert_eq!(options, ["active"]);
        assert_eq!(
            condition(
                "def apply(self, active):\n    if (\n        # explanation\n        active and self.ready\n    ):\n        work()",
                &options
            ),
            Some((3, 3))
        );
        assert_eq!(
            condition(
                "def apply(self, active):\n    if (active\n        and self.enabled):\n        work()",
                &options
            ),
            Some((1, 2))
        );
        assert!(
            condition(
                "def apply(self, active):\n    if self.enabled:\n        work()",
                &options
            )
            .is_none()
        );
    }

    #[test]
    fn a_predicate_must_read_the_declared_keyword_parameter() {
        let options = ["active".to_owned()];
        assert_eq!(
            condition(
                "def apply(self, *, active: bool = False):\n    if self.active:\n        return 1\n    if check(active=True):\n        return 2\n    if active:\n        return 3",
                &options
            ),
            Some((5, 5))
        );
        assert_eq!(
            condition(
                "def apply(self):\n    if active:\n        return 1",
                &options
            ),
            None
        );
        assert_eq!(
            condition(
                "def apply(self, active, /):\n    if active:\n        return 1",
                &options
            ),
            None
        );
        assert_eq!(
            condition(
                "def apply(self, active):\n    if any(active for active in values):\n        return 1",
                &options
            ),
            None
        );
    }
}

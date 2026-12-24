//! Extra evidence for source-only queries, collected before the syntax tree is dropped.
use super::{
    CodeEntity, LanguageAdapter, adapter::is_receiver_parameter, graph::java_type_name, text,
};
use crate::domain::{FileFormat, SymbolType};
use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
};
use tree_sitter::Node;

#[derive(Default)]
pub(crate) struct CallFacts {
    // Missing entries use the graph arity. None means that a count cannot prove a match.
    pub arities: HashMap<usize, Option<RangeInclusive<usize>>>,
    pub keyword_calls: HashSet<(usize, usize)>,
    pub java_fields: HashMap<String, HashMap<String, Option<String>>>,
    pub java_inherits: HashSet<String>,
    python_writes: HashMap<String, usize>,
}

impl CallFacts {
    pub(super) fn collect(
        &mut self,
        root: Node<'_>,
        entities: &[CodeEntity<'_>],
        adapter: LanguageAdapter,
        format: FileFormat,
        source: &[u8],
        resolved: &[super::graph::ResolvedNameEdge],
    ) {
        if !matches!(
            format,
            FileFormat::Python | FileFormat::TypeScript | FileFormat::Java
        ) {
            return;
        }
        if format == FileFormat::Python {
            self.python_assignments(root, source);
        }
        for (index, entity) in entities.iter().enumerate() {
            let node = entity.node;
            if format == FileFormat::Java && adapter.is_scope(node) {
                self.java_class(entity, adapter, source);
            }
            if entity.symbol_type == Some(SymbolType::Function)
                && let Some(parameters) = adapter.parameters(node)
            {
                let range = parameter_range(parameters, entity, source);
                if range.is_none() || range != entity.arity.map(|n| n..=n) {
                    self.arities.insert(index, range);
                }
            }
        }
        if format == FileFormat::Python {
            // Only inspect local calls rejected by a zero positional limit.
            for edge in resolved {
                if edge.arity.is_some_and(|n| n > 0)
                    && self.arities.get(&edge.target_index) == Some(&Some(0..=0))
                    && let Some(params) = adapter.parameters(entities[edge.target_index].node)
                    && accepts_keywords(root, edge.line, edge.column, params, source)
                {
                    self.keyword_calls.insert((edge.line, edge.column));
                }
            }
        }
    }

    fn java_class(&mut self, entity: &CodeEntity<'_>, adapter: LanguageAdapter, source: &[u8]) {
        let class = entity.node;
        let (Some(name), Some(body)) = (&entity.name, class.child_by_field_name("body")) else {
            return;
        };
        let scope = entity
            .breadcrumb
            .iter()
            .chain([name])
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(".");
        if class.child_by_field_name("superclass").is_some()
            || class.child_by_field_name("interfaces").is_some()
        {
            self.java_inherits.insert(scope.clone());
        }
        // A field's simple type can refer to a type parameter or a member
        // declared later in the class, shadowing a package-level namesake.
        let mut shadowed = HashSet::new();
        if let Some(params) = class.child_by_field_name("type_parameters") {
            for param in params.named_children(&mut params.walk()) {
                if let Some(id) = param.named_child(0) {
                    shadowed.insert(text(id, source));
                }
            }
        }
        for member in body.named_children(&mut body.walk()) {
            if adapter.is_scope(member)
                && let Some(id) = member.child_by_field_name("name")
            {
                shadowed.insert(text(id, source));
            }
        }
        for node in body
            .named_children(&mut body.walk())
            .filter(|n| n.kind() == "field_declaration")
        {
            let ty = node
                .child_by_field_name("type")
                .and_then(|ty| java_type_name(ty, source))
                .filter(|ty| !shadowed.contains(ty.as_str()));
            let fields = self.java_fields.entry(scope.clone()).or_default();
            for field in node.children_by_field_name("declarator", &mut node.walk()) {
                if let Some(name) = field.child_by_field_name("name") {
                    let bound = ty
                        .clone()
                        .filter(|_| field.child_by_field_name("dimensions").is_none());
                    fields.insert(text(name, source).to_owned(), bound);
                }
            }
        }
    }

    pub(crate) fn python_rebound(&self, name: &str, line: usize) -> bool {
        [name, "*"]
            .iter()
            .any(|key| self.python_writes.get(*key).is_some_and(|&at| at > line))
    }

    fn python_assignments(&mut self, node: Node<'_>, source: &[u8]) {
        match node.kind() {
            "function_definition" | "class_definition" | "lambda" => return,
            "assignment" | "augmented_assignment" => {
                // A type annotation without a value does not bind a name.
                if let Some(value) = node.child_by_field_name("right")
                    && let Some(left) = node.child_by_field_name("left")
                {
                    self.python_target(left, source);
                    self.python_assignments(value, source);
                }
                return;
            }
            "import_statement" | "import_from_statement" => {
                let mut names = Vec::new();
                super::graph::shadowing_names_in_python(node, source, &mut names);
                for name in names {
                    self.python_writes
                        .insert(name, node.start_position().row + 1);
                }
            }
            "wildcard_import" => {
                self.python_writes
                    .insert("*".into(), node.start_position().row + 1);
            }
            _ => {}
        }
        for child in node.named_children(&mut node.walk()) {
            self.python_assignments(child, source);
        }
    }

    fn python_target(&mut self, node: Node<'_>, source: &[u8]) {
        match node.kind() {
            "identifier" => {
                self.python_writes
                    .insert(text(node, source).to_owned(), node.start_position().row + 1);
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
                for target in node.named_children(&mut node.walk()) {
                    self.python_target(target, source);
                }
            }
            _ => {}
        }
    }
}

fn accepts_keywords(
    root: Node<'_>,
    line: usize,
    column: usize,
    params: Node<'_>,
    source: &[u8],
) -> bool {
    let start = tree_sitter::Point::new(line - 1, column);
    let Some(mut node) = root.named_descendant_for_point_range(start, start) else {
        return false;
    };
    while node.kind() != "call" {
        let Some(parent) = node.parent() else {
            return false;
        };
        node = parent;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    args.named_children(&mut args.walk())
        .filter(|arg| arg.kind() != "comment")
        .all(|arg| {
            let Some(name) = arg
                .child_by_field_name("name")
                .filter(|_| arg.kind() == "keyword_argument")
            else {
                return false;
            };
            params.named_children(&mut params.walk()).any(|param| {
                param.kind() == "dictionary_splat_pattern"
                    || param
                        .child_by_field_name("name")
                        .is_some_and(|n| text(n, source) == text(name, source))
            })
        })
}

// A required parameter after a default still fixes the minimum positional count.
fn parameter_range(
    parameters: Node<'_>,
    entity: &CodeEntity<'_>,
    source: &[u8],
) -> Option<RangeInclusive<usize>> {
    let (mut min, mut count) = (0, 0);
    let mut rest = false;
    let mut keyword_only = false;
    for param in parameters.named_children(&mut parameters.walk()) {
        if param.kind().ends_with("comment")
            || (!entity.breadcrumb.is_empty()
                && is_receiver_parameter(entity.language, param, source))
        {
            continue;
        }
        let pattern = match param.kind() {
            "typed_parameter" => param.named_child(0)?,
            "required_parameter" => param.child_by_field_name("pattern")?,
            _ => param,
        };
        match pattern.kind() {
            "positional_separator" | "receiver_parameter" => continue,
            "keyword_separator" => {
                keyword_only = true;
                continue;
            }
            "dictionary_splat_pattern" => break,
            "list_splat_pattern" | "spread_parameter" | "rest_pattern" => {
                // A TypeScript rest tuple can have a fixed length.
                if pattern.kind() == "rest_pattern"
                    && param
                        .child_by_field_name("type")
                        .and_then(|t| t.named_child(0))
                        .is_some_and(|t| t.kind() != "array_type")
                {
                    return None;
                }
                rest = true;
                keyword_only = true;
                continue;
            }
            _ => {}
        }
        let optional = matches!(
            param.kind(),
            "default_parameter" | "typed_default_parameter" | "optional_parameter"
        ) || param.child_by_field_name("value").is_some();
        if keyword_only {
            // Argument counts cannot prove a required keyword was supplied.
            if !optional {
                return None;
            }
            continue;
        }
        count += 1;
        if !optional {
            min = count;
        }
    }
    let max = if rest { usize::MAX } else { count };
    Some(min..=max)
}

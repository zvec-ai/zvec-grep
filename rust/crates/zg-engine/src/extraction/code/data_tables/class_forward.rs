use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

struct Uses<'tree> {
    declaration: Node<'tree>,
    forwarded: bool,
    ambiguous: bool,
}

/// Identify tables whose sole references are direct class attributes. A
/// missing local read may mean another module imports it. Any same-spelling
/// local binding, other reference, or explicitly quoted name keeps the table.
pub(super) fn forwarded<'tree>(
    tables: &[(Node<'tree>, Node<'tree>)],
    root: Node<'tree>,
    source: &str,
) -> HashSet<usize> {
    if tables.is_empty() || root.has_error() {
        return HashSet::new();
    }
    let mut uses = HashMap::new();
    for &(_, name) in tables {
        uses.insert(
            &source[name.byte_range()],
            Uses {
                declaration: name,
                forwarded: false,
                ambiguous: false,
            },
        );
    }
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.kind() == "wildcard_import" {
            return HashSet::new();
        }
        if matches!(node.kind(), "identifier" | "string_content")
            && let Some(usage) = uses.get_mut(&source[node.byte_range()])
            && !usage.ambiguous
            && node != usage.declaration
        {
            if node.kind() == "identifier" && is_class_attribute_input(node) {
                // An earlier class body can read a builtin before this binding exists.
                usage.forwarded |= node.start_byte() > usage.declaration.start_byte();
            } else {
                usage.ambiguous = true;
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return uses
                    .into_values()
                    .filter(|usage| usage.forwarded && !usage.ambiguous)
                    .map(|usage| usage.declaration.id())
                    .collect();
            }
        }
    }
}

fn outside_parentheses(mut node: Node<'_>) -> Node<'_> {
    while let Some(wrapper) = node
        .parent()
        .filter(|n| n.kind() == "parenthesized_expression")
    {
        node = wrapper;
    }
    node
}

fn is_class_attribute_input(name: Node<'_>) -> bool {
    let mut value = outside_parentheses(name);
    if let Some(splat) = value.parent().filter(|p| p.kind() == "dictionary_splat") {
        let Some(dict) = splat.parent().filter(|p| p.kind() == "dictionary") else {
            return false;
        };
        value = outside_parentheses(dict);
    }
    let Some(assignment) = value.parent() else {
        return false;
    };
    if assignment.kind() != "assignment"
        || assignment.child_by_field_name("right") != Some(value)
        || assignment
            .child_by_field_name("left")
            .is_none_or(|left| left.kind() != "identifier")
    {
        return false;
    }
    assignment
        .parent()
        .filter(|n| n.kind() == "expression_statement")
        .and_then(|n| n.parent())
        .filter(|n| n.kind() == "block")
        .and_then(|n| n.parent())
        .is_some_and(|n| n.kind() == "class_definition")
}

//! Conditional-compilation facts shared by the entity, call and binding walks.
use tree_sitter::Node;

/// Activity of a syntax node without assuming a build configuration. Missing
/// symbols remain unknown; every enclosing alternative contributes a condition.
pub(super) fn activity(mut node: Node<'_>, source: &[u8]) -> Option<bool> {
    let mut active = Some(true);
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "preproc_if" | "preproc_elif") {
            let mut branch = parent
                .child_by_field_name("condition")
                .and_then(|test| condition(test, source));
            if parent.child_by_field_name("alternative") == Some(node) {
                branch = branch.map(|value| !value);
            }
            active = match (active, branch) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
        }
        node = parent;
    }
    active
}

pub(super) fn condition(node: Node<'_>, source: &[u8]) -> Option<bool> {
    match node.kind() {
        "boolean_literal" => match node.utf8_text(source).ok()?.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        "parenthesized_expression" => condition(node.named_child(0)?, source),
        "unary_expression" => {
            let op = node
                .child_by_field_name("operator")?
                .utf8_text(source)
                .ok()?;
            let arg = condition(node.child_by_field_name("argument")?, source)?;
            (op == "!").then_some(!arg)
        }
        "binary_expression" => {
            let op = node
                .child_by_field_name("operator")?
                .utf8_text(source)
                .ok()?;
            let left = condition(node.child_by_field_name("left")?, source);
            let right = condition(node.child_by_field_name("right")?, source);
            match op {
                "&&" => match (left, right) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                },
                "||" => match (left, right) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                },
                "==" => Some(left? == right?),
                "!=" => Some(left? != right?),
                _ => None,
            }
        }
        _ => None,
    }
}

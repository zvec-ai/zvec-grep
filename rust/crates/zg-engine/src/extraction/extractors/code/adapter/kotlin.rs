use super::{
    Language, LanguageAdapter, Node, SymbolType, classify_code_node, extract_signature_prefix,
    named_children, text,
};
use crate::domain::Visibility;

pub(super) const ADAPTER: LanguageAdapter = LanguageAdapter {
    kind: Language::Kotlin,
    entity_types: &[
        "class_declaration",
        "object_declaration",
        "companion_object",
        "enum_entry",
        "function_declaration",
        "secondary_constructor",
        "property_declaration",
        "class_parameter",
        "type_alias",
    ],
    scope_types: &[
        "class_declaration",
        "object_declaration",
        "companion_object",
        "enum_entry",
        "function_declaration",
        "secondary_constructor",
        "property_declaration",
    ],
};

pub(crate) fn child<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    node.named_children(&mut node.walk())
        .find(|child| child.kind() == kind)
}

pub(crate) fn has_token(node: Node<'_>, token: &str) -> bool {
    node.children(&mut node.walk())
        .any(|child| child.kind() == token)
}

pub(crate) fn identifier<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    text(node, source).trim_matches('`')
}

pub(crate) fn dotted(node: Node<'_>, source: &[u8]) -> String {
    node.named_children(&mut node.walk())
        .filter(|part| part.kind() == "identifier")
        .map(|part| identifier(part, source))
        .collect::<Vec<_>>()
        .join(".")
}

pub(super) fn should_index(node: Node<'_>) -> bool {
    match node.kind() {
        "class_parameter" => has_token(node, "val") || has_token(node, "var"),
        "property_declaration" => {
            child(node, "variable_declaration").is_some()
                && node.parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "source_file" | "class_body" | "enum_class_body"
                    )
                })
        }
        _ => true,
    }
}

pub(super) fn name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let target = match node.kind() {
        "secondary_constructor" => return Some("constructor".into()),
        "companion_object" if node.child_by_field_name("name").is_none() => {
            return Some("Companion".into());
        }
        "type_alias" => node.child_by_field_name("type")?,
        "property_declaration" => child(child(node, "variable_declaration")?, "identifier")?,
        "class_parameter" | "enum_entry" => child(node, "identifier")?,
        _ => node.child_by_field_name("name")?,
    };
    let name = identifier(target, source);
    (!name.is_empty()).then(|| name.to_owned())
}

pub(super) fn classify(node: Node<'_>) -> Option<SymbolType> {
    match node.kind() {
        "class_declaration" if has_token(node, "interface") => Some(SymbolType::Interface),
        "class_declaration"
            if child(node, "modifiers").is_some_and(|modifiers| {
                modifiers
                    .named_children(&mut modifiers.walk())
                    .any(|m| m.kind() == "class_modifier" && has_token(m, "enum"))
            }) =>
        {
            Some(SymbolType::Enum)
        }
        "object_declaration" | "companion_object" => Some(SymbolType::Class),
        "secondary_constructor" => Some(SymbolType::Function),
        "property_declaration" | "class_parameter" | "enum_entry" => Some(SymbolType::Value),
        _ => classify_code_node(node),
    }
}

pub(crate) fn visibility(node: Node<'_>) -> Visibility {
    let modifier = child(node, "modifiers").and_then(|m| child(m, "visibility_modifier"));
    match modifier.and_then(|m| m.child(0)).map(|token| token.kind()) {
        Some("private") => Visibility::Private,
        Some("protected") => Visibility::Protected,
        Some("internal") => Visibility::Internal,
        _ => Visibility::Public,
    }
}

pub(super) fn is_exported(node: Node<'_>) -> bool {
    std::iter::successors(Some(node), Node::parent).all(|ancestor| {
        !matches!(ancestor.kind(), "block" | "lambda_literal")
            && !matches!(
                visibility(ancestor),
                Visibility::Private | Visibility::Protected
            )
    })
}

pub(crate) fn parameters(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "class_declaration" => child(child(node, "primary_constructor")?, "class_parameters"),
        "function_declaration" | "secondary_constructor" => {
            child(node, "function_value_parameters")
        }
        _ => None,
    }
}

pub(super) fn arity(node: Node<'_>) -> Option<usize> {
    Some(
        named_children(parameters(node)?)
            .into_iter()
            .filter(|param| matches!(param.kind(), "parameter" | "class_parameter"))
            .count(),
    )
}

pub(super) fn signature(node: Node<'_>, source: &[u8]) -> Option<String> {
    // Expression bodies, property delegates and accessors are implementations.
    // Only cut at direct children so parameter defaults and type aliases survive.
    let end = node
        .children(&mut node.walk())
        .find(|part| match part.kind() {
            "function_body" | "enum_class_body" | "class_body" | "block" | "getter" | "setter"
            | "property_delegate" => true,
            "=" => node.kind() == "property_declaration",
            ":" => node.kind() == "secondary_constructor",
            _ => false,
        })
        .map_or(node.end_byte(), |body| body.start_byte());
    let prefix = extract_signature_prefix(node, source, end);
    let signature = prefix.trim().trim_end_matches(';').trim_end();
    (!signature.is_empty()).then(|| signature.to_owned())
}

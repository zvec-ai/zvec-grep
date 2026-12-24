//! Kotlin calls and lexical bindings. A class property is a separate symbol
//! but its type is visible throughout the class, including earlier methods.

use super::super::adapter::kotlin::{child, dotted, has_token, identifier, parameters, visibility};
use super::super::adapter::{named_children, text};
use super::{GraphEdgeKind, WalkContext};
use crate::domain::Visibility;
use tree_sitter::Node;

pub(super) fn import(node: Node<'_>, source: &[u8]) -> Option<String> {
    let path = dotted(child(node, "qualified_identifier")?, source);
    if has_token(node, "*") {
        return Some(format!("{path}.*"));
    }
    // Keep the target last so the name index still sees its original tail.
    Some(if let Some(alias) = child(node, "identifier") {
        format!("{}={path}", identifier(alias, source))
    } else {
        path
    })
}

fn type_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let ty = node.named_children(&mut node.walk()).find(|part| {
        matches!(
            part.kind(),
            "user_type" | "nullable_type" | "parenthesized_type" | "function_type"
        )
    })?;
    match ty.kind() {
        "user_type" => {
            let name = dotted(ty, source);
            // A type parameter is not evidence for a concrete workspace type
            // with the same spelling, even when the parameter has a bound.
            let generic = std::iter::successors(Some(node), Node::parent)
                .filter(|ancestor| {
                    matches!(
                        ancestor.kind(),
                        "class_declaration"
                            | "function_declaration"
                            | "property_declaration"
                            | "type_alias"
                    )
                })
                .filter_map(|ancestor| child(ancestor, "type_parameters"))
                .any(|params| {
                    params
                        .named_children(&mut params.walk())
                        .filter_map(|p| child(p, "identifier"))
                        .any(|id| identifier(id, source) == name)
                });
            (!name.is_empty() && !generic).then_some(name)
        }
        "function_type" => None,
        _ => type_name(ty, source),
    }
}

pub(super) fn heritage(node: Node<'_>, owner: usize, source: &[u8], ctx: &mut WalkContext) {
    let Some(bases) = child(node, "delegation_specifiers") else {
        return;
    };
    for spec in named_children(bases) {
        let constructor = child(spec, "constructor_invocation");
        let declaration = constructor
            .or_else(|| child(spec, "explicit_delegation"))
            .unwrap_or(spec);
        if let Some(name) = type_name(declaration, source) {
            let kind = if constructor.is_some() || has_token(node, "interface") {
                GraphEdgeKind::Extends
            } else {
                GraphEdgeKind::Implements
            };
            let start = spec.start_position();
            ctx.add_inheritance_edge(
                kind,
                owner,
                &name,
                Some(text(spec, source)),
                start.row + 1,
                start.column,
            );
        }
    }
}

fn first(node: Node<'_>) -> Option<Node<'_>> {
    node.named_children(&mut node.walk())
        .find(|part| !part.is_extra())
}

// The grammar can parse f<T>(x) as (f < T) > (x). Only recover the
// contiguous call spelling, leaving spaced comparisons alone.
fn generic_target(node: Node<'_>) -> Option<Node<'_>> {
    let left = node.child_by_field_name("left")?;
    let right = node.child_by_field_name("right")?;
    if left.kind() == "binary_expression"
        && right.kind() == "parenthesized_expression"
        && has_token(node, ">")
        && has_token(left, "<")
        && left.end_byte() + 1 == right.start_byte()
    {
        let target = left.child_by_field_name("left")?;
        let argument = left.child_by_field_name("right")?;
        if argument.kind() == "identifier" && target.end_byte() + 1 == argument.start_byte() {
            return Some(target);
        }
    }
    None
}

pub(crate) fn call_target(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "binary_expression" => generic_target(node),
        "call_expression" => {
            let target = first(node)?;
            matches!(target.kind(), "identifier" | "navigation_expression").then_some(target)
        }
        _ => None,
    }
}

fn path(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "this_expression" | "super_expression" => {
            Some(identifier(node, source).to_owned())
        }
        "navigation_expression" => {
            let head = first(node)?;
            let tail = node
                .named_children(&mut node.walk())
                .filter(|n| n.kind() == "identifier")
                .last()?;
            Some(format!(
                "{}.{}",
                path(head, source)?,
                identifier(tail, source)
            ))
        }
        "call_expression" => Some(format!("{}()", path(call_target(node)?, source)?)),
        "parenthesized_expression" => path(first(node)?, source),
        _ => None,
    }
}

pub(super) fn call(node: Node<'_>, owner: usize, source: &[u8], ctx: &mut WalkContext) {
    let Some(target) = call_target(node) else {
        return;
    };
    let raw = text(target, source);
    if raw.len() > 180 {
        return;
    }
    let Some(qualified) = path(target, source) else {
        return;
    };
    let (receiver, name) = qualified
        .rsplit_once('.')
        .map_or((None, qualified.as_str()), |(head, tail)| {
            (Some(head), tail)
        });
    // A trailing lambda can wrap an already complete call. Count it on the
    // inner call once, and still visit calls inside the lambda.
    let trailing = child(node, "annotated_lambda").is_some()
        || node.parent().is_some_and(|p| {
            p.kind() == "call_expression"
                && first(p) == Some(node)
                && child(p, "annotated_lambda").is_some()
        });
    let count = if node.kind() == "binary_expression" {
        1
    } else {
        child(node, "value_arguments").map_or(0, |args| {
            args.named_children(&mut args.walk())
                .filter(|arg| arg.kind() == "value_argument")
                .count()
        })
    };
    let start = node.start_position();
    ctx.add_call_edge(
        owner,
        name,
        receiver,
        Some(raw),
        Some(count + usize::from(trailing)),
        start.row + 1,
        start.column,
    );
}

fn property_type(node: Node<'_>, source: &[u8], ctx: &WalkContext) -> Option<String> {
    let variable = child(node, "variable_declaration")?;
    if has_token(variable, ":") {
        return type_name(variable, source);
    }
    let initializer = child(node, "call_expression")?;
    let ty = path(call_target(initializer)?, source)?;
    // Check the initializer itself. A later binding at the use site cannot
    // change whether this call invoked a local value or a constructor.
    if ctx
        .assignment_scope_end(&ty, initializer.start_byte())
        .is_some()
    {
        return None;
    }
    // A factory result has no syntactic type. Keep a constructor spelling
    // distinct until the resolver can check the actual declaration.
    Some(format!("{ty}()"))
}

fn point(position: tree_sitter::Point) -> (usize, usize) {
    (position.row + 1, position.column)
}

fn local_scope(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), Node::parent).find(|p| {
        matches!(
            p.kind(),
            "block" | "lambda_literal" | "for_statement" | "when_expression" | "catch_block"
        )
    })
}

fn collect_parameter_range(node: Node<'_>, owner: usize, ctx: &mut WalkContext) {
    let Some(params) = parameters(node) else {
        return;
    };
    let mut optional = 0;
    let mut variadic = false;
    for part in params.children(&mut params.walk()) {
        if part.kind() == "=" || (part.kind() == "class_parameter" && has_token(part, "=")) {
            optional += 1;
        }
        if matches!(part.kind(), "parameter_modifiers" | "class_parameter")
            && named_children(part).into_iter().any(|m| {
                has_token(m, "vararg")
                    || (m.kind() == "modifiers"
                        && child(m, "parameter_modifier").is_some_and(|p| has_token(p, "vararg")))
            })
        {
            variadic = true;
        }
    }
    if optional > 0 || variadic {
        let start = node.start_position();
        let key = if variadic { "<vararg>" } else { "<defaults>" };
        ctx.add_declare_binding(
            owner,
            key,
            &optional.to_string(),
            start.row + 1,
            start.column,
            None,
        );
    }
}

fn declaration(root: Node<'_>, owner: usize, source: &[u8], ctx: &mut WalkContext) {
    let start = point(root.start_position());
    let declare = |ctx: &mut WalkContext, name: &str, ty: &str| {
        ctx.add_declare_binding(owner, name, ty, start.0, start.1, None);
    };
    collect_parameter_range(root, owner, ctx);
    // A subclass can use this property from a different file. Resolve the
    // type with the property's imports, including constructor properties.
    let value_type = match root.kind() {
        "property_declaration" => property_type(root, source, ctx),
        "class_parameter" => type_name(root, source),
        _ => None,
    };
    if let Some(ty) = value_type {
        declare(ctx, "<value>", &ty);
    }
    if matches!(root.kind(), "object_declaration" | "companion_object")
        || (root.kind() == "property_declaration" && child(root, "object_literal").is_some())
    {
        declare(ctx, "<object>", "this");
    }
    match visibility(root) {
        Visibility::Protected => declare(ctx, "<visibility>", "protected"),
        Visibility::Private => declare(ctx, "<visibility>", "private"),
        _ => {}
    }
    if root.kind() == "function_declaration" && has_token(root, ".") {
        declare(
            ctx,
            "<extension>",
            type_name(root, source).as_deref().unwrap_or("?"),
        );
    }
}

// A primary parameter without val/var is visible in the constructor,
// property initializers and init blocks, never in ordinary member functions.
fn constructor_parameter(
    root: Node<'_>,
    param: Node<'_>,
    owner: usize,
    name: &str,
    ty: &str,
    ctx: &mut WalkContext,
) {
    let end = child(root, "class_body").map_or(root.end_position(), |body| body.start_position());
    ctx.add_scoped_binding(owner, name, ty, point(param.start_position()), point(end));
    if let Some(body) = child(root, "class_body") {
        for member in named_children(body) {
            if member.kind() == "anonymous_initializer"
                || (member.kind() == "property_declaration" && has_token(member, "="))
            {
                let accessor = member
                    .named_children(&mut member.walk())
                    .find(|n| matches!(n.kind(), "getter" | "setter"));
                let end = point(accessor.map_or(member.end_position(), |n| n.start_position()));
                let end_byte = accessor.map_or(member.end_byte(), |n| n.start_byte());
                ctx.register_binding_scope(name, member.start_byte()..end_byte, Some(end));
                ctx.add_scoped_binding(owner, name, ty, point(member.start_position()), end);
            }
        }
    }
}

// Keep the same lexical range for initializer lookup during extraction and
// for call resolution after reopening the index.
fn scoped_binding(
    node: Node<'_>,
    scope: Node<'_>,
    owner: usize,
    name: &str,
    ty: &str,
    ctx: &mut WalkContext,
) {
    let (byte, start) = if node.kind() == "property_declaration" {
        (node.end_byte(), node.end_position())
    } else {
        (node.start_byte(), node.start_position())
    };
    let end = point(scope.end_position());
    ctx.register_binding_scope(name, byte..scope.end_byte(), Some(end));
    ctx.add_scoped_binding(owner, name, ty, point(start), end);
}

fn property_binding(
    node: Node<'_>,
    owner: usize,
    source: &[u8],
    ctx: &mut WalkContext,
    member_start: Option<(usize, usize)>,
) {
    let Some(id) = child(node, "variable_declaration").and_then(|v| child(v, "identifier")) else {
        return;
    };
    let name = identifier(id, source);
    let ty = property_type(node, source, ctx);
    let ty = ty.as_deref().unwrap_or("?");
    if let Some((line, column)) = member_start {
        let bound = if child(node, "object_literal").is_some() {
            "<object>"
        } else {
            ty
        };
        ctx.add_declare_binding(owner, name, bound, line, column, None);
    } else if let Some(scope) = local_scope(node) {
        scoped_binding(node, scope, owner, name, ty, ctx);
    }
}

pub(super) fn bindings(
    root: Node<'_>,
    owner: usize,
    source: &[u8],
    ctx: &mut WalkContext,
    boundary: Option<&dyn Fn(Node<'_>) -> bool>,
) {
    declaration(root, owner, source, ctx);
    let start = point(root.start_position());
    let declare = |ctx: &mut WalkContext, name: &str, ty: &str| {
        ctx.add_declare_binding(owner, name, ty, start.0, start.1, None);
    };
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let nested_entity = node != root && boundary.is_some_and(|owns| owns(node));
        match node.kind() {
            "lambda_literal" if !has_token(node, "->") => {
                // The lambda's implicit parameter may hide an outer `it`.
                scoped_binding(node, node, owner, "it", "?", ctx);
            }
            "parameter" | "class_parameter" | "catch_block" | "variable_declaration"
                if node.kind() != "variable_declaration"
                    || node
                        .parent()
                        .is_some_and(|p| p.kind() != "property_declaration") =>
            {
                if let Some(id) = child(node, "identifier") {
                    let name = identifier(id, source);
                    let ty = type_name(node, source);
                    let ty = ty.as_deref().unwrap_or("?");
                    if node.kind() == "class_parameter" && nested_entity {
                        ctx.register_binding_scope(
                            name,
                            root.byte_range(),
                            Some(point(root.end_position())),
                        );
                        declare(ctx, name, ty);
                    } else if node.kind() == "class_parameter" && root.kind() == "class_declaration"
                    {
                        constructor_parameter(root, node, owner, name, ty, ctx);
                    } else {
                        let scope = if node.kind() == "catch_block" {
                            node
                        } else {
                            local_scope(node)
                                .filter(|scope| scope.end_byte() <= root.end_byte())
                                .unwrap_or(root)
                        };
                        scoped_binding(node, scope, owner, name, ty, ctx);
                    }
                }
            }
            "property_declaration" if node != root => {
                property_binding(node, owner, source, ctx, nested_entity.then_some(start));
            }
            "companion_object" if nested_entity => {
                let name = node
                    .child_by_field_name("name")
                    .map_or("Companion", |id| identifier(id, source));
                declare(ctx, "<companion>", name);
            }
            "function_declaration" if nested_entity => {
                if let Some(scope) = local_scope(node)
                    && let Some(id) = node.child_by_field_name("name")
                    && node
                        .parent()
                        .is_some_and(|p| matches!(p.kind(), "block" | "lambda_literal"))
                {
                    scoped_binding(node, scope, owner, identifier(id, source), "<local>", ctx);
                }
            }
            _ => {}
        }
        if !nested_entity && node.kind() != "annotation" {
            stack.extend(named_children(node).into_iter().rev());
        }
    }
}

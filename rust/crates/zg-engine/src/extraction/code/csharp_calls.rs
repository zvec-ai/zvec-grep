//! Resolve simple C# receivers from the namespace and declarations visible at a call.

use std::collections::HashMap;

use tree_sitter::{Node, Point};

use super::super::graph::PartitionedGraph;
use super::adapter::text;
use crate::domain::{CSharpReceiver, GraphEdgeKind};

// A name can hide a type even when its own type is unknown (e.g. var).
type Declarations<'s> = HashMap<usize, HashMap<&'s str, Option<&'s str>>>;

pub(super) fn collect_receivers(graph: &mut PartitionedGraph, root: Node<'_>, source: &[u8]) {
    let mut calls = graph
        .pending
        .iter_mut()
        .filter(|call| call.ref_kind == GraphEdgeKind::Calls && call.receiver_name.is_some())
        .peekable();
    if calls.peek().is_none() {
        return;
    }

    let mut declarations = Declarations::new();
    collect_declarations(root, root, source, &mut declarations);
    let mut cursor = root.walk();
    let file_namespace = root
        .named_children(&mut cursor)
        .find(|node| node.kind() == "file_scoped_namespace_declaration")
        .and_then(|node| node.child_by_field_name("name"))
        .map(|name| text(name, source));
    for call in calls {
        let point = Point::new(call.line - 1, call.column);
        let Some(site) = root.descendant_for_point_range(point, point) else {
            continue;
        };
        let Some(receiver) = call.receiver_name.as_deref() else {
            continue;
        };
        // A member chain, a constructor, or a value returned by another call
        // cannot establish a simple type receiver. Check the actual C# syntax.
        let Some(access) = site
            .parent()
            .filter(|parent| parent.kind() == "member_access_expression")
        else {
            continue;
        };
        if site.kind() != "identifier"
            || access.child_by_field_name("expression") != Some(site)
            || text(site, source) != receiver
            || !access.parent().is_some_and(|p| {
                p.kind() == "invocation_expression"
                    && p.child_by_field_name("function") == Some(access)
            })
        {
            continue;
        }
        // Query range variables and pattern designations may introduce several
        // names without explicit types. Leave such call sites to a binder.
        let mut namespaces = Vec::new();
        let mut binding = None;
        for scope in std::iter::successors(Some(access), Node::parent) {
            if scope.kind() == "query_expression" {
                binding = Some(&None);
                break;
            }
            if binding.is_none() {
                binding = declarations
                    .get(&scope.id())
                    .and_then(|names| names.get(receiver));
            }
            if scope.kind() == "namespace_declaration"
                && let Some(name) = scope.child_by_field_name("name")
            {
                namespaces.push(text(name, source));
            }
        }
        let (type_name, instance) = match binding {
            Some(Some(ty)) => (*ty, true),
            Some(None) => continue,
            None => (receiver, false),
        };
        namespaces.extend(file_namespace);
        namespaces.reverse();
        call.csharp_receiver = Some(CSharpReceiver {
            namespace: namespaces.join("."),
            type_name: type_name.to_owned(),
            instance,
        });
    }
}

fn collect_declarations<'s>(
    node: Node<'_>,
    scope: Node<'_>,
    source: &'s [u8],
    declarations: &mut Declarations<'s>,
) {
    let kind = node.kind();
    let is_type = matches!(
        kind,
        "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "enum_declaration"
    );
    let name = match kind {
        "implicit_parameter" => Some(node),
        "foreach_statement" => node.child_by_field_name("left"),
        "parameter"
        | "variable_declarator"
        | "property_declaration"
        | "event_declaration"
        | "type_parameter"
        | "using_directive"
        | "local_function_statement"
        | "declaration_pattern"
        | "declaration_expression"
        | "catch_declaration"
        | "tuple_pattern"
        | "parenthesized_variable_designation" => node.child_by_field_name("name"),
        _ if is_type
            && matches!(
                scope.kind(),
                "class_declaration"
                    | "struct_declaration"
                    | "interface_declaration"
                    | "record_declaration"
            ) =>
        {
            node.child_by_field_name("name")
        }
        _ => None,
    };
    if let Some(name) = name {
        let ty = match kind {
            "parameter"
            | "property_declaration"
            | "catch_declaration"
            | "declaration_expression"
            | "foreach_statement" => node.child_by_field_name("type"),
            "variable_declarator" => node
                .parent()
                .and_then(|parent| parent.child_by_field_name("type")),
            _ => None,
        }
        .and_then(|ty| named_type(ty, source));
        let binding_scope = if kind == "foreach_statement" {
            node
        } else {
            scope
        };
        let names = declarations.entry(binding_scope.id()).or_default();
        names
            .entry(text(name, source).trim_start_matches('@'))
            .and_modify(|previous| {
                if *previous != ty {
                    *previous = None;
                }
            })
            .or_insert(ty);
    }
    let scope = if is_type
        || matches!(
            kind,
            "namespace_declaration"
                | "method_declaration"
                | "constructor_declaration"
                | "local_function_statement"
                | "block"
                | "foreach_statement"
                | "for_statement"
                | "catch_clause"
                | "using_statement"
                | "switch_expression_arm"
                | "query_expression"
                | "lambda_expression"
                | "anonymous_method_expression"
        ) {
        node
    } else {
        scope
    };
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_declarations(child, scope, source, declarations);
    }
}

fn named_type<'s>(ty: Node<'_>, source: &'s [u8]) -> Option<&'s str> {
    let ty = if ty.kind() == "nullable_type" {
        ty.child_by_field_name("type")?
    } else {
        ty
    };
    let spelling = text(ty, source);
    (matches!(ty.kind(), "identifier" | "qualified_name") && !matches!(spelling, "dynamic" | "var"))
        .then_some(spelling)
}

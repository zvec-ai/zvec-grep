//! Conventional Rust file modules share the same path rules during extraction and source lookup.
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

use crate::{EngineError, EngineResult};

/// Collects the module names a Rust file declares, honoring `#[path]` attributes.
/// Inspects the complete parent file because extracted mod items may omit their
/// preceding `#[path]` attributes, which change the file a declaration owns.
///
/// # Errors
/// Returns an internal error when the source cannot be parsed.
///
/// # Panics
/// Panics only when the built-in Rust grammar cannot be registered.
pub fn rust_file_modules(text: &str) -> EngineResult<HashSet<String>> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Rust grammar");
    let tree = parser
        .parse(text, None)
        .ok_or_else(|| EngineError::internal("Rust module parse failed"))?;
    let mut modules = HashSet::new();
    let mut pending = vec![(tree.root_node(), String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        let mut cursor = parent.walk();
        for node in parent.named_children(&mut cursor) {
            if node.kind() != "mod_item" || node.has_error() || has_path_attribute(node, text) {
                continue;
            }
            if let Some(name) = node.child_by_field_name("name") {
                let module = format!("{prefix}{}", &text[name.byte_range()]);
                if let Some(body) = node.child_by_field_name("body") {
                    pending.push((body, format!("{module}::")));
                } else {
                    modules.insert(module);
                }
            }
        }
    }
    Ok(modules)
}

// An inline parent's path also changes the directory of its file modules.
pub fn has_path_override(module: Node<'_>, text: &str) -> bool {
    std::iter::successors(Some(module), Node::parent)
        .any(|node| node.kind() == "mod_item" && has_path_attribute(node, text))
}

fn has_path_attribute(module: Node<'_>, text: &str) -> bool {
    if std::iter::successors(module.prev_named_sibling(), Node::prev_named_sibling)
        .filter(|node| !node.is_extra())
        .take_while(|node| node.kind() == "attribute_item")
        .any(|item| redirects_module(item, text))
    {
        return true;
    }
    // An inline module can also set its directory with #![path] inside the body.
    module.child_by_field_name("body").is_some_and(|body| {
        body.named_children(&mut body.walk())
            .filter(|node| !node.is_extra())
            .take_while(|node| node.kind() == "inner_attribute_item")
            .any(|item| redirects_module(item, text))
    })
}

// A cfg_attr may only add documentation or lint settings. Only a path
// assignment in its attribute list can redirect a conventional file module.
fn redirects_module(item: Node<'_>, text: &str) -> bool {
    let Some(attr) = item
        .named_children(&mut item.walk())
        .find(|node| node.kind() == "attribute")
    else {
        return false;
    };
    let Some(key) = attr.named_child(0) else {
        return false;
    };
    let identifier = |node: Node<'_>| {
        let name = &text[node.byte_range()];
        name.strip_prefix("r#").unwrap_or(name)
    };
    match identifier(key) {
        "path" => true,
        "cfg_attr" => {
            let mut pending = vec![attr];
            while let Some(node) = pending.pop() {
                let mut cursor = node.walk();
                let mut in_attributes = false;
                let mut path = false;
                for child in node.children(&mut cursor).filter(|child| !child.is_extra()) {
                    if child.kind() == "token_tree" && (node == attr || in_attributes) {
                        pending.push(child);
                    }
                    if path && child.kind() == "=" {
                        return true;
                    }
                    in_attributes |= child.kind() == ",";
                    path = in_attributes
                        && child.kind() == "identifier"
                        && identifier(child) == "path";
                }
            }
            false
        }
        _ => false,
    }
}

//! Conventional Rust file modules share the same path rules during extraction and source lookup.
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

use crate::{EngineError, EngineResult};

// Inspect the complete parent file. Extracted mod items may omit their
// preceding #[path] attributes, which change the file that a declaration owns.
pub(crate) fn rust_file_modules(text: &str) -> EngineResult<HashSet<String>> {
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
pub(super) fn has_path_override(module: Node<'_>, text: &str) -> bool {
    std::iter::successors(Some(module), Node::parent)
        .any(|node| node.kind() == "mod_item" && has_path_attribute(node, text))
}

fn has_path_attribute(module: Node<'_>, text: &str) -> bool {
    let mut sibling = module.prev_named_sibling();
    while let Some(item) = sibling {
        match item.kind() {
            "line_comment" | "block_comment" => {}
            "attribute_item" => {
                if item
                    .named_child(0)
                    .is_some_and(|attr| redirects_module(attr, text))
                {
                    return true;
                }
            }
            _ => break,
        }
        sibling = item.prev_named_sibling();
    }
    false
}

// A cfg_attr may only add documentation or lint settings. Only a path
// assignment in its attribute list can redirect a conventional file module.
fn redirects_module(attr: Node<'_>, text: &str) -> bool {
    let Some(key) = attr.named_child(0) else {
        return false;
    };
    match &text[key.byte_range()] {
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
                        && &text[child.byte_range()] == "path";
                }
            }
            false
        }
        _ => false,
    }
}

//! Match Rust file modules from declarations without changing stored lexical scopes.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use tree_sitter::{Node, Parser};

use crate::{
    EngineResult,
    domain::{CodeMetadata, Content, EntityId, FileRecord, Language, SymbolType},
    storage::ReadView,
};

#[derive(Default)]
pub(super) struct RustModules {
    declarations: HashMap<String, Arc<Vec<ModuleDeclaration>>>,
    matches: HashMap<(PathBuf, String), bool>,
    external: HashMap<EntityId, bool>,
}

struct ModuleDeclaration {
    id: EntityId,
    file: FileRecord,
    scope: String,
}

impl RustModules {
    pub(super) fn matches_scope(
        &mut self,
        storage: &ReadView<'_>,
        file: &FileRecord,
        metadata: &CodeMetadata,
        scope: &str,
    ) -> EngineResult<bool> {
        let Some(module) = file_module(metadata, scope) else {
            return Ok(false);
        };
        self.file_matches(storage, file.relative_path().as_path(), module)
    }

    fn file_matches(
        &mut self,
        storage: &ReadView<'_>,
        file: &Path,
        module: &str,
    ) -> EngineResult<bool> {
        if module.is_empty() {
            return Ok(is_crate_root(file));
        }
        let key = (file.to_owned(), module.to_owned());
        if let Some(&matched) = self.matches.get(&key) {
            return Ok(matched);
        }
        let (parent_module, name) = module.rsplit_once("::").unwrap_or(("", module));
        let declarations = self.declarations(storage, name)?;
        let mut matched = false;
        for declaration in declarations.iter() {
            let parent = declaration.file.relative_path().as_path();
            let Some(enclosing) = enclosing_module(parent_module, &declaration.scope) else {
                continue;
            };
            let base = if matches!(
                parent.file_name().and_then(|name| name.to_str()),
                Some("lib.rs" | "main.rs" | "mod.rs")
            ) {
                parent.parent().expect("source parent").to_path_buf()
            } else {
                parent.with_extension("")
            };
            let base = declaration
                .scope
                .split("::")
                .filter(|part| !part.is_empty())
                .fold(base, |base, part| base.join(part))
                .join(name);
            if (file == base.with_extension("rs") || file == base.join("mod.rs"))
                && self.is_external(storage, declaration)?
                && self.file_matches(storage, parent, enclosing)?
            {
                matched = true;
                break;
            }
        }
        self.matches.insert(key, matched);
        Ok(matched)
    }

    fn declarations(
        &mut self,
        storage: &ReadView<'_>,
        name: &str,
    ) -> EngineResult<Arc<Vec<ModuleDeclaration>>> {
        if let Some(declarations) = self.declarations.get(name) {
            return Ok(Arc::clone(declarations));
        }
        let ids = storage.find_symbol_entity_ids(name, None)?;
        let mut declarations = Vec::new();
        for batch in ids.chunks(128) {
            let metadata = storage.fetch_code_metadata(batch)?;
            let ids = metadata
                .iter()
                .filter(|(_, (_, metadata))| {
                    metadata.language == Some(Language::Rust)
                        && metadata.symbol_type == Some(SymbolType::Module)
                        && metadata.symbol_name.as_deref() == Some(name)
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let file_ids = ids.iter().map(|id| metadata[id].0).collect::<Vec<_>>();
            let files = storage.fetch_files(&file_ids)?;
            for id in ids {
                let (file_id, metadata) = &metadata[&id];
                let Some(file) = files
                    .get(file_id)
                    .filter(|file| file.index_status().is_indexed())
                else {
                    continue;
                };
                declarations.push(ModuleDeclaration {
                    id,
                    file: file.clone(),
                    scope: metadata.scope.clone().unwrap_or_default(),
                });
            }
        }
        let declarations = Arc::new(declarations);
        self.declarations
            .insert(name.to_owned(), Arc::clone(&declarations));
        Ok(declarations)
    }

    // Load a module's body only after its path could own the requested file.
    // A common inline name such as `tests` must not hydrate every module body.
    fn is_external(
        &mut self,
        storage: &ReadView<'_>,
        declaration: &ModuleDeclaration,
    ) -> EngineResult<bool> {
        if let Some(&external) = self.external.get(&declaration.id) {
            return Ok(external);
        }
        let entity = storage
            .fetch_entities(std::slice::from_ref(&declaration.id))?
            .remove(&declaration.id);
        let mut external = false;
        if let Some(entity) = entity.filter(|entity| entity.file_id() == declaration.file.id())
            && let Content::Code(text) = entity.content()
            && text.trim_end().ends_with(';')
        {
            let mut parser = Parser::new();
            parser
                .set_language(&tree_sitter_rust::LANGUAGE.into())
                .expect("Rust grammar");
            if let Some(tree) = parser
                .parse(text, None)
                .filter(|tree| !tree.root_node().has_error())
            {
                let mut cursor = tree.root_node().walk();
                let mut found = false;
                // Inline modules and attributes (notably #[path]) cannot establish
                // the conventional external-module path used below.
                external = tree.root_node().named_children(&mut cursor).all(|node| {
                    if node.kind() == "mod_item" && node.child_by_field_name("body").is_none() {
                        found = true;
                        true
                    } else {
                        matches!(node.kind(), "line_comment" | "block_comment")
                    }
                }) && found;
            }
        }
        self.external.insert(declaration.id.clone(), external);
        Ok(external)
    }
}

pub(super) fn is_crate_root(file: &Path) -> bool {
    matches!(
        file.file_name().and_then(|n| n.to_str()),
        Some("lib.rs" | "main.rs")
    )
}

pub(super) fn file_module<'a>(metadata: &CodeMetadata, scope: &'a str) -> Option<&'a str> {
    if metadata.language != Some(Language::Rust) || scope.is_empty() {
        return None;
    }
    let scope = if scope == "crate" {
        ""
    } else {
        scope.strip_prefix("crate::").unwrap_or(scope)
    };
    enclosing_module(scope, metadata.scope.as_deref().unwrap_or(""))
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

// Inspect the complete parent file. Extracted mod items may omit their
// preceding #[path] attributes, which change the file that a declaration owns.
pub(super) fn source_modules(text: &str) -> EngineResult<HashSet<String>> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Rust grammar");
    let tree = parser
        .parse(text, None)
        .ok_or_else(|| crate::EngineError::internal("Rust module parse failed"))?;
    let mut modules = HashSet::new();
    let mut pending = vec![(tree.root_node(), String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        let mut cursor = parent.walk();
        let mut redirected = false;
        for node in parent.named_children(&mut cursor) {
            match node.kind() {
                "line_comment" | "block_comment" => continue,
                "attribute_item" => {
                    redirected |= node
                        .named_child(0)
                        .is_some_and(|attr| redirects_module(attr, text));
                    continue;
                }
                "mod_item" if !redirected && !node.has_error() => {
                    if let Some(name) = node.child_by_field_name("name") {
                        let module = format!("{prefix}{}", &text[name.byte_range()]);
                        if let Some(body) = node.child_by_field_name("body") {
                            pending.push((body, format!("{module}::")));
                        } else {
                            modules.insert(module);
                        }
                    }
                }
                _ => {}
            }
            redirected = false;
        }
    }
    Ok(modules)
}

fn enclosing_module<'a>(scope: &'a str, lexical_scope: &str) -> Option<&'a str> {
    if lexical_scope.is_empty() {
        Some(scope)
    } else if scope == lexical_scope {
        Some("")
    } else {
        scope.strip_suffix(lexical_scope)?.strip_suffix("::")
    }
}

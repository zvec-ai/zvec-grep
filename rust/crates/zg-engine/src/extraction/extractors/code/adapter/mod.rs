use std::collections::HashMap;

use tree_sitter::Node;

use crate::domain::{FileFormat, Language, SymbolType};

mod csharp;
pub(super) mod kotlin;

#[derive(Clone, Copy, Debug)]
pub(super) struct LanguageAdapter {
    kind: Language,
    entity_types: &'static [&'static str],
    scope_types: &'static [&'static str],
}

const C: LanguageAdapter = LanguageAdapter {
    kind: Language::C,
    entity_types: &[
        "declaration",
        "field_declaration",
        "function_definition",
        "macro_type_specifier",
        "struct_specifier",
        "union_specifier",
        "enum_specifier",
        "type_definition",
    ],
    scope_types: &["struct_specifier", "union_specifier"],
};
const CPP: LanguageAdapter = LanguageAdapter {
    kind: Language::Cpp,
    entity_types: &[
        "alias_declaration",
        "declaration",
        "field_declaration",
        "function_definition",
        "macro_type_specifier",
        "class_specifier",
        "struct_specifier",
        "union_specifier",
        "enum_specifier",
    ],
    scope_types: &[
        "namespace_definition",
        "class_specifier",
        "struct_specifier",
        "union_specifier",
        "field_declaration",
    ],
};
const GO: LanguageAdapter = LanguageAdapter {
    kind: Language::Go,
    entity_types: &[
        "function_declaration",
        "method_elem",
        "method_spec",
        "method_declaration",
        "type_alias",
        "type_spec",
    ],
    scope_types: &["type_spec"],
};
const JAVA: LanguageAdapter = LanguageAdapter {
    kind: Language::Java,
    entity_types: &[
        "annotation_type_declaration",
        "class_declaration",
        "constructor_declaration",
        "constant_declaration",
        "enum_declaration",
        "field_declaration",
        "interface_declaration",
        "method_declaration",
        "record_declaration",
    ],
    scope_types: &[
        "annotation_type_declaration",
        "class_declaration",
        "enum_declaration",
        "interface_declaration",
        "record_declaration",
    ],
};
const JAVASCRIPT: LanguageAdapter = LanguageAdapter {
    kind: Language::JavaScript,
    entity_types: &[
        "class",
        "function_expression",
        "class_declaration",
        "class_static_block",
        "field_definition",
        "function_declaration",
        "generator_function_declaration",
        "method_definition",
        "pair",
        "variable_declarator",
    ],
    scope_types: &[
        "method_definition",
        "class",
        "function_expression",
        "class_declaration",
        "class_static_block",
        "function_declaration",
    ],
};
const PHP: LanguageAdapter = LanguageAdapter {
    kind: Language::Php,
    entity_types: &[
        "class_declaration",
        "const_declaration",
        "enum_case",
        "enum_declaration",
        "function_definition",
        "interface_declaration",
        "method_declaration",
        "namespace_definition",
        "property_declaration",
        "trait_declaration",
    ],
    scope_types: &[
        "class_declaration",
        "enum_declaration",
        "interface_declaration",
        "namespace_definition",
        "trait_declaration",
    ],
};
const PYTHON: LanguageAdapter = LanguageAdapter {
    kind: Language::Python,
    entity_types: &[
        "class_definition",
        "decorated_definition",
        "function_definition",
    ],
    scope_types: &[
        "class_definition",
        "decorated_definition",
        "function_definition",
    ],
};
const RUBY: LanguageAdapter = LanguageAdapter {
    kind: Language::Ruby,
    entity_types: &["module", "class", "method", "singleton_method"],
    scope_types: &["module", "class", "singleton_class"],
};
const RUST: LanguageAdapter = LanguageAdapter {
    kind: Language::Rust,
    entity_types: &[
        "enum_item",
        "const_item",
        "function_item",
        "function_signature_item",
        "impl_item",
        "mod_item",
        "static_item",
        "struct_item",
        "trait_item",
        "type_item",
        "union_item",
    ],
    // Functions scope their bodies too: a nested function spells its own
    // entity (`outer::work`), shadowing the file-level name inside it.
    scope_types: &["function_item", "impl_item", "mod_item", "trait_item"],
};
const TYPESCRIPT: LanguageAdapter = LanguageAdapter {
    kind: Language::TypeScript,
    entity_types: &[
        "class",
        "function_expression",
        "abstract_class_declaration",
        "abstract_method_signature",
        "class_declaration",
        "class_static_block",
        "enum_declaration",
        "field_definition",
        "function_declaration",
        "function_signature",
        "generator_function_declaration",
        "interface_declaration",
        "internal_module",
        "method_signature",
        "method_definition",
        "module",
        "pair",
        "property_signature",
        "public_field_definition",
        "type_alias_declaration",
        "variable_declarator",
    ],
    scope_types: &[
        "method_definition",
        "class",
        "function_expression",
        "function_declaration",
        "abstract_class_declaration",
        "class_declaration",
        "class_static_block",
        "internal_module",
        "interface_declaration",
        "module",
    ],
};

pub(super) fn resolve_adapter(format: FileFormat) -> Option<&'static LanguageAdapter> {
    match format {
        FileFormat::C => Some(&C),
        FileFormat::Cpp => Some(&CPP),
        FileFormat::CSharp => Some(&csharp::ADAPTER),
        FileFormat::Go => Some(&GO),
        FileFormat::Java => Some(&JAVA),
        FileFormat::JavaScript => Some(&JAVASCRIPT),
        FileFormat::Kotlin => Some(&kotlin::ADAPTER),
        FileFormat::Php => Some(&PHP),
        FileFormat::Python => Some(&PYTHON),
        FileFormat::Ruby => Some(&RUBY),
        FileFormat::Rust => Some(&RUST),
        FileFormat::TypeScript => Some(&TYPESCRIPT),
        _ => None,
    }
}

impl LanguageAdapter {
    pub(super) const fn language(self) -> Language {
        self.kind
    }

    pub(super) fn is_entity(self, node: Node<'_>) -> bool {
        self.entity_types.contains(&node.kind()) && self.should_index_entity(node)
    }

    pub(super) fn is_scope(self, node: Node<'_>) -> bool {
        self.scope_types.contains(&node.kind()) && self.should_enter_scope(node)
    }

    pub(super) fn resolve_entities<'tree>(
        self,
        node: Node<'tree>,
        source: &[u8],
    ) -> Vec<Node<'tree>> {
        if matches!(self.kind, Language::JavaScript | Language::TypeScript)
            && node.kind() == "variable_declarator"
        {
            let mut entities = exported_object_function_entities(node, source);
            if !entities.is_empty() {
                // Non-exported objects remain searchable values and own calls
                // in non-function initializers, alongside their member entities.
                if !self.is_exported(node, false) {
                    entities.insert(0, node);
                }
                return entities;
            }
        }
        if self.kind == Language::Php {
            return resolve_php_entities(node);
        }
        if self.kind == Language::CSharp {
            return csharp::resolve_entities(node);
        }
        vec![node]
    }

    pub(super) fn enter_scope_node(self, node: Node<'_>) -> Node<'_> {
        match self.kind {
            // A nested type's members belong to the type, whose own body is the
            // scope the walk has to read.
            Language::C | Language::Cpp => nested_type_specifier(node).unwrap_or(node),
            Language::Go => node.child_by_field_name("type").unwrap_or(node),
            Language::Python if node.kind() == "decorated_definition" => {
                inner_python_definition(node)
                    .filter(|inner| inner.kind() == "class_definition")
                    .unwrap_or(node)
            }
            _ => node,
        }
    }

    pub(super) fn extract_name(self, node: Node<'_>, source: &[u8]) -> Option<String> {
        match self.kind {
            Language::C | Language::Cpp => nested_type_specifier(node)
                .and_then(|specifier| extract_c_family_name(specifier, source))
                .or_else(|| extract_c_family_name(node, source)),
            Language::Go => field_text(node, "name", source),
            Language::Ruby => {
                let name = node.child_by_field_name("name")?;
                if name.kind() == "scope_resolution" {
                    field_text(name, "name", source)
                } else {
                    Some(text(name, source).to_owned())
                }
            }
            Language::CSharp => csharp::extract_name(node, source),
            Language::Java
                if matches!(node.kind(), "field_declaration" | "constant_declaration") =>
            {
                node.child_by_field_name("declarator")
                    .and_then(|declarator| field_text(declarator, "name", source))
            }
            Language::Java => name_field(node, source),
            Language::Kotlin => kotlin::name(node, source),
            Language::JavaScript | Language::TypeScript => {
                extract_javascript_typescript_name(node, source)
            }
            Language::Php => extract_php_name(node, source),
            Language::Python => {
                if node.kind() == "decorated_definition" {
                    inner_python_definition(node)
                        .and_then(|inner| field_text(inner, "name", source))
                } else {
                    field_text(node, "name", source)
                }
            }
            Language::Rust => {
                if node.kind() == "impl_item" {
                    field_text(node, "type", source)
                } else {
                    field_text(node, "name", source)
                }
            }
        }
    }

    pub(super) fn scope_breadcrumb(
        self,
        node: Node<'_>,
        source: &[u8],
        breadcrumb: &[String],
    ) -> Vec<String> {
        match self.kind {
            Language::Ruby => ruby_scope(node, source, breadcrumb),
            Language::C | Language::Cpp if is_c_function_type(node.kind()) => {
                let Some(name) = extract_raw_c_function_name(node, source) else {
                    return breadcrumb.to_vec();
                };
                let mut qualifier = name
                    .split("::")
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                qualifier.pop();
                if qualifier.is_empty() {
                    return breadcrumb.to_vec();
                }
                if breadcrumb.last() == qualifier.first() {
                    qualifier.remove(0);
                }
                breadcrumb.iter().cloned().chain(qualifier).collect()
            }
            Language::Go if node.kind() == "method_declaration" => {
                let Some(receiver) = node.child_by_field_name("receiver") else {
                    return breadcrumb.to_vec();
                };
                let Some(receiver_type) = find_descendant_by_kind(receiver, "type_identifier")
                else {
                    return breadcrumb.to_vec();
                };
                breadcrumb
                    .iter()
                    .cloned()
                    .chain([text(receiver_type, source).to_owned()])
                    .collect()
            }
            Language::JavaScript | Language::TypeScript => {
                let Some(object_name) = exported_object_variable_name(node, source) else {
                    return breadcrumb.to_vec();
                };
                breadcrumb.iter().cloned().chain([object_name]).collect()
            }
            _ => breadcrumb.to_vec(),
        }
    }

    pub(super) fn classify(self, node: Node<'_>) -> Option<SymbolType> {
        match self.kind {
            Language::Cpp if cpp_initializer_entity(node) => Some(SymbolType::Value),
            Language::C | Language::Cpp => classify_c_family(node),
            Language::Go => classify_go(node),
            Language::CSharp => csharp::classify(node),
            Language::Kotlin => kotlin::classify(node),
            Language::Java if node.kind() == "field_declaration" => Some(SymbolType::Value),
            Language::JavaScript | Language::TypeScript => classify_javascript_typescript(node),
            Language::Php => classify_php(node),
            Language::Ruby => match node.kind() {
                "module" => Some(SymbolType::Module),
                "class" => Some(SymbolType::Class),
                "method" | "singleton_method" => Some(SymbolType::Function),
                _ => None,
            },
            _ => classify_code_node(node),
        }
    }

    pub(super) fn extract_signature(self, node: Node<'_>, source: &[u8]) -> Option<String> {
        match self.kind {
            Language::JavaScript | Language::TypeScript => {
                extract_javascript_signature(node, source)
            }
            Language::Python => {
                let definition = inner_python_definition(node).unwrap_or(node);
                extract_generic_signature(definition, source)
            }
            Language::Php => extract_php_signature(node, source),
            Language::Ruby => {
                // Empty declarations end in `end`, while endless methods have an `=` before the body.
                let last = node
                    .child_by_field_name("parameters")
                    .or_else(|| node.child_by_field_name("superclass"))
                    .or_else(|| node.child_by_field_name("name"))?;
                Some(extract_signature_prefix(node, source, last.end_byte()))
            }
            Language::CSharp => csharp::extract_signature(node, source),
            Language::Kotlin => kotlin::signature(node, source),
            _ => extract_generic_signature(node, source),
        }
    }

    pub(super) fn extract_doc(self, node: Node<'_>, source: &[u8]) -> Option<String> {
        let node = if self.kind == Language::Php {
            php_declaration(node)
        } else if self.kind == Language::CSharp {
            csharp::declaration(node)
        } else {
            node
        };
        let mut documentation = extract_preceding_doc(node, source);
        let mut declaration = node;
        while let Some(parent) = declaration.parent().filter(|parent| match self.kind {
            Language::JavaScript | Language::TypeScript => matches!(
                parent.kind(),
                "export_statement"
                    | "ambient_declaration"
                    | "lexical_declaration"
                    | "variable_declaration"
            ),
            // Ruby puts comments before the first member outside body_statement.
            Language::Ruby => {
                parent.kind() == "body_statement" && declaration.prev_named_sibling().is_none()
            }
            Language::Go => parent.kind() == "type_declaration",
            _ => false,
        }) {
            if let Some(outer) = extract_preceding_doc(parent, source) {
                documentation = Some(match documentation {
                    Some(inner) => format!("{outer}\n{inner}"),
                    None => outer,
                });
            }
            declaration = parent;
        }
        if self.kind == Language::Rust {
            let inner = extract_rust_inner_doc(node, source);
            documentation = match (documentation, inner) {
                (Some(outer), Some(inner)) => Some(format!("{outer}\n{inner}")),
                (outer, inner) => outer.or(inner),
            };
        }
        documentation
    }

    fn should_index_entity(self, node: Node<'_>) -> bool {
        match self.kind {
            Language::Kotlin => kotlin::should_index(node),
            // In `struct T;` the semicolon follows the specifier. In
            // `struct T *p;` the same bodyless node only names the type of p.
            Language::Cpp if bodyless_type_specifier(node) => {
                std::iter::successors(node.next_sibling(), Node::next_sibling)
                    .find(|sibling| !sibling.is_extra())
                    .is_some_and(|token| token.kind() == ";" && !token.is_missing())
            }
            // Only function-shaped declarations (`void f(int);`, in-class
            // member declarations, function-pointer variables) become
            // entities; plain variable declarations stay unindexed. A member
            // that declares a nested type in place states that type, whose
            // name — not the first function its body happens to hold — is the
            // entity's.
            Language::C | Language::Cpp => {
                nested_type_specifier(node).is_some()
                    || !matches!(node.kind(), "declaration" | "field_declaration")
                    || find_descendant_by_kind(node, "function_declarator").is_some()
                    // A variable a namespace initializes with a call is the
                    // caller of that call: the initializer runs at the unit's
                    // scope, so the body around it — a function — is not the
                    // one making the call. A local stays unindexed.
                    || (self.kind == Language::Cpp && cpp_initializer_entity(node))
            }
            Language::JavaScript | Language::TypeScript => {
                should_index_javascript_typescript_entity(node)
            }
            Language::Java
                if matches!(node.kind(), "field_declaration" | "constant_declaration") =>
            {
                named_children(node)
                    .into_iter()
                    .filter(|child| child.kind() == "variable_declarator")
                    .count()
                    == 1
                    && find_descendant_by_kind(node, "class_body").is_none()
            }
            _ => true,
        }
    }

    /// True for C# partial method declarations and pure C/C++ declarations; definitions
    /// shadow them in name-based binding, but a lone declaration is the only
    /// known location of its symbol and stays bindable.
    pub(super) fn is_declaration(self, node: Node<'_>, source: &[u8]) -> bool {
        if self.kind == Language::Cpp && bodyless_type_specifier(node) {
            return true;
        }
        if self.kind == Language::CSharp && node.kind() == "method_declaration" {
            let mut cursor = node.walk();
            return node.child_by_field_name("body").is_none()
                && node
                    .named_children(&mut cursor)
                    .any(|child| child.kind() == "modifier" && text(child, source) == "partial");
        }
        matches!(self.kind, Language::C | Language::Cpp)
            && matches!(node.kind(), "declaration" | "field_declaration")
            && nested_type_specifier(node).is_none()
            && !(self.kind == Language::Cpp && cpp_initializer_entity(node))
    }

    /// Counts a function-shaped entity's declared parameters, excluding the
    /// implicit receiver (Rust's `self_parameter`, Python's leading
    /// `self`/`cls`, Go's separate receiver field). C# types with primary
    /// constructors carry their declared parameter count on the type.
    pub(super) fn extract_arity(self, node: Node<'_>, source: &[u8]) -> Option<usize> {
        if self.kind == Language::Kotlin {
            return kotlin::arity(node);
        }
        if self.kind == Language::CSharp
            && matches!(
                node.kind(),
                "class_declaration" | "record_declaration" | "struct_declaration"
            )
        {
            let mut cursor = node.walk();
            let parameters = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "parameter_list")?;
            return Some(csharp::parameter_count(parameters));
        }
        if self.kind == Language::CSharp
            && node.kind() != "delegate_declaration"
            && self.classify(node) != Some(SymbolType::Function)
        {
            return None;
        }
        if matches!(self.kind, Language::C | Language::Cpp) && !is_c_function_type(node.kind()) {
            // C aggregates nest function declarators for their pointer fields;
            // the aggregate itself declares no parameters.
            return None;
        }
        let target = match self.kind {
            Language::Python => inner_python_definition(node).unwrap_or(node),
            Language::JavaScript | Language::TypeScript => node
                .child_by_field_name("value")
                .filter(|value| {
                    matches!(
                        value.kind(),
                        "arrow_function"
                            | "function_expression"
                            | "generator_function"
                            | "method_definition"
                    )
                })
                .unwrap_or(node),
            _ => node,
        };
        let parameters = match target.child_by_field_name("parameters") {
            Some(parameters) => parameters,
            // C/C++ nest the parameter list inside their function declarator.
            None => find_descendant_by_kind(target, "function_declarator")?
                .child_by_field_name("parameters")?,
        };
        if self.kind == Language::CSharp {
            return Some(csharp::parameter_count(parameters));
        }
        Some(
            named_children(parameters)
                .into_iter()
                .filter(|parameter| !is_receiver_parameter(self.kind, *parameter, source))
                .count(),
        )
    }

    /// Reports whether the symbol is importable from outside its module:
    /// TS/JS follow the `export` wrapper chain, Rust follows a `pub`
    /// modifier, and Python's top-level definitions are importable while
    /// members nested in a scope are not. Other languages stay unreported.
    pub(super) fn is_exported(self, node: Node<'_>, nested: bool) -> bool {
        match self.kind {
            Language::JavaScript | Language::TypeScript => {
                let mut declaration = node;
                while let Some(parent) = declaration.parent() {
                    match parent.kind() {
                        "lexical_declaration" | "variable_declaration" | "ambient_declaration" => {
                            declaration = parent;
                        }
                        "export_statement" => return true,
                        // Class and object bodies scope their members; the
                        // member is reached through the container, not the
                        // export.
                        _ => return false,
                    }
                }
                false
            }
            Language::Rust => named_children(node)
                .into_iter()
                .any(|child| child.kind() == "visibility_modifier"),
            Language::Python => !nested,
            Language::Kotlin => kotlin::is_exported(node),
            _ => false,
        }
    }

    /// Reports whether a C/C++ declaration has internal linkage, so that no
    /// other translation unit can address it by name: it sits inside an
    /// unnamed namespace, or it is a file-scope `static` declaration.
    ///
    /// A class member's `static` is not internal — it says the member belongs
    /// to the type, not to the translation unit — so an enclosing class rules
    /// out the storage-class reading. An unnamed namespace keeps its effect
    /// inside a class: a class declared there, its members included, belongs
    /// to the file too.
    ///
    /// C# `file` types and their members have the same file-only boundary.
    /// Other languages report nothing: their visibility is a property of the
    /// declaration (see [`Self::is_exported`]), not of a storage class.
    pub(super) fn has_internal_linkage(self, node: Node<'_>, source: &[u8]) -> bool {
        if self.kind == Language::CSharp {
            return std::iter::successors(Some(node), Node::parent).any(|ancestor| {
                (declares_type(ancestor) || ancestor.kind() == "delegate_declaration")
                    && named_children(ancestor)
                        .into_iter()
                        .any(|child| child.kind() == "modifier" && text(child, source) == "file")
            });
        }
        if !matches!(self.kind, Language::C | Language::Cpp) {
            return false;
        }
        let mut inside_class = false;
        let mut current = node;
        while let Some(parent) = current.parent() {
            match parent.kind() {
                "class_specifier" | "struct_specifier" | "union_specifier" => inside_class = true,
                "namespace_definition" if parent.child_by_field_name("name").is_none() => {
                    return true;
                }
                "translation_unit" => break,
                _ => {}
            }
            current = parent;
        }
        !inside_class && declares_static_storage(node, source)
    }

    fn should_enter_scope(self, node: Node<'_>) -> bool {
        match self.kind {
            // Member properties can contain anonymous objects or local functions.
            // Local variables stay in their function's scope.
            Language::Kotlin => kotlin::should_index(node),
            // A member that declares a nested type opens that type's body as a
            // scope; any other member declaration is a value of the enclosing
            // class, not a scope of its own.
            Language::C | Language::Cpp if node.kind() == "field_declaration" => {
                nested_type_specifier(node).is_some()
            }
            // `export function() {}` names nothing at the export site, so its
            // body is the scope the walk reads.
            Language::JavaScript | Language::TypeScript if node.kind() == "function_expression" => {
                node.parent()
                    .is_some_and(|parent| parent.kind() == "export_statement")
            }
            Language::Go if node.kind() == "type_spec" => node
                .child_by_field_name("type")
                .is_some_and(|kind| matches!(kind.kind(), "interface_type" | "struct_type")),
            Language::Python if node.kind() == "decorated_definition" => {
                inner_python_definition(node)
                    .is_some_and(|inner| inner.kind() == "class_definition")
            }
            _ => true,
        }
    }
}

/// Reports whether this node introduces a type's name — the declaration is the
/// type itself rather than a scope that carries the type's name.
///
/// Rust's `impl` block makes the difference matter: it is a class-scoped
/// entity named after the type it implements, so the name index holds several
/// entities under one class name and cannot say which one declares the class.
/// Every other language's type declaration stands alone, so this only ever
/// separates an implementation from its type.
pub(super) fn declares_type(node: Node<'_>) -> bool {
    if node.kind() == "decorated_definition" {
        return inner_python_definition(node).is_some_and(declares_type);
    }
    if nested_type_specifier(node).is_some() {
        return true;
    }
    matches!(
        node.kind(),
        "abstract_class_declaration"
            | "class_declaration"
            | "class_definition"
            | "class_specifier"
            | "companion_object"
            | "object_declaration"
            | "enum_declaration"
            | "enum_item"
            | "enum_specifier"
            | "interface_declaration"
            | "record_declaration"
            | "struct_declaration"
            | "struct_item"
            | "struct_specifier"
            | "trait_item"
            | "type_spec"
            | "union_item"
            | "union_specifier"
    )
}

/// The type a C++ member declares in place, when the member is a nested class
/// rather than a value: `struct Iterator { ... };` written inside a class body
/// parses as a `field_declaration` whose type is the struct specifier, and the
/// specifier's own body is that type's scope.
///
/// A member that also declares a value (`struct Point { int x; } origin;`)
/// declares a name of the enclosing class the type alone does not answer, so
/// only a body the member gives no value for qualifies.
fn nested_type_specifier(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() != "field_declaration" || node.child_by_field_name("declarator").is_some() {
        return None;
    }
    let type_node = node.child_by_field_name("type")?;
    if !is_type_specifier(type_node) {
        return None;
    }
    type_node.child_by_field_name("body")?;
    Some(type_node)
}

fn is_type_specifier(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier"
    )
}

fn bodyless_type_specifier(node: Node<'_>) -> bool {
    is_type_specifier(node) && node.child_by_field_name("body").is_none()
}

pub(super) fn named_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// The properties one object literal spells, read once for the declaration
/// that initializes it and every member entity the declaration produces.
///
/// Both facts a literal states — the value each key binds, and the property
/// that states each key last — come from the same children, so a literal with
/// many members is scanned once instead of once per member.
pub(super) struct ObjectLiteral<'tree> {
    /// The `variable_declarator` the literal initializes: the one entity that
    /// carries the literal's member aliases.
    declaration: Node<'tree>,
    /// Property names the literal binds to another value, in the order of the
    /// property that states each key last.
    ///
    /// `export const api = { run() {}, run: right }` answers `[("run",
    /// "right")]`: the later property overwrites the earlier one, so a call
    /// through `api.run` reaches `right` and never the method the same key
    /// described first. A property whose value is not a bare name — a method,
    /// a shorthand, a nested literal — states no value the index can follow,
    /// but it still overwrites the earlier binding of its key.
    aliases: Vec<(String, String)>,
    /// The last `pair` that assigns each key: where it starts, and the bare
    /// name its value spells when the value is one. A later property of the
    /// same key replaces the member it supersedes with this value.
    assignments: HashMap<String, (usize, Option<String>)>,
}

impl<'tree> ObjectLiteral<'tree> {
    /// Reads the literal `declaration` initializes, or nothing when its
    /// initializer is no literal.
    ///
    /// Only a literal the initializer spells directly counts. A wrapper that
    /// hands the literal back unchanged (`({...})`, `Object.freeze({...})`) is
    /// peeled; anything else is left alone, because the properties of a value
    /// some call built are that call's business.
    pub(super) fn read(declaration: Node<'tree>, source: &[u8]) -> Option<Self> {
        let literal = initialized_object_literal(declaration, source)?;
        let mut stated: HashMap<String, (usize, Option<String>)> = HashMap::new();
        let mut assignments: HashMap<String, (usize, Option<String>)> = HashMap::new();
        for property in named_children(literal) {
            let Some(name) = member_key(property, source) else {
                continue;
            };
            // Only a `pair` whose value is a bare name states a value the
            // index can follow; every other property states its key alone.
            let value = (property.kind() == "pair")
                .then(|| property.child_by_field_name("value"))
                .flatten()
                .filter(|value| value.kind() == "identifier")
                .map(|value| text(value, source).to_owned());
            if property.kind() == "pair" {
                assignments.insert(name.clone(), (property.start_byte(), value.clone()));
            }
            stated.insert(name, (property.start_byte(), value));
        }
        // The last property of a key decides what the key names, so the
        // aliases follow the position of that property rather than the
        // position the key was first written at.
        let mut stated = stated.into_iter().collect::<Vec<_>>();
        stated.sort_unstable_by_key(|(_, (start, _))| *start);
        let aliases = stated
            .into_iter()
            .filter_map(|(name, (_, value))| value.map(|value| (name, value)))
            .collect();
        Some(Self {
            declaration,
            aliases,
            assignments,
        })
    }

    /// Property names the literal binds to another value, the last property of
    /// each key deciding both the value and the order.
    pub(super) fn aliases(&self) -> &[(String, String)] {
        &self.aliases
    }

    /// Whether `node` is the declaration this literal initializes, the one
    /// entity that carries the literal's member aliases.
    pub(super) fn declares(&self, node: Node<'_>) -> bool {
        self.declaration.id() == node.id()
    }

    /// The value a later property of the same key replaces `node` with.
    ///
    /// `{ run() {}, run: right }` indexes the method as `api::run`, yet the
    /// literal's own last assignment to `run` is `right`: a call through
    /// `api.run` reaches `right`, and the method the key described first is
    /// unreachable through it. Only a later assignment answers; a later method
    /// or literal is a declaration of its own, not a value this key forwards to.
    pub(super) fn overwritten_by(&self, node: Node<'_>, source: &[u8]) -> Option<String> {
        let name = member_key(node, source)?;
        let (start, value) = self.assignments.get(&name)?;
        if *start <= node.start_byte() {
            return None;
        }
        value.clone()
    }
}

/// The object literal a declaration's initializer spells, after peeling the
/// wrappers that hand it back unchanged. `Object.freeze`/`Object.seal` are the
/// two calls that do so; any other call names a value this index cannot open.
fn initialized_object_literal<'tree>(node: Node<'tree>, source: &[u8]) -> Option<Node<'tree>> {
    if node.kind() != "variable_declarator" {
        return None;
    }
    let mut value = node.child_by_field_name("value")?;
    loop {
        match value.kind() {
            "parenthesized_expression" => value = value.named_child(0)?,
            "object" => return Some(value),
            "call_expression" => {
                let function = value.child_by_field_name("function")?;
                if !matches!(text(function, source), "Object.freeze" | "Object.seal") {
                    return None;
                }
                let arguments = named_children(value.child_by_field_name("arguments")?);
                let [argument] = arguments.as_slice() else {
                    return None;
                };
                value = *argument;
            }
            _ => return None,
        }
    }
}

/// The name a property or an object member states.
///
/// A shorthand states its name alone — `{ run }` holds the function of that
/// name, which the name index already answers — and every other spelling
/// carries the name in a key or a name field.
fn member_key(node: Node<'_>, source: &[u8]) -> Option<String> {
    let key = match node.kind() {
        "pair" => node.child_by_field_name("key")?,
        "method_definition" => node.child_by_field_name("name")?,
        "shorthand_property_identifier" => node,
        // A spread contributes keys this literal cannot enumerate.
        _ => return None,
    };
    property_key(key, source)
}

/// The name a property key spells. Computed keys and keys that are not written
/// as a name or a string state nothing a call can spell.
fn property_key(key: Node<'_>, source: &[u8]) -> Option<String> {
    match key.kind() {
        "property_identifier"
        | "shorthand_property_identifier"
        | "shorthand_property_identifier_pattern" => Some(text(key, source).to_owned()),
        "string" => Some(
            text(key, source)
                .trim_matches(|character| matches!(character, '"' | '\'' | '`'))
                .to_owned(),
        ),
        _ => None,
    }
}

/// Whether the declaration spells the `static` storage class on its own
/// specifiers. Only the declaration's direct children are read: a `static`
/// nested deeper belongs to a parameter or a local of the declaration, not to
/// the declaration itself.
fn declares_static_storage(node: Node<'_>, source: &[u8]) -> bool {
    named_children(node).into_iter().any(|child| {
        child.kind() == "storage_class_specifier" && text(child, source).trim() == "static"
    })
}

pub(super) fn text<'source>(node: Node<'_>, source: &'source [u8]) -> &'source str {
    node.utf8_text(source).unwrap_or_default()
}

/// Python spells the implicit receiver as a named leading parameter; typed
/// receivers (`self: &Self`) stay counted and keep such candidates out of
/// arity matches rather than mis-shaping the count.
fn is_receiver_parameter(kind: Language, parameter: Node<'_>, source: &[u8]) -> bool {
    match kind {
        Language::Rust => parameter.kind() == "self_parameter",
        Language::Python => {
            parameter.prev_named_sibling().is_none()
                && matches!(text(parameter, source), "self" | "cls")
        }
        _ => false,
    }
}

fn ruby_scope(node: Node<'_>, source: &[u8], breadcrumb: &[String]) -> Vec<String> {
    let mut path = match node.kind() {
        // The final constant is the symbol name, so only its parent qualifies it.
        "class" | "module" => {
            let Some(name) = node
                .child_by_field_name("name")
                .filter(|n| n.kind() == "scope_resolution")
            else {
                return breadcrumb.to_vec();
            };
            name.child_by_field_name("scope")
        }
        "singleton_class" => node.child_by_field_name("value"),
        "singleton_method" => node.child_by_field_name("object"),
        _ => return breadcrumb.to_vec(),
    };
    let mut parts = Vec::new();
    while let Some(current) = path {
        match current.kind() {
            "scope_resolution" => {
                parts.extend(field_text(current, "name", source));
                path = current.child_by_field_name("scope");
            }
            "constant" => {
                parts.push(text(current, source).to_owned());
                break;
            }
            // Keep the enclosing scope for self and dynamic receivers.
            _ => return breadcrumb.to_vec(),
        }
    }
    // A missing parent in a qualified constant means a leading ::.
    let enclosing = if path.is_none() { &[] } else { breadcrumb };
    enclosing
        .iter()
        .cloned()
        .chain(parts.into_iter().rev())
        .collect()
}

fn field_text(node: Node<'_>, field: &str, source: &[u8]) -> Option<String> {
    node.child_by_field_name(field)
        .map(|child| text(child, source).to_owned())
}

fn name_field(node: Node<'_>, source: &[u8]) -> Option<String> {
    field_text(node, "name", source).or_else(|| {
        named_children(node)
            .into_iter()
            .find(|child| {
                matches!(
                    child.kind(),
                    "identifier" | "property_identifier" | "type_identifier"
                )
            })
            .map(|child| text(child, source).to_owned())
    })
}

/// A direct namespace initializer needs a callable owner; local variables stay
/// inside their enclosing function. Multi-declarator statements need splitting.
fn cpp_initializer_entity(node: Node<'_>) -> bool {
    if node.kind() != "declaration" {
        return false;
    }
    let mut cursor = node.walk();
    let declarators = node
        .children_by_field_name("declarator", &mut cursor)
        .collect::<Vec<_>>();
    let [declarator] = declarators.as_slice() else {
        return false;
    };
    if declarator.kind() != "init_declarator"
        || !declarator
            .child_by_field_name("value")
            .is_some_and(|value| {
                matches!(value.kind(), "call_expression" | "new_expression")
                    && find_descendant_by_kind(value, "lambda_expression").is_none()
            })
    {
        return false;
    }
    let mut parent = node.parent();
    while let Some(node) = parent {
        if matches!(
            node.kind(),
            "function_definition"
                | "lambda_expression"
                | "class_specifier"
                | "struct_specifier"
                | "union_specifier"
        ) {
            return false;
        }
        parent = node.parent();
    }
    true
}

fn is_c_function_type(kind: &str) -> bool {
    matches!(
        kind,
        "declaration" | "field_declaration" | "function_definition" | "macro_type_specifier"
    )
}

fn extract_c_family_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    if is_c_function_type(node.kind()) {
        return extract_raw_c_function_name(node, source)
            .map(|name| name.rsplit("::").next().unwrap_or(&name).to_owned());
    }
    if let Some(name) = node.child_by_field_name("name") {
        return Some(text(find_identifier_leaf(name).unwrap_or(name), source).to_owned());
    }
    // A variable initialized in place states its name in the declarator
    // (`int caller = f();`). A function declaration already carried a `name`.
    if node.kind() == "declaration"
        && let Some(declarator) = node.child_by_field_name("declarator")
        && declarator.kind() == "init_declarator"
        && let Some(name) = find_identifier_leaf(declarator)
    {
        return Some(text(name, source).to_owned());
    }
    if node.kind() == "type_definition" {
        return node
            .child_by_field_name("declarator")
            .and_then(find_identifier_leaf)
            .map(|name| text(name, source).to_owned());
    }
    None
}

fn extract_raw_c_function_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let declarator = node
        .child_by_field_name("declarator")
        .or_else(|| find_descendant_by_kind(node, "function_declarator"));
    if let Some(name) = declarator.and_then(find_identifier_leaf) {
        let name = text(name, source);
        if is_simple_c_identifier(name) {
            return Some(name.to_owned());
        }
    }
    extract_c_function_name(
        declarator.map_or_else(|| text(node, source), |item| text(item, source)),
    )
}

fn find_identifier_leaf(mut node: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..16 {
        if node.kind() == "identifier"
            || node.kind().ends_with("_identifier")
            || matches!(node.kind(), "destructor_name" | "operator_name")
        {
            return Some(node);
        }
        if matches!(
            node.kind(),
            "array_declarator"
                | "function_declarator"
                | "init_declarator"
                | "parenthesized_declarator"
                | "pointer_declarator"
                | "reference_declarator"
        ) {
            node = node.child_by_field_name("declarator")?;
        } else {
            return None;
        }
    }
    None
}

fn extract_c_function_name(value: &str) -> Option<String> {
    let mut last = None;
    for (index, character) in value.char_indices() {
        if character != '(' {
            continue;
        }
        let prefix = value[..index].trim_end();
        let start = prefix
            .char_indices()
            .rev()
            .find(|(_, item)| !item.is_ascii_alphanumeric() && !matches!(item, '_' | '~' | ':'))
            .map_or(0, |(offset, item)| offset + item.len_utf8());
        let candidate = &prefix[start..];
        if is_simple_c_identifier(candidate) {
            last = Some(candidate.to_owned());
        }
    }
    last
}

fn is_simple_c_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.split("::").all(|part| {
            let part = part.strip_prefix('~').unwrap_or(part);
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
                && chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
        })
}

fn classify_c_family(node: Node<'_>) -> Option<SymbolType> {
    match node.kind() {
        "field_declaration" if nested_type_specifier(node).is_some() => {
            nested_type_specifier(node).and_then(classify_c_family)
        }
        "type_definition" => {
            let definition = node
                .child_by_field_name("type")
                .filter(|item| item.child_by_field_name("body").is_some());
            match definition.map(|item| item.kind()) {
                Some("struct_specifier") => Some(SymbolType::Class),
                Some("enum_specifier") => Some(SymbolType::Enum),
                Some("union_specifier") => None,
                _ => Some(SymbolType::Alias),
            }
        }
        "alias_declaration" => Some(SymbolType::Alias),
        "declaration" | "field_declaration"
            if find_descendant_by_kind(node, "function_declarator").is_some() =>
        {
            Some(SymbolType::Function)
        }
        _ => classify_code_node(node),
    }
}

fn classify_go(node: Node<'_>) -> Option<SymbolType> {
    match node.kind() {
        "type_alias" => Some(SymbolType::Alias),
        "type_spec" => match node.child_by_field_name("type").map(|item| item.kind()) {
            Some("interface_type") => Some(SymbolType::Interface),
            Some("struct_type") => Some(SymbolType::Class),
            // Non-aggregate named types are searchable type definitions, not classes.
            _ => Some(SymbolType::Alias),
        },
        "method_elem" | "method_spec" => Some(SymbolType::Function),
        _ => classify_code_node(node),
    }
}

fn should_index_javascript_typescript_entity(node: Node<'_>) -> bool {
    if node.kind() == "function_expression" {
        return node
            .parent()
            .is_some_and(|parent| parent.kind() == "export_statement");
    }
    if node.kind() == "method_definition"
        && node
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), "object" | "object_expression"))
    {
        return false;
    }
    if node.kind() == "pair" {
        // The object a local declares is no workspace-level symbol, so neither
        // are its members: an entity emitted here would carry the member's
        // bare name into the enclosing body, and a call to the file's own
        // function of that name would bind to the local's property instead.
        return has_function_value(node)
            && exported_object_variable(node)
                .is_some_and(|variable| !inside_function_declaration(variable));
    }
    if !matches!(
        node.kind(),
        "field_definition" | "public_field_definition" | "variable_declarator"
    ) {
        return true;
    }
    if node.kind() == "variable_declarator"
        && !exported_object_function_entities(node, &[]).is_empty()
    {
        return true;
    }
    if !has_function_value(node) && find_descendant_by_kind(node, "class_body").is_some() {
        return false;
    }
    if node.kind() == "variable_declarator" && inside_function_declaration(node) {
        // A declaration inside a function body stays unindexed: the
        // initializer's call sites belong to the enclosing function's flow,
        // and the local itself is no workspace-level symbol.
        return false;
    }
    if node.kind() == "variable_declarator" {
        return node
            .child_by_field_name("name")
            .is_some_and(|name| name.kind() == "identifier");
    }
    true
}

/// True when every ancestor run from `node` reaches a function declaration
/// before the program root — the scope recursion only opens those bodies.
fn inside_function_declaration(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(current) = parent {
        if matches!(
            current.kind(),
            "function_declaration" | "method_definition" | "function_expression" | "arrow_function"
        ) {
            return true;
        }
        parent = current.parent();
    }
    false
}

fn has_function_value(node: Node<'_>) -> bool {
    let value = node.child_by_field_name("value").or_else(|| {
        named_children(node)
            .into_iter()
            .find(|child| matches!(child.kind(), "arrow_function" | "function_expression"))
    });
    value.is_some_and(contains_function_value)
}

fn contains_function_value(node: Node<'_>) -> bool {
    if matches!(node.kind(), "arrow_function" | "function_expression") {
        return true;
    }
    if !matches!(node.kind(), "call_expression" | "arguments") {
        return false;
    }
    named_children(node)
        .into_iter()
        .any(contains_function_value)
}

fn exported_object_function_entities<'tree>(node: Node<'tree>, _source: &[u8]) -> Vec<Node<'tree>> {
    if node.kind() != "variable_declarator" || inside_function_declaration(node) {
        return Vec::new();
    }
    let Some(value) = node.child_by_field_name("value") else {
        return Vec::new();
    };
    if !matches!(value.kind(), "object" | "object_expression") {
        return Vec::new();
    }
    named_children(value)
        .into_iter()
        .filter(|child| {
            (child.kind() == "pair" && has_function_value(*child))
                || child.kind() == "method_definition"
        })
        .collect()
}

fn exported_object_variable(node: Node<'_>) -> Option<Node<'_>> {
    let object = node
        .parent()
        .filter(|parent| matches!(parent.kind(), "object" | "object_expression"))?;
    let variable = object.parent()?;
    (variable.kind() == "variable_declarator").then_some(variable)
}

fn exported_object_variable_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    exported_object_variable(node)
        .and_then(|variable| extract_javascript_typescript_name(variable, source))
}

fn extract_javascript_typescript_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    if node.kind() == "class_static_block" {
        return Some("static {}".to_owned());
    }
    if node.kind() == "field_definition" {
        return field_text(node, "property", source);
    }
    if node.kind() == "pair" {
        return field_text(node, "key", source)
            .map(|value| value.trim_matches(['\'', '"', '`']).to_owned());
    }
    name_field(node, source).or_else(|| {
        let parent = node.parent()?;
        if node.kind() == "class" && parent.kind() == "variable_declarator" {
            return field_text(parent, "name", source);
        }
        (parent.kind() == "export_statement" && text(parent, source).starts_with("export default"))
            .then(|| "default".to_owned())
    })
}

fn classify_javascript_typescript(node: Node<'_>) -> Option<SymbolType> {
    match node.kind() {
        "class" => return Some(SymbolType::Class),
        "function_expression" | "class_static_block" => return Some(SymbolType::Function),
        _ => {}
    }
    if node.kind() == "pair"
        || matches!(
            node.kind(),
            "field_definition" | "public_field_definition" | "variable_declarator"
        )
    {
        return Some(if has_function_value(node) {
            SymbolType::Function
        } else {
            SymbolType::Value
        });
    }
    classify_code_node(node)
}

fn inner_python_definition(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() != "decorated_definition" {
        return None;
    }
    named_children(node)
        .into_iter()
        .find(|child| matches!(child.kind(), "function_definition" | "class_definition"))
}

// PHP property and constant statements carry no name of their own and can
// declare several elements, so those statements split per element. Promoted
// constructor parameters declare properties from inside a method signature,
// which the walk never enters, so they are surfaced beside their method.
fn resolve_php_entities(node: Node<'_>) -> Vec<Node<'_>> {
    if matches!(node.kind(), "const_declaration" | "property_declaration") {
        let elements = named_children(node)
            .into_iter()
            .filter(|child| is_php_element(*child))
            .collect::<Vec<_>>();
        // A lone element keeps the whole statement, so its source range
        // carries the modifiers and type, as Java fields do.
        return if elements.len() > 1 {
            elements
        } else {
            vec![node]
        };
    }
    let mut entities = vec![node];
    if let Some(parameters) = node.child_by_field_name("parameters") {
        entities.extend(
            named_children(parameters)
                .into_iter()
                .filter(|child| child.kind() == "property_promotion_parameter"),
        );
    }
    entities
}

fn is_php_element(node: Node<'_>) -> bool {
    matches!(node.kind(), "const_element" | "property_element")
}

// Elements share the modifiers, type and documentation of their statement.
pub(super) fn php_declaration(node: Node<'_>) -> Node<'_> {
    if is_php_element(node) {
        node.parent().unwrap_or(node)
    } else {
        node
    }
}

fn extract_php_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    if matches!(node.kind(), "const_declaration" | "property_declaration") {
        let element = named_children(node)
            .into_iter()
            .find(|child| is_php_element(*child))?;
        return extract_php_name(element, source);
    }
    // Properties name a `variable_name`, whose inner `name` drops the `$`.
    let name = node.child_by_field_name("name").or_else(|| {
        named_children(node)
            .into_iter()
            .find(|child| child.kind() == "name")
    })?;
    // A by-reference promoted parameter wraps its `variable_name` in `by_ref`.
    let name = if name.kind() == "by_ref" {
        named_children(name)
            .into_iter()
            .find(|child| child.kind() == "variable_name")?
    } else {
        name
    };
    let name = if name.kind() == "variable_name" {
        named_children(name)
            .into_iter()
            .find(|child| child.kind() == "name")?
    } else {
        name
    };
    Some(text(name, source).to_owned())
}

// A split element keeps the statement's modifiers and type but only its own
// name and value, so siblings do not repeat each other's declarations.
fn extract_php_signature(node: Node<'_>, source: &[u8]) -> Option<String> {
    if !is_php_element(node) {
        return extract_generic_signature(node, source);
    }
    let statement = php_declaration(node);
    let first_element = named_children(statement)
        .into_iter()
        .find(|child| is_php_element(*child))?;
    let prefix = extract_signature_prefix(statement, source, first_element.start_byte());
    let element = extract_generic_signature(node, source)?;
    let prefix = prefix.trim();
    Some(if prefix.is_empty() {
        element
    } else {
        format!("{prefix} {element}")
    })
}

fn classify_php(node: Node<'_>) -> Option<SymbolType> {
    match node.kind() {
        "const_declaration"
        | "const_element"
        | "enum_case"
        | "property_declaration"
        | "property_element"
        | "property_promotion_parameter" => Some(SymbolType::Value),
        "trait_declaration" => Some(SymbolType::Interface),
        _ => classify_code_node(node),
    }
}

fn extract_javascript_signature(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut signature = if let Some(value) = node.child_by_field_name("value").filter(|value| {
        matches!(
            value.kind(),
            "arrow_function" | "function_expression" | "generator_function"
        )
    }) {
        let prefix = extract_signature_prefix(node, source, value.start_byte());
        format!(
            "{} {}",
            prefix.trim(),
            extract_generic_signature(value, source)?
        )
    } else {
        extract_generic_signature(node, source)?
    };
    let mut declaration = node;
    if let Some(parent) = node.parent().filter(|parent| {
        node.kind() == "variable_declarator"
            && matches!(
                parent.kind(),
                "lexical_declaration" | "variable_declaration"
            )
    }) {
        let keyword = parent
            .child_by_field_name("kind")
            .or_else(|| parent.child(0))?;
        signature = format!("{} {signature}", text(keyword, source));
        declaration = parent;
    }
    while let Some(wrapper) = declaration
        .parent()
        .filter(|parent| matches!(parent.kind(), "ambient_declaration" | "export_statement"))
    {
        let prefix = extract_signature_prefix(wrapper, source, declaration.start_byte());
        signature = format!("{} {signature}", prefix.trim());
        declaration = wrapper;
    }
    Some(signature)
}

fn extract_generic_signature(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut raw = String::new();
    append_signature(node, source, node.end_byte(), false, &mut raw);
    let signature = raw.trim().trim_end_matches(['{', ';']).trim();
    (!signature.is_empty()).then(|| signature.to_owned())
}

fn extract_signature_prefix(node: Node<'_>, source: &[u8], end_byte: usize) -> String {
    let mut prefix = String::new();
    append_signature(node, source, end_byte, false, &mut prefix);
    prefix
}

// Empty nested bodies preserve declaration suffixes, such as a C typedef's alias.
fn append_signature(
    node: Node<'_>,
    source: &[u8],
    end_byte: usize,
    nested: bool,
    out: &mut String,
) {
    // Exclude prose-bearing syntax by node kind, preserving literal types and defaults.
    if matches!(
        node.kind(),
        "comment"
            | "line_comment"
            | "block_comment"
            | "documentation_comment"
            | "attribute_item"
            | "inner_attribute_item"
            | "attribute_specifier"
            | "attribute_declaration"
            | "attribute_list"
            | "annotation"
            | "marker_annotation"
            | "decorator"
    ) {
        // A comment may be the only separator between two declaration tokens.
        out.push(' ');
        return;
    }
    // PHP names a ternary's true branch `body`, but it is a value, not an implementation.
    let body = node
        .child_by_field_name("body")
        .filter(|_| node.kind() != "conditional_expression")
        .or_else(|| {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .take_while(|child| child.start_byte() < end_byte)
                .find(|child| {
                    matches!(
                        child.kind(),
                        "statement_block"
                            | "compound_statement"
                            | "block"
                            | "class_body"
                            | "declaration_list"
                            | "field_declaration_list"
                            | "property_hook_list"
                    )
                })
        });
    let mut offset = node.start_byte();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.start_byte() >= end_byte {
            break;
        }
        out.push_str(std::str::from_utf8(&source[offset..child.start_byte()]).unwrap_or_default());
        if Some(child) == body {
            if !nested {
                return;
            }
            out.push_str("{}");
        } else if matches!(child.kind(), "object" | "object_expression")
            && matches!(
                node.kind(),
                "field_definition" | "public_field_definition" | "variable_declarator"
            )
            && node.child_by_field_name("value") == Some(child)
        {
            out.push_str("{}");
        } else {
            // A requested prefix can end inside a nested declaration (C# fields).
            append_signature(child, source, child.end_byte().min(end_byte), true, out);
        }
        offset = child.end_byte().min(end_byte);
    }
    out.push_str(std::str::from_utf8(&source[offset..end_byte]).unwrap_or_default());
}

fn extract_preceding_doc(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut comments = Vec::new();
    let mut sibling = node.prev_named_sibling();
    while let Some(item) = sibling {
        // File documentation remains context for the leading declaration because
        // structured extraction has no separate file entity to carry it.
        let file_level = item
            .parent()
            .is_some_and(|parent| parent.kind() == "source_file");
        if item.kind() == "attribute_item" || (file_level && item.kind() == "inner_attribute_item")
        {
            if let Some(doc) = extract_rust_doc_attribute(item, source) {
                comments.push(doc);
            }
            sibling = item.prev_named_sibling();
            continue;
        }
        if !is_comment(item) || (!file_level && item.child_by_field_name("inner").is_some()) {
            break;
        }
        comments.push(clean_comment_text(text(item, source)));
        sibling = item.prev_named_sibling();
    }
    comments.reverse();
    let doc = comments.join("\n").trim().to_owned();
    (!doc.is_empty()).then_some(doc)
}

fn is_comment(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "comment" | "line_comment" | "block_comment" | "documentation_comment"
    )
}

fn extract_rust_inner_doc(node: Node<'_>, source: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut comments = Vec::new();
    for child in named_children(body) {
        if child.kind() == "inner_attribute_item" {
            if let Some(doc) = extract_rust_doc_attribute(child, source) {
                comments.push(doc);
            }
        } else if is_comment(child) {
            if child.child_by_field_name("inner").is_some() {
                comments.push(clean_comment_text(text(child, source)));
            }
        } else {
            break;
        }
    }
    let doc = comments.join("\n").trim().to_owned();
    (!doc.is_empty()).then_some(doc)
}

fn extract_rust_doc_attribute(node: Node<'_>, source: &[u8]) -> Option<String> {
    let attribute = named_children(node)
        .into_iter()
        .find(|child| child.kind() == "attribute")?;
    let name = named_children(attribute)
        .into_iter()
        .find(|child| !is_comment(*child))?;
    if name.kind() != "identifier" || text(name, source) != "doc" {
        return None;
    }
    let value = attribute.child_by_field_name("value")?;
    let literal = if attribute.has_error() && value.kind() == "string_literal" {
        // The grammar can recover Unicode escapes containing digit separators as
        // an error before the value node. Decode the complete literal in that case.
        let mut cursor = attribute.walk();
        let assignment = attribute
            .children(&mut cursor)
            .find(|child| child.kind() == "=")?;
        std::str::from_utf8(&source[assignment.end_byte()..attribute.end_byte()])
            .ok()?
            .trim()
    } else {
        text(value, source)
    };
    match value.kind() {
        "raw_string_literal" => {
            let (hashes, rest) = literal.strip_prefix('r')?.split_once('"')?;
            if !hashes.chars().all(|ch| ch == '#') {
                return None;
            }
            rest.strip_suffix(&format!("\"{hashes}")).map(str::to_owned)
        }
        "string_literal" => decode_rust_string(literal),
        // Macro values need expansion context; never treat their tokens as documentation.
        _ => None,
    }
}

fn decode_rust_string(literal: &str) -> Option<String> {
    let mut chars = literal
        .strip_prefix('"')?
        .strip_suffix('"')?
        .chars()
        .peekable();
    let mut decoded = String::new();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            return None;
        }
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }
        match chars.next()? {
            'n' => decoded.push('\n'),
            'r' => decoded.push('\r'),
            't' => decoded.push('\t'),
            '0' => decoded.push('\0'),
            ch @ ('\\' | '\'' | '"') => decoded.push(ch),
            'x' => {
                let high = chars.next()?.to_digit(16)?;
                let low = chars.next()?.to_digit(16)?;
                let code = high * 16 + low;
                if code > 0x7f {
                    return None;
                }
                decoded.push(char::from_u32(code)?);
            }
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut digits = String::new();
                loop {
                    match chars.next()? {
                        '}' => break,
                        '_' => {}
                        ch if ch.is_ascii_hexdigit() && digits.len() < 6 => digits.push(ch),
                        _ => return None,
                    }
                }
                decoded.push(char::from_u32(u32::from_str_radix(&digits, 16).ok()?)?);
            }
            ch @ ('\n' | '\r') => {
                if ch == '\r' && chars.next()? != '\n' {
                    return None;
                }
                while chars
                    .next_if(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r'))
                    .is_some()
                {}
            }
            _ => return None,
        }
    }
    Some(decoded)
}

fn clean_comment_text(value: &str) -> String {
    let stripped = value
        .strip_prefix("/**")
        .or_else(|| value.strip_prefix("/*!"))
        .or_else(|| value.strip_prefix("/*"))
        .unwrap_or(value);
    let stripped = stripped.strip_suffix("*/").unwrap_or(stripped);
    stripped
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("//") {
                rest.strip_prefix(['/', '!']).unwrap_or(rest).trim_start()
            } else if let Some(rest) = trimmed.strip_prefix('#') {
                rest.trim_start()
            } else if let Some(rest) = trimmed.strip_prefix('*') {
                rest.trim_start()
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn find_descendant_by_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    if node.kind() == kind {
        return Some(node);
    }
    named_children(node)
        .into_iter()
        .find_map(|child| find_descendant_by_kind(child, kind))
}

// Nodes without a matching symbol category remain unclassified.
fn classify_code_node(node: Node<'_>) -> Option<SymbolType> {
    Some(match node.kind() {
        "decorated_definition" => {
            return inner_python_definition(node).and_then(classify_code_node);
        }
        "alias_declaration" | "type_alias" | "type_alias_declaration" | "type_item" => {
            SymbolType::Alias
        }
        "abstract_class_declaration"
        | "class_declaration"
        | "class_definition"
        | "class_specifier"
        | "impl_item"
        | "record_declaration"
        | "struct_item"
        | "struct_specifier" => SymbolType::Class,
        "enum_declaration" | "enum_item" | "enum_specifier" => SymbolType::Enum,
        "abstract_method_signature"
        | "constructor_declaration"
        | "function_declaration"
        | "function_definition"
        | "function_item"
        | "function_signature"
        | "function_signature_item"
        | "generator_function_declaration"
        | "macro_type_specifier"
        | "method_declaration"
        | "method_definition"
        | "method_elem"
        | "method_signature"
        | "method_spec" => SymbolType::Function,
        "annotation_type_declaration" | "interface_declaration" | "trait_item" => {
            SymbolType::Interface
        }
        "internal_module" | "mod_item" | "module" | "namespace_definition" => SymbolType::Module,
        "const_item" | "constant_declaration" | "property_signature" | "static_item" => {
            SymbolType::Value
        }
        _ => return None,
    })
}

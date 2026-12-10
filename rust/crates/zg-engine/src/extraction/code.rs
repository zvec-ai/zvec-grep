mod adapter;
mod outline;
mod python;
mod python_chunks;

pub(crate) use outline::code_outline;

use tree_sitter::{Language, Node, Parser};

use std::collections::HashMap;

use crate::{
    EngineError,
    domain::{CodeMetadata, Content, EntityMetadata, FileFormat, MemberAlias, Range, SymbolType},
    utils::line_byte_offsets,
};

use self::adapter::{
    LanguageAdapter, ObjectLiteral, declares_type, named_children, php_declaration,
    resolve_adapter, text,
};
use super::graph::{
    WalkContext, alias_target_of, collect_import_edge, collect_inheritance_edges, is_import_node,
    partition_walk, scan_binding_declarations, scan_call_edges, scan_preprocessor,
    scan_return_types,
};
use super::{
    ChunkOptions, ExtractedEntity, ExtractionOutput, TextRange, TextSource,
    chunk_options_for_metadata, chunking::text_fragments, text::extract_plain_text_entities,
    validate_formats,
};

const DEFAULT_CODE_CHUNK_CHARS: usize = 3_600;
const DEFAULT_CODE_CHUNK_OVERLAP_CHARS: usize = 540;
const COMPONENT_CODE_FORMATS: [FileFormat; 2] = [FileFormat::Vue, FileFormat::Svelte];
/// Deepest nesting the walk and the graph scans follow before a file answers as
/// plain text.
///
/// Every pass below recurses once per level of the syntax tree, so the bound is
/// set for the smallest stack the pass runs on — a daemon's blocking worker
/// (2 MiB) rather than the CLI's main thread (8 MiB) — with room to spare.
/// Sources written by hand nest an order of magnitude less; the depth shows up
/// in generated code, where the alternative is an abort that takes the whole
/// index down instead of one file's graph.
const MAX_TREE_DEPTH: usize = 256;

pub(super) fn extract_for_indexing(
    source: &TextSource,
    options: ChunkOptions,
    collect_graph: bool,
) -> Result<ExtractionOutput, EngineError> {
    let jsx = source
        .relative_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("tsx"));
    extract_code(source, options, jsx, collect_graph).map(|mut output| {
        for entity in &mut output.fragments {
            if let Content::Text(text) = &mut entity.content {
                entity.content = Content::Code(std::mem::take(text));
            }
        }
        output
    })
}

fn extract_code(
    source: &TextSource,
    options: ChunkOptions,
    jsx: bool,
    collect_graph: bool,
) -> Result<ExtractionOutput, EngineError> {
    if !super::service::is_code_source(&source.formats) {
        return Ok(ExtractionOutput {
            fragments: Vec::new(),
            graph: None,
        });
    }
    validate_formats(&source.formats)?;
    let (max_chars, overlap_chars) = resolve_options(options)?;

    if source
        .formats
        .iter()
        .any(|format| COMPONENT_CODE_FORMATS.contains(format))
    {
        let fragments = extract_script_blocks(source, max_chars, overlap_chars)?;
        return if fragments.is_empty() {
            Ok(ExtractionOutput {
                fragments: fallback(source, max_chars, overlap_chars),
                graph: None,
            })
        } else {
            Ok(ExtractionOutput {
                fragments,
                graph: None,
            })
        };
    }

    let format = if source.formats.contains(&FileFormat::Cpp) {
        Some(FileFormat::Cpp)
    } else {
        source
            .formats
            .iter()
            .copied()
            .find(|format| resolve_adapter(*format).is_some())
    };
    let Some((adapter, language, code_format)) =
        format.and_then(|format| Some((resolve_adapter(format)?, grammar(format, jsx)?, format)))
    else {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    };

    let mut parser = Parser::new();
    if parser.set_language(&language).is_err() {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    }
    let Some(tree) = parser.parse(&source.text, None) else {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    };
    // The scan and the walk that follow recurse once per level of this tree,
    // and a generated file can nest deeper than the stack the pass runs on. The
    // depth is read without recursion, before either pass starts, so a tree
    // neither of them can bound answers as plain text in both graph settings:
    // the file stays searchable and no abort ends the whole index.
    if tree_depth(&tree) > MAX_TREE_DEPTH {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    }
    let bytes = source.text.as_bytes();
    let mut entities = Vec::new();
    // The walk buffers containment edges and name references; the post-walk
    // partition splits them into in-file resolved edges and pending refs.
    // A workspace without graph storage gets a context that records nothing.
    let mut graph_context = if collect_graph {
        WalkContext::new()
    } else {
        WalkContext::disabled()
    };
    // Factory return types register before the entity walk so a bare-call
    // initializer binds its factory even when the factory is spelled after
    // the caller in this file. The scans below only feed the graph, so a walk
    // that records nothing skips them instead of computing dropped results —
    // and does not pay their recursion on the source's syntax tree.
    if graph_context.is_collecting() {
        scan_return_types(tree.root_node(), bytes, code_format, &mut graph_context);
        // Directives describe the file rather than any entity, so they are read
        // once from the root: the resolver replays them to decide whether a call
        // site's name was already a macro in that translation unit.
        graph_context.register_preprocessor(scan_preprocessor(
            tree.root_node(),
            bytes,
            code_format,
        ));
    }
    if code_format == FileFormat::CSharp {
        add_csharp_entry(
            tree.root_node(),
            adapter,
            bytes,
            &mut entities,
            &mut graph_context,
        );
    }
    walk_code_node(
        tree.root_node(),
        adapter,
        bytes,
        &[],
        &mut entities,
        &mut graph_context,
        code_format,
    );
    // `export { realImpl as aliasName }` renames a declaration from a
    // statement of its own, so the walk cannot see it from the declaration.
    // The names it attaches serve import binding, which only the graph reads.
    if graph_context.is_collecting() {
        attach_export_aliases(tree.root_node(), bytes, code_format, &mut entities);
    }

    Ok(assemble_output(
        source,
        &tree,
        &entities,
        graph_context,
        code_format,
        (max_chars, overlap_chars),
    ))
}

/// Deepest nesting one parsed tree holds, read with a cursor rather than a
/// recursive descent: the measurement decides whether the recursive passes
/// below can run, so it must hold for any depth the parser produced.
fn tree_depth(tree: &tree_sitter::Tree) -> usize {
    let mut cursor = tree.walk();
    let mut depth = 0;
    let mut deepest = 0;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            deepest = deepest.max(depth);
            continue;
        }
        // A leaf: take the next sibling, or climb until one exists. Reaching
        // the root without one ends the traversal.
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return deepest;
            }
            depth -= 1;
        }
    }
}

/// Turns the walked entities into what retrieval indexes and the resolver
/// stores: their fragments in walk order, the gaps between them, and the
/// partitioned graph. Both consume the same walk, which is why the entity set
/// never depends on the graph setting.
fn assemble_output(
    source: &TextSource,
    tree: &tree_sitter::Tree,
    entities: &[CodeEntity<'_>],
    graph_context: WalkContext,
    code_format: FileFormat,
    (max_chars, overlap_chars): (usize, usize),
) -> ExtractionOutput {
    let mut output = Vec::new();
    let mut entity_heads = Vec::with_capacity(entities.len());
    for entity in entities {
        // Fragments are appended contiguously in walk order, so the output
        // length before each append is that entity's head fragment index.
        entity_heads.push(output.len());
        append_entity(source, entity, max_chars, overlap_chars, &mut output);
    }
    // Retrieval-only entities follow the walked declarations so graph ordinals stay stable.
    if code_format == FileFormat::Python {
        python::append_module_variables(
            tree.root_node(),
            source,
            max_chars,
            overlap_chars,
            &mut output,
        );
    } else {
        append_code_gaps(
            source,
            entities,
            tree.root_node(),
            code_format,
            max_chars,
            overlap_chars,
            &mut output,
        );
    }
    if output.is_empty() {
        // A file that declares no entity the walk could bound still describes
        // its translation units when it carries preprocessor directives — a
        // header of nothing but `#define`s and `#include`s is exactly that, and
        // the resolver needs those directives to read the includer's macro
        // state. The graph is therefore kept when the scan recorded one.
        let partitioned = graph_context
            .is_collecting()
            .then(|| partition_walk(graph_context, entity_heads))
            .filter(|graph| !graph.directives.is_empty());
        return ExtractionOutput {
            fragments: fallback(source, max_chars, overlap_chars),
            graph: partitioned,
        };
    }
    // The symbol table is complete now, so partitioning resolves forward
    // references as readily as backward ones. A walk that recorded nothing
    // produces no graph at all, so assembly skips it.
    let partitioned = graph_context
        .is_collecting()
        .then(|| partition_walk(graph_context, entity_heads));
    ExtractionOutput {
        fragments: output,
        graph: partitioned,
    }
}

fn grammar(format: FileFormat, jsx: bool) -> Option<Language> {
    Some(match format {
        FileFormat::C => tree_sitter_c::LANGUAGE.into(),
        FileFormat::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        FileFormat::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        FileFormat::Go => tree_sitter_go::LANGUAGE.into(),
        FileFormat::Java => tree_sitter_java::LANGUAGE.into(),
        FileFormat::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        FileFormat::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        FileFormat::Python => tree_sitter_python::LANGUAGE.into(),
        FileFormat::Rust => tree_sitter_rust::LANGUAGE.into(),
        FileFormat::TypeScript if !jsx => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        FileFormat::TypeScript => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => return None,
    })
}

fn resolve_options(options: ChunkOptions) -> Result<(usize, usize), EngineError> {
    let max_chars = options.max_chunk_chars.unwrap_or(DEFAULT_CODE_CHUNK_CHARS);
    let overlap_chars = options
        .chunk_overlap_chars
        .unwrap_or(DEFAULT_CODE_CHUNK_OVERLAP_CHARS);
    if max_chars == 0 {
        return Err(EngineError::invalid_argument(
            "code extractor requires a positive integer chunk size",
        ));
    }
    if overlap_chars >= max_chars {
        return Err(EngineError::invalid_argument(
            "code extractor requires overlap to be smaller than chunk size",
        ));
    }
    Ok((max_chars, overlap_chars))
}

fn fallback(source: &TextSource, max_chars: usize, overlap_chars: usize) -> Vec<ExtractedEntity> {
    extract_plain_text_entities(source, max_chars, overlap_chars)
}

/// What a file no adapter parses still yields: its text, chunked, and no
/// graph. Nothing was walked, so there are no edges to partition.
fn fallback_output(
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
) -> ExtractionOutput {
    ExtractionOutput {
        fragments: fallback(source, max_chars, overlap_chars),
        graph: None,
    }
}

// The flags carry independent extraction facts; the entity is the one place
// they are gathered before metadata is written.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate extracted fact carried into metadata"
)]
#[derive(Debug)]
struct CodeEntity<'tree> {
    node: Node<'tree>,
    /// Last syntax node covered by a synthetic entry; ordinary entities use themselves.
    end_node: Node<'tree>,
    language: crate::domain::Language,
    name: Option<String>,
    symbol_type: Option<SymbolType>,
    breadcrumb: Vec<String>,
    signature: Option<String>,
    documentation: Option<String>,
    arity: Option<usize>,
    is_exported: bool,
    /// Drives the language-specific scope separator; queries spell Java
    /// scopes with dots (`CallHierarchy.Base::bar`) and the rest with `::`.
    format: FileFormat,
    /// Pure declaration without a body (C/C++ prototypes); definitions
    /// shadow them in name-based binding.
    is_declaration: bool,
    is_conditional: bool,
    /// The Java `package` this source declares, empty for the default package;
    /// `None` for every other language.
    package: Option<String>,
    /// Whether a C/C++ declaration has internal linkage (unnamed namespace or
    /// file-scope `static`), so only its own file can address it by name.
    has_internal_linkage: bool,
    /// Whether this entity introduces a type's name, as opposed to carrying it
    /// (`impl Target`, which is a scope named after the type it implements).
    declares_type: bool,
    /// Name this entity is another spelling of, when its initializer is a bare
    /// name (`const dispatch = send`). Bare calls through the alias reach the
    /// aliased function, and an import of the alias follows the same link.
    alias_of: Option<String>,
    /// Properties an object literal initializer binds (`{ run: right }`), in
    /// the literal's order, a later property replacing an earlier one of its
    /// key. A member call on this entity reaches the value its key last named.
    object_members: Vec<MemberAlias>,
    /// Value a later property of the same key replaces this declaration with.
    overwritten_by: Option<String>,
    /// Names an `export { local as exported }` clause republishes this
    /// declaration under. The clause is a statement of its own, so the
    /// declared node never spells these names; they are attached after the
    /// walk from a scan of the file's export clauses, and an import of one
    /// binds to the declaration it renames.
    exported_as: Vec<String>,
}

/// Whether a Rust item spells a name the value namespace does not hold, so a
/// bare call never reaches it.
///
/// `impl save` names the type it implements, which is a scope rather than a
/// value, and a trait, type alias, enum, union and a named-field struct each
/// declare a type without a constructible value. A tuple struct and a unit
/// struct do declare a constructor, so they stay candidates: `struct save(i32)`
/// beside `fn save` is a conflict rustc rejects.
fn rust_type_namespace_only(node: Node<'_>) -> bool {
    match node.kind() {
        "impl_item" | "trait_item" | "type_item" | "enum_item" | "union_item" => true,
        "struct_item" => node
            .child_by_field_name("body")
            .is_some_and(|body| body.kind() == "field_declaration_list"),
        _ => false,
    }
}

// A node's entities and their scans share one index sequence and one
// boundary; splitting the entity branch from the scope descent keeps both in
// one place for the walk and for the types a body declares.
#[allow(clippy::too_many_lines)]
fn walk_entity_node<'tree>(
    child: Node<'tree>,
    adapter: &LanguageAdapter,
    source: &[u8],
    breadcrumb: &[String],
    out: &mut Vec<CodeEntity<'tree>>,
    graph_context: &mut WalkContext,
    format: FileFormat,
) -> Option<usize> {
    let start_index = out.len();
    let mut first_entity_index = None;
    let mut scope_entity_index = None;
    // The facts below describe references the resolver follows, and nothing
    // retrieval reads, so a walk that records no graph leaves them at their
    // defaults instead of scanning for them.
    let collecting = graph_context.is_collecting();
    // A declaration that spells an object literal states every member's value
    // once; each entity the declaration produces reads that single scan.
    let object_literal = collecting
        .then(|| ObjectLiteral::read(child, source))
        .flatten();
    for entity in adapter.resolve_entities(child, source) {
        let entity_index = graph_context.next_entity_index();
        first_entity_index.get_or_insert(entity_index);
        scope_entity_index = Some(entity_index);
        let name = adapter.extract_name(entity, source);
        let entity_breadcrumb = adapter.scope_breadcrumb(entity, source, breadcrumb);
        let symbol_type = adapter.classify(entity);
        // Declarations stay out of the in-file symbol table: an in-file call
        // must not bind to a bodyless prototype when a definition exists
        // anywhere in the workspace, and the resolver's name index applies that
        // preference globally.
        if !adapter.is_declaration(entity, source) {
            graph_context.register_symbol(name.as_deref(), entity_index);
            graph_context.register_scoped_symbol(name.as_deref(), entity_index);
            // A module puts the items it declares in bare scope for every body
            // inside it, and a function does the same for the bodies nested in
            // it (`fn outer() { fn save() {} }` answers `inner`'s `save()`),
            // unlike a class, whose members need a receiver. Other languages
            // reach a namespace through the resolver's scope rules, where a
            // type's members are searched before the namespace.
            if format == FileFormat::Rust {
                match symbol_type {
                    Some(SymbolType::Module) => graph_context.register_module_scope(entity_index),
                    Some(SymbolType::Function) => {
                        graph_context.register_function_scope(entity_index);
                    }
                    // Only a value answers a bare call. Every other item that
                    // spells a name in this position keeps it in the type
                    // namespace; the helper lists them by AST shape.
                    _ if rust_type_namespace_only(entity) => {
                        graph_context.register_type_namespace_item(entity_index);
                    }
                    _ => {}
                }
                // The item's bare scope ends with the block that declares it:
                // `{ fn save() {} } save()` written after that block reaches
                // the enclosing spelling, not the one the closed block declared.
                if let Some(block) = entity.parent() {
                    let start = block.start_position();
                    let end = block.end_position();
                    graph_context.register_item_extent(
                        entity_index,
                        (start.row + 1, start.column),
                        (end.row + 1, end.column),
                    );
                }
            } else if format == FileFormat::CSharp {
                if matches!(
                    symbol_type,
                    Some(
                        SymbolType::Class
                            | SymbolType::Interface
                            | SymbolType::Enum
                            | SymbolType::Alias
                            | SymbolType::Module
                    )
                ) {
                    graph_context.register_type_namespace_item(entity_index);
                }
                if matches!(
                    entity.kind(),
                    "method_declaration"
                        | "constructor_declaration"
                        | "local_function_statement"
                        | "property_declaration"
                        | "indexer_declaration"
                        | "operator_declaration"
                        | "conversion_operator_declaration"
                        | "destructor_declaration"
                        | "event_declaration"
                ) {
                    graph_context.register_function_scope(entity_index);
                }
                if entity.kind() == "local_function_statement"
                    && let Some(block) = entity.parent()
                {
                    let block = if block.kind() == "global_statement" {
                        block.parent().unwrap_or(block)
                    } else {
                        block
                    };
                    let start = block.start_position();
                    let end = block.end_position();
                    graph_context.register_item_extent(
                        entity_index,
                        (start.row + 1, start.column),
                        (end.row + 1, end.column),
                    );
                }
            }
        }
        graph_context.add_contains_edge(
            entity_index,
            entity.start_position().row + 1,
            entity.start_position().column,
        );
        // The alias belongs to this entity's own name, so it is read before the
        // name moves into the record.
        let alias_of = collecting
            .then(|| alias_target_of(entity, source, format))
            .flatten()
            .filter(|(aliased, _)| name.as_deref() == Some(aliased.as_str()))
            .map(|(_, target)| target);
        let object_members = object_literal
            .as_ref()
            .filter(|literal| literal.declares(entity))
            .map(|literal| {
                literal
                    .aliases()
                    .iter()
                    .map(|(name, target)| MemberAlias {
                        name: name.clone(),
                        target: target.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let is_conditional = format == FileFormat::CSharp
            && (super::csharp::activity(entity, source).is_none()
                || breadcrumb.iter().any(|scope| scope == "<conditional>"));
        if is_conditional {
            graph_context.conditional_entities.insert(entity_index);
            // A conditionally declared local function still blocks an outer
            // callable of the same name, including forward calls in its block.
            if entity.kind() == "local_function_statement"
                && let (Some(owner), Some(name), Some(block)) = (
                    graph_context.current_scope_index(),
                    name.as_deref(),
                    std::iter::successors(entity.parent(), Node::parent)
                        .find(|node| matches!(node.kind(), "block" | "compilation_unit")),
                )
            {
                graph_context.add_scoped_binding(
                    owner,
                    name,
                    "?",
                    (
                        block.start_position().row + 1,
                        block.start_position().column,
                    ),
                    (block.end_position().row + 1, block.end_position().column),
                );
                graph_context.mark_last_type_binding();
            }
        }
        out.push(CodeEntity {
            node: entity,
            end_node: entity,
            language: adapter.language(),
            name,
            symbol_type,
            breadcrumb: entity_breadcrumb,
            signature: adapter.extract_signature(entity, source),
            documentation: adapter.extract_doc(entity, source),
            arity: adapter.extract_arity(entity, source),
            is_exported: adapter.is_exported(entity, !breadcrumb.is_empty()),
            format,
            is_declaration: adapter.is_declaration(entity, source),
            is_conditional,
            package: java_package(entity, source, format),
            has_internal_linkage: collecting && adapter.has_internal_linkage(entity, source),
            declares_type: collecting && declares_type(entity),
            alias_of,
            object_members,
            overwritten_by: object_literal
                .as_ref()
                .and_then(|literal| literal.overwritten_by(entity, source)),
            exported_as: Vec::new(),
        });
    }
    // A declaration can emit several object members. Each member owns its
    // calls and nested definitions, independently of its siblings.
    for (ordinal, entity) in out.iter().enumerate().skip(start_index) {
        let entity_index = first_entity_index.expect("entity ordinal") + ordinal - start_index;
        let entity_scope = adapter.is_scope(entity.node);
        let member_owned = |node: Node<'_>| adapter.is_entity(node) || adapter.is_scope(node);
        let local_type = |node: Node<'_>| {
            matches!(
                node.kind(),
                "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
            )
        };
        let has_member_entities = entity.node.id() == child.id() && out.len() > start_index + 1;
        // A body's own types are read after this entity, so its scans leave
        // them out: what a member writes belongs to the member, not to the
        // function that declares the class.
        let boundary: Option<&dyn Fn(Node<'_>) -> bool> = if entity_scope || has_member_entities {
            Some(&member_owned as &dyn Fn(Node<'_>) -> bool)
        } else if format == FileFormat::Cpp && entity.node.kind() == "function_definition" {
            Some(&local_type as &dyn Fn(Node<'_>) -> bool)
        } else {
            None
        };
        scan_call_edges(
            entity.node,
            entity_index,
            source,
            format,
            graph_context,
            boundary,
        );
        scan_binding_declarations(
            entity.node,
            entity_index,
            source,
            format,
            graph_context,
            boundary,
        );
        collect_inheritance_edges(entity.node, source, format, entity_index, graph_context);
    }
    // Synthetic members have no separate declaration walk. Descend their
    // scopes here; ordinary scope nodes are handled by the caller.
    let member_scopes: Vec<_> = out[start_index..]
        .iter()
        .enumerate()
        .filter(|(_, entity)| entity.node.id() != child.id() && adapter.is_scope(entity.node))
        .map(|(offset, entity)| {
            let mut scope = entity.breadcrumb.clone();
            scope.extend(entity.name.clone());
            (
                first_entity_index.expect("entity ordinal") + offset,
                entity.node,
                scope,
            )
        })
        .collect();
    for (owner, member, scope) in member_scopes {
        graph_context.push_scope(owner);
        walk_code_node(member, adapter, source, &scope, out, graph_context, format);
        graph_context.pop_scope();
    }
    // A type a body declares (`void f() { class L { ... }; }`) is a type that
    // body names: its members own the calls they write, and a name the body
    // binds to it reads their members.
    if format == FileFormat::Cpp
        && child.kind() == "function_definition"
        && let Some(body) = child.child_by_field_name("body")
        && let Some(name) = adapter.extract_name(child, source)
    {
        let mut scope = breadcrumb.to_vec();
        scope.push(name);
        walk_body_types(body, adapter, source, &scope, out, graph_context, format);
    }
    scope_entity_index
}

/// Reads the types a body declares, leaving its statements alone.
///
/// The entity walk bounds entities at a declaration, so a body's types would
/// otherwise be invisible: `void f() { class L { ... }; }` declares a type the
/// file can name, and its members are entities of their own.
fn walk_body_types<'tree>(
    body: Node<'tree>,
    adapter: &LanguageAdapter,
    source: &[u8],
    breadcrumb: &[String],
    out: &mut Vec<CodeEntity<'tree>>,
    graph_context: &mut WalkContext,
    format: FileFormat,
) {
    for child in named_children(body) {
        if !adapter.is_entity(child) {
            // A statement may nest its own block (`if (…) { class L {}; }`).
            walk_body_types(
                child,
                adapter,
                source,
                breadcrumb,
                out,
                graph_context,
                format,
            );
            continue;
        }
        if !adapter.is_scope(child) {
            continue;
        }
        let owner = walk_entity_node(
            child,
            adapter,
            source,
            breadcrumb,
            out,
            graph_context,
            format,
        );
        let mut scope = breadcrumb.to_vec();
        if let Some(name) = adapter.extract_name(child, source) {
            scope.push(name);
        }
        if let Some(owner) = owner {
            graph_context.push_scope(owner);
        }
        let scope_node = adapter.enter_scope_node(child);
        walk_code_node(
            scope_node,
            adapter,
            source,
            &scope,
            out,
            graph_context,
            format,
        );
        if owner.is_some() {
            graph_context.pop_scope();
        }
    }
}

/// Top-level statements share an executable owner without making their local
/// declarations visible to type members elsewhere in the compilation unit.
fn csharp_top_level_statement(node: Node<'_>) -> bool {
    (node.kind().ends_with("statement") || node.kind() == "block")
        && std::iter::successors(node.parent(), Node::parent).all(|parent| {
            matches!(
                parent.kind(),
                "compilation_unit" | "preproc_if" | "preproc_else" | "preproc_elif"
            )
        })
}

fn add_csharp_entry<'tree>(
    root: Node<'tree>,
    adapter: &LanguageAdapter,
    source: &[u8],
    out: &mut Vec<CodeEntity<'tree>>,
    context: &mut WalkContext,
) {
    let mut pending = vec![root];
    let mut statements = Vec::new();
    while let Some(node) = pending.pop() {
        for child in named_children(node) {
            if super::csharp::activity(child, source) == Some(false) {
                continue;
            }
            if csharp_top_level_statement(child) {
                statements.push(child);
            } else if matches!(child.kind(), "preproc_if" | "preproc_else" | "preproc_elif") {
                pending.push(child);
            }
        }
    }
    statements.sort_by_key(Node::start_byte);
    let (Some(&first), Some(&last)) = (statements.first(), statements.last()) else {
        return;
    };
    let owner = context.next_entity_index();
    context.csharp_entry = Some(owner);
    context.register_function_scope(owner);
    out.push(CodeEntity {
        node: first,
        end_node: last,
        language: adapter.language(),
        name: Some("<top-level>".to_owned()),
        symbol_type: Some(SymbolType::Function),
        breadcrumb: Vec::new(),
        signature: None,
        documentation: None,
        arity: Some(0),
        is_exported: false,
        format: FileFormat::CSharp,
        is_declaration: false,
        is_conditional: false,
        package: None,
        has_internal_linkage: true,
        declares_type: false,
        alias_of: None,
        object_members: Vec::new(),
        overwritten_by: None,
        exported_as: Vec::new(),
    });
}

/// Outcome of walking a top-level C# node for `file_scoped_namespace_declaration`
/// propagation across conditional compilation blocks (`#if`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum CSharpFileNamespace {
    #[default]
    None,
    Definite {
        name: String,
        owner: Option<usize>,
    },
    Ambiguous,
}

fn merge_csharp_file_namespace_branches(
    then_ns: CSharpFileNamespace,
    else_ns: CSharpFileNamespace,
) -> CSharpFileNamespace {
    match (then_ns, else_ns) {
        (CSharpFileNamespace::None, CSharpFileNamespace::None) => CSharpFileNamespace::None,
        (
            CSharpFileNamespace::Definite { name: left, .. },
            CSharpFileNamespace::Definite { name: right, .. },
        ) if left == right => CSharpFileNamespace::Definite {
            name: left,
            owner: None,
        },
        _ => CSharpFileNamespace::Ambiguous,
    }
}

fn walk_code_node<'tree>(
    node: Node<'tree>,
    adapter: &LanguageAdapter,
    source: &[u8],
    breadcrumb: &[String],
    out: &mut Vec<CodeEntity<'tree>>,
    graph_context: &mut WalkContext,
    format: FileFormat,
) {
    let _ = walk_code_node_inner(
        node,
        adapter,
        source,
        breadcrumb,
        out,
        graph_context,
        format,
    );
}

// Mirrors the entity walk: one pass owns scope entry, file-scoped namespace
// propagation and conditional-compilation branches.
#[allow(clippy::too_many_lines)]
fn walk_code_node_inner<'tree>(
    node: Node<'tree>,
    adapter: &LanguageAdapter,
    source: &[u8],
    breadcrumb: &[String],
    out: &mut Vec<CodeEntity<'tree>>,
    graph_context: &mut WalkContext,
    format: FileFormat,
) -> CSharpFileNamespace {
    let parent_breadcrumb = breadcrumb;
    let mut breadcrumb = std::borrow::Cow::Borrowed(parent_breadcrumb);
    let mut file_namespace_scopes = 0;
    let mut file_namespace = CSharpFileNamespace::None;
    let is_csharp_preproc_branch =
        format == FileFormat::CSharp && matches!(node.kind(), "preproc_if" | "preproc_elif");
    let condition_id = is_csharp_preproc_branch
        .then(|| node.child_by_field_name("condition").map(|cond| cond.id()))
        .flatten();
    let alternative = is_csharp_preproc_branch
        .then(|| node.child_by_field_name("alternative"))
        .flatten();

    for child in named_children(node) {
        if format == FileFormat::CSharp && super::csharp::activity(child, source) == Some(false) {
            continue;
        }
        if condition_id == Some(child.id()) || alternative == Some(child) {
            continue;
        }
        let is_scope = adapter.is_scope(child);
        let is_entity = adapter.is_entity(child);
        let entry = graph_context
            .csharp_entry
            .filter(|_| csharp_top_level_statement(child));
        let saved_breadcrumb = entry.map(|owner| {
            graph_context.push_scope(owner);
            std::mem::replace(
                &mut breadcrumb,
                std::borrow::Cow::Owned(vec!["<top-level>".to_owned()]),
            )
        });
        if let Some(owner) = entry.filter(|_| !is_entity) {
            let boundary = |nested: Node<'_>| adapter.is_entity(nested) || adapter.is_scope(nested);
            scan_call_edges(child, owner, source, format, graph_context, Some(&boundary));
            scan_binding_declarations(child, owner, source, format, graph_context, Some(&boundary));
        }
        let scope_entity_index = is_entity.then(|| {
            walk_entity_node(
                child,
                adapter,
                source,
                &breadcrumb,
                out,
                graph_context,
                format,
            )
        });
        let scope_entity_index = scope_entity_index.flatten();
        if is_scope {
            let name = adapter.extract_name(child, source);
            let mut child_breadcrumb = breadcrumb.to_vec();
            // Static initializers own their direct calls; nested functions
            // retain the class-qualified names used by call hierarchy clients.
            if let Some(name) = name
                && child.kind() != "class_static_block"
            {
                child_breadcrumb.push(name);
            }
            let scope_node = adapter.enter_scope_node(child);
            if let Some(scope_entity_index) = scope_entity_index {
                graph_context.push_scope(scope_entity_index);
                walk_code_node(
                    scope_node,
                    adapter,
                    source,
                    &child_breadcrumb,
                    out,
                    graph_context,
                    format,
                );
                graph_context.pop_scope();
            } else {
                walk_code_node(
                    scope_node,
                    adapter,
                    source,
                    &child_breadcrumb,
                    out,
                    graph_context,
                    format,
                );
            }
        } else if !is_entity {
            if is_import_node(child, format) {
                collect_import_edge(child, source, format, &breadcrumb, graph_context);
            }
            let nested_ns = walk_code_node_inner(
                child,
                adapter,
                source,
                &breadcrumb,
                out,
                graph_context,
                format,
            );
            if format == FileFormat::CSharp {
                match nested_ns {
                    CSharpFileNamespace::None => {}
                    CSharpFileNamespace::Definite { name, owner } => {
                        breadcrumb.to_mut().push(name.clone());
                        if let Some(owner) = owner {
                            graph_context.push_scope(owner);
                            file_namespace_scopes += 1;
                        }
                        file_namespace = CSharpFileNamespace::Definite { name, owner };
                    }
                    CSharpFileNamespace::Ambiguous => {
                        // An unknown namespace is not a file-local global type.
                        // Keep subsequent declarations searchable under an opaque
                        // identity that cannot match a written global qualifier.
                        breadcrumb.to_mut().push("<conditional>".to_owned());
                        file_namespace = CSharpFileNamespace::Ambiguous;
                    }
                }
            }
        }
        // A file-scoped namespace owns subsequent siblings, not a body node.
        if format == FileFormat::CSharp
            && child.kind() == "file_scoped_namespace_declaration"
            && let Some(name) = adapter.extract_name(child, source)
        {
            breadcrumb.to_mut().push(name.clone());
            if let Some(owner) = scope_entity_index {
                graph_context.push_scope(owner);
                file_namespace_scopes += 1;
            }
            file_namespace = CSharpFileNamespace::Definite {
                name,
                owner: scope_entity_index,
            };
        }
        if let Some(saved) = saved_breadcrumb {
            graph_context.pop_scope();
            breadcrumb = saved;
        }
    }
    for _ in 0..file_namespace_scopes {
        graph_context.pop_scope();
    }
    if is_csharp_preproc_branch {
        let alternative_ns = alternative.map_or(CSharpFileNamespace::None, |branch| {
            walk_code_node_inner(
                branch,
                adapter,
                source,
                parent_breadcrumb,
                out,
                graph_context,
                format,
            )
        });
        match node
            .child_by_field_name("condition")
            .and_then(|cond| super::csharp::condition(cond, source))
        {
            Some(true) => file_namespace,
            Some(false) => alternative_ns,
            None => merge_csharp_file_namespace_branches(file_namespace, alternative_ns),
        }
    } else {
        file_namespace
    }
}

fn append_entity(
    source: &TextSource,
    entity: &CodeEntity<'_>,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    let metadata = code_entity_metadata(entity);
    let (content_max, content_overlap) =
        chunk_options_for_metadata(max_chars, overlap_chars, Some(&metadata));
    let range = TextRange::from_coordinates(
        entity.node.start_byte(),
        entity.end_node.end_byte(),
        entity.node.start_position().row + 1,
        entity.end_node.end_position().row + 1,
        entity.node.start_position().column,
        entity.end_node.end_position().column,
    )
    .expect("parser coordinates refer to source text");
    let content = crate::utils::slice_text(
        &source.text,
        range.start_byte_offset(),
        range.end_byte_offset(),
    )
    .expect("parser range is valid UTF-8")
    .to_owned();
    output.push(ExtractedEntity {
        index: output.len(),
        source_range: Range::Text(range),
        source_map: None,
        fragments: text_fragments(&content, content_max, content_overlap),
        content: Content::Text(content),
        metadata: Some(metadata),
    });
}

// PHP and C# retain all code outside declarations. JS/TS also needs the bodies of
// callbacks with no symbol owner: excluding their local variables must not
// remove their contents from retrieval. C/C++ keeps the text no entity bounded
// — a file whose only entity owns a call still has to answer for the constants,
// macros and includes beside it. Existing entities remain authoritative.
fn append_code_gaps(
    source: &TextSource,
    entities: &[CodeEntity<'_>],
    root: Node<'_>,
    format: FileFormat,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    if output.is_empty()
        || !matches!(
            format,
            FileFormat::C
                | FileFormat::Cpp
                | FileFormat::CSharp
                | FileFormat::JavaScript
                | FileFormat::Php
                | FileFormat::TypeScript
        )
    {
        return;
    }
    let mut covered = Vec::with_capacity(entities.len() * 2);
    for entity in entities {
        covered.push((entity.node.start_byte(), entity.end_node.end_byte()));
        // Comments stored as documentation count as covered. Split elements
        // inherit theirs from the statement, so walk back from there, as
        // `extract_doc` does, leaving comments between elements searchable.
        if entity.documentation.is_some() {
            let declaration = if format == FileFormat::Php {
                php_declaration(entity.node)
            } else {
                entity.node
            };
            let mut sibling = declaration.prev_named_sibling();
            let mut run: Option<(usize, usize)> = None;
            while let Some(comment) = sibling.filter(|node| node.kind() == "comment") {
                run = Some((
                    comment.start_byte(),
                    run.map_or(comment.end_byte(), |run| run.1),
                ));
                sibling = comment.prev_named_sibling();
            }
            covered.extend(run);
        }
    }
    covered.sort_unstable();
    let mut gaps = Vec::new();
    let mut offset = 0;
    for (start, end) in covered {
        if start > offset {
            gaps.push((offset, start));
        }
        offset = offset.max(end);
    }
    gaps.push((offset, source.text.len()));

    // A JS/TS gap is a statement of a body no entity owns; only callbacks
    // carry contents worth searching, and indexing the rest would duplicate
    // the statements between declarations. C/C++, C# and PHP gaps are the whole
    // uncovered text, so they are taken as they are.
    if matches!(format, FileFormat::JavaScript | FileFormat::TypeScript) {
        let mut callbacks = Vec::new();
        collect_uncovered_callbacks(root, &gaps, &mut callbacks);
        gaps = callbacks
            .into_iter()
            .flat_map(|(start, end)| {
                let first = gaps.partition_point(|&(_, gap_end)| gap_end <= start);
                gaps[first..]
                    .iter()
                    .take_while(move |&&(gap_start, _)| gap_start < end)
                    .map(move |&(gap_start, gap_end)| (start.max(gap_start), end.min(gap_end)))
            })
            .collect();
    }
    if gaps.is_empty() {
        return;
    }

    let line_offsets = line_byte_offsets(&source.text);
    let mut gap_source = source.clone();
    for (start, end) in gaps {
        let gap = &source.text[start..end];
        let text = gap.trim();
        if !has_searchable_text(text) {
            continue;
        }
        let text_start = start + (gap.len() - gap.trim_start().len());
        text.clone_into(&mut gap_source.text);
        let chunks = fallback(&gap_source, max_chars, overlap_chars);
        let remapped =
            remap_script_block_entities(source, chunks, output.len(), &line_offsets, text_start);
        output.extend(remapped);
    }
}

fn collect_uncovered_callbacks(
    node: Node<'_>,
    gaps: &[(usize, usize)],
    callbacks: &mut Vec<(usize, usize)>,
) {
    let first = gaps.partition_point(|&(_, end)| end <= node.start_byte());
    if gaps
        .get(first)
        .is_none_or(|&(start, _)| start >= node.end_byte())
    {
        return;
    }
    if matches!(
        node.kind(),
        "arrow_function" | "function_expression" | "generator_function" | "method_definition"
    ) {
        // An outer callback contains its nested callbacks; do not index both.
        callbacks.push((node.start_byte(), node.end_byte()));
        return;
    }
    for child in named_children(node) {
        collect_uncovered_callbacks(child, gaps, callbacks);
    }
}

// Bare open or close tags and separators left between split elements, such
// as a lone `;`, carry nothing worth searching.
fn has_searchable_text(text: &str) -> bool {
    text.replace("<?php", "")
        .replace("<?=", "")
        .replace("<?", "")
        .replace("?>", "")
        .chars()
        .any(char::is_alphanumeric)
}

fn code_entity_metadata(entity: &CodeEntity<'_>) -> EntityMetadata {
    // Java scopes join with dots — `CallHierarchy.Base::bar` is the language's
    // own qualified-member spelling, and relationship queries split the symbol
    // at the last `::` expecting exactly that scope spelling.
    let scope_separator = match entity.format {
        FileFormat::Java => ".",
        _ => "::",
    };
    EntityMetadata::Code(CodeMetadata {
        symbol_type: entity.symbol_type,
        symbol_name: entity.name.clone(),
        scope: (!entity.breadcrumb.is_empty()).then(|| entity.breadcrumb.join(scope_separator)),
        signature: entity.signature.clone(),
        documentation: entity.documentation.clone(),
        visibility: None,
        language: Some(entity.language),
        arity: entity.arity,
        is_exported: entity.is_exported,
        is_declaration: entity.is_declaration,
        is_conditional: entity.is_conditional,
        package: entity.package.clone(),
        has_internal_linkage: entity.has_internal_linkage,
        declares_type: entity.declares_type,
        alias_of: entity.alias_of.clone(),
        object_members: entity.object_members.clone(),
        overwritten_by: entity.overwritten_by.clone(),
        exported_as: entity.exported_as.clone(),
    })
}

/// Attaches the names the file's export clauses republish each declaration
/// under, so an import of one of them binds to the declaration it renames.
fn attach_export_aliases(
    root: Node<'_>,
    source: &[u8],
    format: FileFormat,
    entities: &mut [CodeEntity<'_>],
) {
    let aliases = scan_export_aliases(root, source, format);
    for entity in entities {
        let Some(names) = entity.name.as_deref().and_then(|local| aliases.get(local)) else {
            continue;
        };
        entity.exported_as.clone_from(names);
        entity.is_exported = true;
    }
}

/// Exported names an `export { local as exported }` clause republishes, keyed
/// by the local name it re-exports.
///
/// Only TypeScript and JavaScript spell the rename in a statement of its own;
/// the other languages rename at the declaration, which the walk already reads.
fn scan_export_aliases(
    root: Node<'_>,
    source: &[u8],
    format: FileFormat,
) -> HashMap<String, Vec<String>> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    if !matches!(format, FileFormat::TypeScript | FileFormat::JavaScript) {
        return aliases;
    }
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind() == "export_statement" {
            for clause in named_children(node) {
                if clause.kind() != "export_clause" {
                    continue;
                }
                for specifier in named_children(clause) {
                    if specifier.kind() != "export_specifier" {
                        continue;
                    }
                    let (Some(local), Some(alias)) = (
                        specifier.child_by_field_name("name"),
                        specifier.child_by_field_name("alias"),
                    ) else {
                        // An unrenamed specifier exports the name it already
                        // has, which the name index answers on its own.
                        continue;
                    };
                    aliases
                        .entry(text(local, source).to_owned())
                        .or_default()
                        .push(text(alias, source).to_owned());
                }
            }
        }
        pending.extend(named_children(node));
    }
    aliases
}

/// The `package` a Java source declares, read from the declaration at the root
/// of its syntax tree: `Some("")` when the file declares none (the default
/// package), `None` for languages without the declaration. A Java symbol's
/// name does not carry the package, so this is the only evidence that
/// distinguishes `my.List` from a same-named class elsewhere.
///
/// The name is rebuilt from the declaration's identifiers rather than sliced
/// from the source: comments and linebreaks between the segments are extras
/// the grammar allows (`package com /* note */ . acme;`), and they would
/// otherwise become part of the package this file is known by.
fn java_package(node: Node<'_>, source: &[u8], format: FileFormat) -> Option<String> {
    if format != FileFormat::Java {
        return None;
    }
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    let declared = named_children(root)
        .into_iter()
        .find(|child| child.kind() == "package_declaration")
        .and_then(|declaration| {
            named_children(declaration)
                .into_iter()
                .find(|name| matches!(name.kind(), "identifier" | "scoped_identifier"))
        })
        .map(|name| dotted_name(name, source));
    Some(declared.unwrap_or_default())
}

/// The dotted name a `package` declaration spells: an identifier is one
/// segment, and a `scoped_identifier` nests its parts, so only identifiers
/// themselves reach the result and a comment between them never does.
fn dotted_name(node: Node<'_>, source: &[u8]) -> String {
    if node.kind() == "identifier" {
        return node.utf8_text(source).unwrap_or_default().trim().to_owned();
    }
    named_children(node)
        .into_iter()
        .map(|child| dotted_name(child, source))
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

#[derive(Debug)]
struct ScriptBlock<'source> {
    text: &'source str,
    format: FileFormat,
    jsx: bool,
    start_byte_offset: usize,
}

fn extract_script_blocks(
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    let line_offsets = line_byte_offsets(&source.text);
    let mut fragments = Vec::new();
    for block in find_script_blocks(&source.text) {
        let mut block_source = source.clone();
        block_source.formats = vec![block.format];
        block.text.clone_into(&mut block_source.text);
        let block_fragments = extract_code(
            &block_source,
            ChunkOptions {
                max_chunk_chars: Some(max_chars),
                chunk_overlap_chars: Some(overlap_chars),
            },
            block.jsx,
            // Component scripts are remapped into the wrapper's coordinates
            // and never contribute a graph, so the walk records nothing.
            false,
        )?
        .fragments;
        let remapped = remap_script_block_entities(
            source,
            block_fragments,
            fragments.len(),
            &line_offsets,
            block.start_byte_offset,
        );
        fragments.extend(remapped);
    }
    Ok(fragments)
}

fn find_script_blocks(value: &str) -> Vec<ScriptBlock<'_>> {
    let bytes = value.as_bytes();
    let mut blocks = Vec::new();
    let mut cursor = 0;
    while let Some(open) = find_ascii_case_insensitive(bytes, b"<script", cursor) {
        let after_name = open + b"<script".len();
        if bytes
            .get(after_name)
            .is_some_and(|byte| *byte != b'>' && !byte.is_ascii_whitespace())
        {
            cursor = after_name;
            continue;
        }
        let Some(tag_end_relative) = bytes[after_name..].iter().position(|byte| *byte == b'>')
        else {
            break;
        };
        let tag_end = after_name + tag_end_relative;
        let content_start = tag_end + 1;
        let Some(close) = find_ascii_case_insensitive(bytes, b"</script>", content_start) else {
            break;
        };
        let attrs = &value[after_name..tag_end];
        let (format, jsx) = script_block_format(attrs);
        blocks.push(ScriptBlock {
            text: &value[content_start..close],
            format,
            jsx,
            start_byte_offset: content_start,
        });
        cursor = close + b"</script>".len();
    }
    blocks
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    haystack
        .get(start..)?
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| start + offset)
}

fn script_block_format(attrs: &str) -> (FileFormat, bool) {
    let bytes = attrs.as_bytes();
    let Some(position) = find_ascii_case_insensitive(bytes, b"lang", 0) else {
        return (FileFormat::JavaScript, false);
    };
    let mut index = position + 4;
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    if bytes.get(index) != Some(&b'=') {
        return (FileFormat::JavaScript, false);
    }
    index += 1;
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    let quote = bytes
        .get(index)
        .copied()
        .filter(|byte| matches!(byte, b'\'' | b'"'));
    if quote.is_some() {
        index += 1;
    }
    let start = index;
    while bytes
        .get(index)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        index += 1;
    }
    match attrs[start..index].to_ascii_lowercase().as_str() {
        "ts" | "typescript" => (FileFormat::TypeScript, false),
        "tsx" => (FileFormat::TypeScript, true),
        "jsx" => (FileFormat::JavaScript, true),
        _ => (FileFormat::JavaScript, false),
    }
}

fn remap_script_block_entities(
    source: &TextSource,
    fragments: Vec<ExtractedEntity>,
    start_index: usize,
    line_offsets: &[usize],
    start_byte_offset: usize,
) -> Vec<ExtractedEntity> {
    fragments
        .into_iter()
        .map(|mut entity| {
            entity.index += start_index;
            if let Range::Text(range) = &mut entity.source_range {
                *range = crate::utils::text_range_from_offsets(
                    &source.text,
                    line_offsets,
                    start_byte_offset + range.start_byte_offset(),
                    start_byte_offset + range.end_byte_offset(),
                )
                .expect("script coordinates refer to the full source");
            }
            entity
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::domain::{
        CodeMetadata, Content, EntityMetadata, FileFormat, Language as CodeLanguage, MemberAlias,
        Range, SymbolType, TextRange,
    };

    use super::super::{test_content, test_metadata};

    use super::super::{
        ChunkOptions, ExtractedEntity, extract, extract_for_indexing, test_source,
        vector_content_for_fragment,
    };

    fn named<'a>(
        fragments: &'a [super::ExtractedEntity],
        name: &str,
    ) -> &'a super::ExtractedEntity {
        fragments
            .iter()
            .find(|fragment| matches!(
                &test_metadata(fragment),
                Some(EntityMetadata::Code(CodeMetadata { symbol_name: Some(candidate), .. })) if candidate == name
            ))
            .unwrap_or_else(|| panic!("expected fragment for {name}"))
    }

    fn signature<'a>(fragments: &'a [super::ExtractedEntity], name: &str) -> &'a str {
        let Some(EntityMetadata::Code(metadata)) = test_metadata(named(fragments, name)) else {
            panic!("code metadata expected for {name}");
        };
        metadata.signature.as_deref().expect("signature expected")
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture verifies C# declaration metadata together"
    )]
    fn csharp_extracts_declarations_with_scopes_signatures_and_docs() {
        let source = test_source(
            FileFormat::CSharp,
            "src/模型.cs",
            r#"
namespace Acme.Models;
public interface IWorker { void Run(); }
public delegate int Transform(int value);
public record Person(string Name);
public readonly record struct Point(int X, int Y);
public struct Counter { public int Value; }
public enum State { Ready, Done }
/// <summary>A worker.</summary>
[Obsolete("legacy")]
public partial class Worker : IWorker {
    /// <summary>Limits.</summary>
    public const int Min = 1, Max = 10;
    public event Action Started, Stopped;
    public event Action Changed { add { Register(value); } remove { Unregister(value); } }
    public string Name { get; init; } = "测试";
    public int Count => Compute();
    public int this[int index] => index;
    public Worker(int count) { Init(count); }
    ~Worker() { Cleanup(); }
    public static Worker operator +(Worker a, Worker b) => a;
    public static implicit operator int(Worker value) => value.Count;
    void IWorker.Run() { Tick(); }
    /// <summary>Runs work.</summary>
    [Obsolete("old")]
    public async Task<T> RunAsync<T>(T value) where T : class {
        int Local(int n) => n + 1;
        var ignored = Local(1);
        return await Send(value);
    }
}
"#,
        );
        let mut parser = super::Parser::new();
        parser
            .set_language(&super::grammar(FileFormat::CSharp, false).expect("grammar"))
            .expect("compatible grammar");
        let tree = parser.parse(&source.text, None).expect("C# parses");
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("C# extraction");
        for (name, kind) in [
            ("Acme.Models", SymbolType::Module),
            ("IWorker", SymbolType::Interface),
            ("Transform", SymbolType::Alias),
            ("Person", SymbolType::Class),
            ("Point", SymbolType::Class),
            ("Counter", SymbolType::Class),
            ("State", SymbolType::Enum),
            ("Ready", SymbolType::Value),
            ("Worker", SymbolType::Class),
            ("Min", SymbolType::Value),
            ("Max", SymbolType::Value),
            ("Started", SymbolType::Value),
            ("Stopped", SymbolType::Value),
            ("Changed", SymbolType::Value),
            ("Name", SymbolType::Value),
            ("Count", SymbolType::Value),
            ("this[]", SymbolType::Value),
            ("~Worker", SymbolType::Function),
            ("operator +", SymbolType::Function),
            ("operator int", SymbolType::Function),
            ("IWorker.Run", SymbolType::Function),
            ("RunAsync", SymbolType::Function),
            ("Local", SymbolType::Function),
        ] {
            let entity = named(&fragments, name);
            let Some(EntityMetadata::Code(metadata)) = test_metadata(entity) else {
                panic!("metadata")
            };
            assert_eq!(metadata.language, Some(CodeLanguage::CSharp), "{name}");
            assert_eq!(metadata.symbol_type, Some(kind), "{name}");
            if name == "Transform" {
                assert_eq!(metadata.arity, Some(1));
            }
            assert_source_backed(&source, entity);
        }
        for (name, expected) in [
            ("Max", "public const int Max = 10"),
            ("Stopped", "public event Action Stopped"),
            ("Changed", "public event Action Changed"),
            ("Name", "public string Name"),
            ("Count", "public int Count"),
            ("this[]", "public int this[int index]"),
            (
                "RunAsync",
                "public async Task<T> RunAsync<T>(T value) where T : class",
            ),
        ] {
            assert_eq!(signature(&fragments, name), expected);
        }
        for (name, scope, doc) in [
            ("Worker", "Acme.Models", "<summary>A worker.</summary>"),
            ("Max", "Acme.Models::Worker", "<summary>Limits.</summary>"),
            (
                "RunAsync",
                "Acme.Models::Worker",
                "<summary>Runs work.</summary>",
            ),
        ] {
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&fragments, name))
            else {
                panic!("metadata")
            };
            assert_eq!(metadata.scope.as_deref(), Some(scope));
            assert_eq!(metadata.documentation.as_deref(), Some(doc));
        }
        let Some(EntityMetadata::Code(local)) = test_metadata(named(&fragments, "Local")) else {
            panic!("metadata")
        };
        assert_eq!(
            local.scope.as_deref(),
            Some("Acme.Models::Worker::RunAsync")
        );
        assert_eq!(local.arity, Some(1));
        assert!(!fragments.iter().any(|entity| matches!(test_metadata(entity),
            Some(EntityMetadata::Code(metadata)) if metadata.symbol_name.as_deref() == Some("ignored"))));
        let json = serde_json::to_string(&CodeLanguage::CSharp).expect("serialize language");
        assert_eq!(json, "\"csharp\"");
        assert_eq!(
            serde_json::from_str::<CodeLanguage>(&json).expect("deserialize language"),
            CodeLanguage::CSharp
        );
        assert_eq!(CodeLanguage::CSharp.as_str(), "csharp");
    }

    #[test]
    fn csharp_preserves_nested_namespaces_and_script_statements() {
        for path in ["src/Program.cs", "scripts/run.csx"] {
            let formats = FileFormat::from_file_name(
                std::path::Path::new(path).file_name().expect("file name"),
            );
            assert!(formats.contains(&FileFormat::CSharp));
            let source = test_source(
                FileFormat::CSharp,
                path,
                "using System;\nConsole.WriteLine(\"before\");\nint Twice(int n) => n * 2;\nConsole.WriteLine(Twice(2));\nnamespace A { namespace B { class C { public void Run() {} } } }",
            );
            let fragments = extract(&source, ChunkOptions::default()).expect("script extraction");
            for fragment in &fragments {
                assert_source_backed(&source, fragment);
            }
            for statement in [
                "using System;",
                "Console.WriteLine(\"before\");",
                "Console.WriteLine(Twice(2));",
            ] {
                assert!(
                    fragments
                        .iter()
                        .any(|fragment| matches!(test_content(fragment), Content::Code(text) if text.contains(statement))),
                    "{statement}"
                );
            }
            let Some(EntityMetadata::Code(method)) = test_metadata(named(&fragments, "Run")) else {
                panic!("metadata")
            };
            assert_eq!(method.scope.as_deref(), Some("A::B::C"));
        }
        let source = test_source(
            FileFormat::CSharp,
            "only.csx",
            "Console.WriteLine(\"only\");",
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("fallback");
        assert_eq!(test_content(&fragments[0]), Content::Code(source.text));
    }

    #[test]
    fn csharp_counts_parameters_and_preserves_chunk_ranges() {
        let source = test_source(
            FileFormat::CSharp,
            "src/Worker.cs",
            concat!(
                "namespace App {\r\n",
                "public class Worker {\r\n",
                "public Worker(int count) {}\r\n",
                "public void Run(int first, /* explanation */ params string[] rest) {\r\n",
                "  Console.WriteLine(\"你好世界\");\r\n",
                "  Console.WriteLine(\"more searchable content for small chunks\");\r\n",
                "}\r\n",
                "public void Empty() {}\r\n",
                "}\r\n}"
            ),
        );
        let options = ChunkOptions {
            max_chunk_chars: Some(64),
            chunk_overlap_chars: Some(8),
        };
        let plain = super::extract_for_indexing(&source, options, false).expect("without graph");
        let graph = super::extract_for_indexing(&source, options, true).expect("with graph");
        assert!(plain.graph.is_none());
        assert!(graph.graph.is_some());
        assert_eq!(plain.fragments.len(), graph.fragments.len());
        for (left, right) in plain.fragments.iter().zip(&graph.fragments) {
            assert_source_backed(&source, left);
            assert_eq!(left.content, right.content);
            assert_eq!(left.source_range, right.source_range);
            assert_eq!(left.fragments, right.fragments);
            assert_eq!(
                graph_facts_cleared(test_metadata(left)),
                graph_facts_cleared(test_metadata(right)),
                "retrieval metadata"
            );
        }
        for (name, arity) in [("Run", 2), ("Empty", 0)] {
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&plain.fragments, name))
            else {
                panic!("metadata")
            };
            assert_eq!(metadata.arity, Some(arity));
        }
        assert!(plain.fragments.iter().any(|entity| matches!(test_metadata(entity),
            Some(EntityMetadata::Code(metadata)) if metadata.symbol_name.as_deref() == Some("Worker")
                && metadata.symbol_type == Some(SymbolType::Function) && metadata.arity == Some(1))));
        assert!(named(&plain.fragments, "Run").fragments.len() > 1);
    }

    #[test]
    fn csharp_calls_belong_to_their_members() {
        use crate::domain::GraphEdgeKind;
        let source = "namespace App; class Worker { int first = Seed(), second = Other(); public int Value => Compute(); public void Run() { Log.Write(); Tick(); void Local() { Nested(); } } }";
        let mut parser = super::Parser::new();
        parser
            .set_language(&super::grammar(FileFormat::CSharp, false).expect("grammar"))
            .expect("grammar loads");
        let tree = parser.parse(source, None).expect("parses");
        let mut entities = Vec::new();
        let mut context = super::WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            super::resolve_adapter(FileFormat::CSharp).expect("adapter"),
            source.as_bytes(),
            &[],
            &mut entities,
            &mut context,
            FileFormat::CSharp,
        );
        let calls: Vec<_> = context
            .name_edges()
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| {
                (
                    entities[edge.owner_index].name.as_deref().expect("owner"),
                    edge.ref_name.as_str(),
                    edge.receiver_name.as_deref(),
                )
            })
            .collect();
        assert!(context.resolved_edges().iter().any(|edge| {
            entities[edge.source_index].name.as_deref() == Some("App")
                && entities[edge.target_index].name.as_deref() == Some("Worker")
        }));
        assert_eq!(
            calls,
            vec![
                ("first", "Seed", None),
                ("second", "Other", None),
                ("Value", "Compute", None),
                ("Run", "Write", Some("Log")),
                ("Run", "Tick", None),
                ("Local", "Nested", None)
            ]
        );
    }

    #[test]
    fn csharp_collects_explicit_generic_and_null_conditional_calls() {
        use crate::domain::GraphEdgeKind;
        let source = concat!(
            "namespace App;\n",
            "class Worker {\n",
            "  public void Run(Worker? worker, string value) {\n",
            "    Parse<int>(value);\n",
            "    worker.Parse<int>(value);\n",
            "    worker?.Flush();\n",
            "    worker?.Inner?.Flush();\n",
            "    worker?.Parse<int>(value);\n",
            "    this?.Tick();\n",
            "    worker!.Reset();\n",
            "    GetWorker()?.Stop();\n",
            "    _ = new Box<int>();\n",
            "    worker?[0]();\n",
            "  }\n",
            "}\n",
        );
        let mut parser = super::Parser::new();
        parser
            .set_language(&super::grammar(FileFormat::CSharp, false).expect("grammar"))
            .expect("grammar loads");
        let tree = parser.parse(source, None).expect("parses");
        let mut entities = Vec::new();
        let mut context = super::WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            super::resolve_adapter(FileFormat::CSharp).expect("adapter"),
            source.as_bytes(),
            &[],
            &mut entities,
            &mut context,
            FileFormat::CSharp,
        );
        let calls: Vec<_> = context
            .name_edges()
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| {
                (
                    entities[edge.owner_index].name.as_deref().expect("owner"),
                    edge.ref_name.as_str(),
                    edge.receiver_name.as_deref(),
                    edge.raw_text.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                ("Run", "Parse", None, Some("Parse<int>")),
                ("Run", "Parse", Some("worker"), Some("worker.Parse<int>")),
                ("Run", "Flush", Some("worker"), Some("worker?.Flush")),
                (
                    "Run",
                    "Flush",
                    Some("worker.Inner"),
                    Some("worker?.Inner?.Flush")
                ),
                ("Run", "Parse", Some("worker"), Some("worker?.Parse<int>")),
                ("Run", "Tick", Some("this"), Some("this?.Tick")),
                ("Run", "Reset", Some("worker"), Some("worker!.Reset")),
                (
                    "Run",
                    "Stop",
                    Some("GetWorker()"),
                    Some("GetWorker()?.Stop")
                ),
                ("Run", "GetWorker", None, Some("GetWorker")),
                ("Run", "Box", None, Some("Box<int>")),
            ]
        );
    }

    fn assert_source_backed(source: &super::TextSource, entity: &super::ExtractedEntity) {
        let Content::Code(content) = &entity.content else {
            panic!("text entity expected");
        };
        let Range::Text(range) = entity.source_range else {
            panic!("text range expected");
        };
        assert_eq!(
            crate::utils::slice_text(
                &source.text,
                range.start_byte_offset(),
                range.end_byte_offset()
            )
            .expect("entity source range"),
            content
        );
        let mut covered = vec![false; content.len()];
        for fragment in &entity.fragments {
            let (start, end) = match fragment.range {
                Range::Full => (0, content.len()),
                Range::Byte(local) => (
                    usize::try_from(local.start_offset()).expect("fragment start"),
                    usize::try_from(local.end_offset()).expect("fragment end"),
                ),
                Range::Text(_) | Range::Pdf(_) => {
                    panic!("fragments store byte offsets without text coordinates")
                }
            };
            assert!(start < end && end <= content.len());
            let selected = source
                .text
                .get(range.start_byte_offset() + start..range.start_byte_offset() + end)
                .expect("source slice");
            assert!(
                !selected.trim().is_empty(),
                "fragments contain searchable source"
            );
            covered[start..end].fill(true);
        }
        assert!(
            content.char_indices().all(|(offset, character)| {
                character.is_whitespace()
                    || covered[offset..offset + character.len_utf8()]
                        .iter()
                        .all(|value| *value)
            }),
            "fragments cover all non-whitespace source, including delimiters"
        );
    }

    #[test]
    fn preserves_typescript_metadata_scope_and_source_ranges() {
        let source = test_source(
            FileFormat::TypeScript,
            "contract.ts",
            &[
                "/** Adds one. */",
                "async function add(value: number): Promise<number> {",
                "  return helper(value);",
                "}",
                "export function publish() { return add(1); }",
                "class Box {",
                "  private value = 1;",
                "  static create() { return new Box(); }",
                "}",
            ]
            .join("\n"),
        );
        let fragments = extract(
            &source,
            ChunkOptions {
                max_chunk_chars: Some(500),
                chunk_overlap_chars: Some(50),
            },
        )
        .expect("typescript extraction");
        let add = named(&fragments, "add");
        let publish = named(&fragments, "publish");
        let create = named(&fragments, "create");
        assert_source_backed(&source, add);
        assert_source_backed(&source, publish);
        assert_source_backed(&source, create);
        assert_eq!(
            test_metadata(add).cloned(),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                symbol_name: Some("add".to_owned()),
                scope: None,
                signature: Some("async function add(value: number): Promise<number>".to_owned()),
                visibility: None,
                language: Some(CodeLanguage::TypeScript),
                documentation: Some("Adds one.".to_owned()),
                arity: Some(1),
                is_exported: false,
                is_declaration: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                overwritten_by: None,
                exported_as: Vec::new(),
                ..CodeMetadata::default()
            }))
        );
        assert!(matches!(
            &test_metadata(publish),
            Some(EntityMetadata::Code(CodeMetadata { signature: Some(signature), .. })) if signature == "export function publish()"
        ));
        assert_eq!(
            test_metadata(create).cloned(),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                symbol_name: Some("create".to_owned()),
                scope: Some("Box".to_owned()),
                signature: Some("static create()".to_owned()),
                visibility: None,
                language: Some(CodeLanguage::TypeScript),
                documentation: None,
                arity: Some(0),
                is_exported: false,
                is_declaration: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                overwritten_by: None,
                exported_as: Vec::new(),
                ..CodeMetadata::default()
            }))
        );
        assert!(matches!(
            *add.source_range(),
            Range::Text(range) if range.start_line() == 2
        ));
        assert!(matches!(
            *create.source_range(),
            Range::Text(range) if range.start_line() == 8
        ));
        assert_eq!(
            fragments
                .iter()
                .map(ExtractedEntity::index)
                .collect::<HashSet<_>>()
                .len(),
            fragments.len()
        );
        assert!(
            fragments
                .iter()
                .enumerate()
                .all(|(index, fragment)| fragment.index() == index)
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "each language's whole metadata is asserted in one fixture"
    )]
    fn preserves_php_symbols_scopes_properties_and_constants() {
        let source = test_source(
            FileFormat::Php,
            "fixture.php",
            &[
                "<?php",
                "namespace App {",
                "/** Charges a guest. */",
                "interface ChargerInterface { public function charge(int $cents): bool; }",
                "trait Loggable { public function log(string $msg): void {} }",
                "enum ChargeStatus: string { case Paid = 'paid'; const int MIN = 1; }",
                "abstract class BaseCharger implements ChargerInterface {",
                "  /** The wallet. */",
                "  #[Inject]",
                "  private readonly Wallet $wallet;",
                "  public const int MAX = 100, MIN = 0;",
                "  public string $full {",
                "    get => $this->a;",
                "    set(string $v) { $this->a = $v; }",
                "  }",
                "  private(set) int $counter = 0;",
                "  const LIMIT = true ? 10 : 20;",
                "  public static function make(int $limit): static { return new static($limit); }",
                "  public function __construct(",
                "    private Logger $logger,",
                "    protected(set) string $tag,",
                "    public array &$items,",
                "    int $plain,",
                "  ) {}",
                "}",
                "function helper(int $x): int { return $x * 2; }",
                "}",
            ]
            .join("\n"),
        );
        // The indexing walk computes every fact retrieval and the resolver
        // read; only the graph-free search walk leaves the resolver's own
        // facts at their defaults.
        let fragments = extract_for_indexing(&source, ChunkOptions::default())
            .expect("php extraction")
            .fragments;
        let expected: [(&str, SymbolType, &str, &str, Option<&str>); 16] = [
            (
                "ChargerInterface",
                SymbolType::Interface,
                "App",
                "interface ChargerInterface",
                Some("Charges a guest."),
            ),
            (
                "charge",
                SymbolType::Function,
                "App::ChargerInterface",
                "public function charge(int $cents): bool",
                None,
            ),
            (
                "Loggable",
                SymbolType::Interface,
                "App",
                "trait Loggable",
                None,
            ),
            (
                "log",
                SymbolType::Function,
                "App::Loggable",
                "public function log(string $msg): void",
                None,
            ),
            (
                "ChargeStatus",
                SymbolType::Enum,
                "App",
                "enum ChargeStatus: string",
                None,
            ),
            (
                "Paid",
                SymbolType::Value,
                "App::ChargeStatus",
                "case Paid = 'paid'",
                None,
            ),
            (
                "make",
                SymbolType::Function,
                "App::BaseCharger",
                "public static function make(int $limit): static",
                None,
            ),
            (
                "wallet",
                SymbolType::Value,
                "App::BaseCharger",
                "private readonly Wallet $wallet",
                Some("The wallet."),
            ),
            (
                "MAX",
                SymbolType::Value,
                "App::BaseCharger",
                "public const int MAX = 100",
                None,
            ),
            (
                "LIMIT",
                SymbolType::Value,
                "App::BaseCharger",
                "const LIMIT = true ? 10 : 20",
                None,
            ),
            (
                "items",
                SymbolType::Value,
                "App::BaseCharger",
                "public array &$items",
                None,
            ),
            (
                "full",
                SymbolType::Value,
                "App::BaseCharger",
                "public string $full",
                None,
            ),
            (
                "counter",
                SymbolType::Value,
                "App::BaseCharger",
                "private(set) int $counter = 0",
                None,
            ),
            (
                "logger",
                SymbolType::Value,
                "App::BaseCharger",
                "private Logger $logger",
                None,
            ),
            (
                "tag",
                SymbolType::Value,
                "App::BaseCharger",
                "protected(set) string $tag",
                None,
            ),
            (
                "helper",
                SymbolType::Function,
                "App",
                "function helper(int $x): int",
                None,
            ),
        ];
        for (name, kind, scope, signature, documentation) in expected {
            assert_eq!(
                test_metadata(named(&fragments, name)).cloned(),
                Some(EntityMetadata::Code(CodeMetadata {
                    symbol_type: Some(kind),
                    symbol_name: Some(name.to_owned()),
                    scope: Some(scope.to_owned()),
                    signature: Some(signature.to_owned()),
                    visibility: None,
                    language: Some(CodeLanguage::Php),
                    documentation: documentation.map(str::to_owned),
                    // Every function in the table takes one parameter.
                    arity: (kind == SymbolType::Function).then_some(1),
                    is_exported: false,
                    is_declaration: false,
                    is_conditional: false,
                    package: None,
                    has_internal_linkage: false,
                    // A PHP class, interface or enum introduces the type's
                    // name; a trait only groups members, and the members
                    // inside either never do.
                    declares_type: !signature.starts_with("trait ")
                        && matches!(
                            kind,
                            SymbolType::Class | SymbolType::Enum | SymbolType::Interface
                        ),
                    alias_of: None,
                    object_members: Vec::new(),
                    overwritten_by: None,
                    exported_as: Vec::new(),
                })),
                "{name}"
            );
        }
        assert!(matches!(
            test_metadata(named(&fragments, "App")),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Module),
                scope: None,
                ..
            }))
        ));
        // A lone property spans its whole statement; split constants span one element.
        assert_eq!(
            test_content(named(&fragments, "wallet")),
            Content::Code("#[Inject]\n  private readonly Wallet $wallet;".to_owned())
        );
        assert_eq!(
            test_content(named(&fragments, "MAX")),
            Content::Code("MAX = 100".to_owned())
        );
        // Multi-line signatures keep their source layout, like other languages.
        assert!(matches!(
            test_metadata(named(&fragments, "__construct")),
            Some(EntityMetadata::Code(CodeMetadata { signature: Some(signature), arity: Some(4), .. }))
                if signature.starts_with("public function __construct(\n")
                    && signature.ends_with("int $plain,\n  )")
        ));
        // Both MIN constants are indexed, each under its own scope, and a split
        // element carries only its own declaration.
        let min_constants = fragments
            .iter()
            .filter_map(|fragment| match test_metadata(fragment) {
                Some(EntityMetadata::Code(CodeMetadata {
                    symbol_name: Some(name),
                    scope: Some(scope),
                    signature: Some(signature),
                    ..
                })) if name == "MIN" => Some((scope.as_str(), signature.as_str())),
                _ => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            min_constants,
            HashSet::from([
                ("App::ChargeStatus", "const int MIN = 1"),
                ("App::BaseCharger", "public const int MIN = 0")
            ])
        );
        // The braced namespace covers the whole file, so no plain chunks remain.
        assert!(plain_chunks(&fragments).is_empty());
        // A plain constructor parameter declares no property.
        assert!(fragments.iter().all(|fragment| !matches!(
            test_metadata(fragment),
            Some(EntityMetadata::Code(CodeMetadata { symbol_name: Some(name), .. })) if name == "plain"
        )));
    }

    #[test]
    fn extracts_php_symbols_from_templates_mixing_html() {
        let source = test_source(
            FileFormat::Php,
            "view.phtml",
            &[
                "<html><body>",
                "<?php",
                "function title(string $name): string { return ucfirst($name); }",
                "?>",
                "<h1><?= title('home') ?></h1>",
                "<?php class Widget { public function render(): void {} } ?>",
                "</body></html>",
            ]
            .join("\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("phtml extraction");
        assert!(matches!(
            test_metadata(named(&fragments, "title")),
            Some(EntityMetadata::Code(CodeMetadata { signature: Some(signature), .. }))
                if signature == "function title(string $name): string"
        ));
        assert!(matches!(
            test_metadata(named(&fragments, "render")),
            Some(EntityMetadata::Code(CodeMetadata { scope: Some(scope), .. })) if scope == "Widget"
        ));
        // Template markup between declarations stays searchable.
        assert_eq!(
            plain_chunks(&fragments),
            [
                "<html><body>\n<?php",
                "?>\n<h1><?= title('home') ?></h1>\n<?php",
                "?>\n</body></html>"
            ]
        );
    }

    #[test]
    fn keeps_php_statements_outside_declarations_searchable() {
        let text = [
            "<?php",
            "namespace App;",
            "",
            "use App\\Billing\\Key;",
            "",
            "/** Reads the key. */",
            "function key(): string { return getenv('BILLING_KEY'); }",
            "",
            "echo key();",
        ]
        .join("\n");
        let source = test_source(FileFormat::Php, "bootstrap.php", &text);
        let fragments = extract(&source, ChunkOptions::default()).expect("php extraction");
        assert!(matches!(
            test_metadata(named(&fragments, "key")),
            Some(EntityMetadata::Code(CodeMetadata { documentation: Some(doc), .. }))
                if doc == "Reads the key."
        ));
        // Imports and statements become chunks, while the docblock stays with
        // its function and bare open tags are skipped.
        assert_eq!(
            plain_chunks(&fragments),
            ["use App\\Billing\\Key;", "echo key();"]
        );
        for fragment in &fragments {
            let Range::Text(range) = fragment.source_range() else {
                panic!("text range");
            };
            let (Content::Code(content) | Content::Text(content)) = test_content(fragment) else {
                panic!("text content");
            };
            assert_eq!(
                &text[range.start_byte_offset()..range.end_byte_offset()],
                content
            );
        }
        assert!(
            fragments
                .iter()
                .enumerate()
                .all(|(index, fragment)| fragment.index() == index)
        );
    }

    #[test]
    fn keeps_comments_between_split_php_elements_searchable() {
        let source = test_source(
            FileFormat::Php,
            "constants.php",
            &[
                "<?php",
                "/** Shared documentation. */",
                "const /* ALPHA_MARKER */ A = 1,",
                "      /* BETA_MARKER */ B = 2;",
            ]
            .join("\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("php extraction");
        for name in ["A", "B"] {
            assert!(
                matches!(
                    test_metadata(named(&fragments, name)),
                    Some(EntityMetadata::Code(CodeMetadata { documentation: Some(doc), .. }))
                        if doc == "Shared documentation."
                ),
                "{name}"
            );
        }
        // Only the statement's documentation is covered. Comments between
        // elements stay searchable, and the trailing `;` is not a chunk.
        assert_eq!(
            plain_chunks(&fragments),
            ["const /* ALPHA_MARKER */", ",\n      /* BETA_MARKER */"]
        );
    }

    fn plain_chunks(fragments: &[ExtractedEntity]) -> Vec<String> {
        fragments
            .iter()
            .filter(|fragment| test_metadata(fragment).is_none())
            .map(|fragment| match test_content(fragment) {
                Content::Code(text) | Content::Text(text) => text,
                content @ Content::Image(_) => panic!("unexpected content {content:?}"),
            })
            .collect()
    }

    // The three languages are one regression: the same extractor reads each
    // metadata field, and the assertions compare side by side.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn preserves_c_go_and_python_language_specific_metadata() {
        let c_source = test_source(
            FileFormat::C,
            "fixture.c",
            "typedef struct Widget { int value; } Widget;\nstatic int add(int a, int b) { return a + b; }",
        );
        let c = extract(&c_source, ChunkOptions::default()).expect("c extraction");
        assert_eq!(
            test_metadata(named(&c, "Widget")).cloned(),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Class),
                symbol_name: Some("Widget".to_owned()),
                scope: None,
                signature: Some("typedef struct Widget {} Widget".to_owned()),
                visibility: None,
                language: Some(CodeLanguage::C),
                documentation: None,
                arity: None,
                is_exported: false,
                is_declaration: false,
                is_conditional: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                alias_of: None,
                object_members: Vec::new(),
                overwritten_by: None,
                exported_as: Vec::new(),
            }))
        );
        assert!(matches!(
            &test_metadata(named(&c, "add")),
            Some(EntityMetadata::Code(CodeMetadata { signature: Some(signature), .. })) if signature == "static int add(int a, int b)"
        ));

        let go_source = test_source(
            FileFormat::Go,
            "fixture.go",
            &[
                "package demo",
                "type Widget struct { value int }",
                "func (w *Widget) Value() int { return w.value }",
                "type Queue[Item any] struct {}",
                "func (q *Queue[Item]) Take(x Item) {}",
                "type Reader interface { Read() string }",
            ]
            .join("\n"),
        );
        let go = extract(&go_source, ChunkOptions::default()).expect("go extraction");
        assert!(matches!(
            test_metadata(named(&go, "Take")),
            Some(EntityMetadata::Code(meta)) if meta.scope.as_deref() == Some("Queue")
        ));
        assert_eq!(
            test_metadata(named(&go, "Value")).cloned(),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                symbol_name: Some("Value".to_owned()),
                scope: Some("Widget".to_owned()),
                signature: Some("func (w *Widget) Value() int".to_owned()),
                visibility: None,
                language: Some(CodeLanguage::Go),
                documentation: None,
                arity: Some(0),
                is_exported: false,
                is_declaration: false,
                is_conditional: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                alias_of: None,
                object_members: Vec::new(),
                overwritten_by: None,
                exported_as: Vec::new(),
            }))
        );
        assert!(matches!(
            &test_metadata(named(&go, "Reader")),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Interface),
                ..
            }))
        ));
        assert!(matches!(
            &test_metadata(named(&go, "Read")),
            Some(EntityMetadata::Code(CodeMetadata { scope: Some(scope), .. })) if scope == "Reader"
        ));

        let python_source = test_source(
            FileFormat::Python,
            "fixture.py",
            "class Service:\n    @staticmethod\n    async def fetch(value: str) -> str:\n        return value",
        );
        let python = extract(&python_source, ChunkOptions::default()).expect("python extraction");
        assert_eq!(
            test_metadata(named(&python, "fetch")).cloned(),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                symbol_name: Some("fetch".to_owned()),
                scope: Some("Service".to_owned()),
                signature: Some("async def fetch(value: str) -> str:".to_owned()),
                visibility: None,
                language: Some(CodeLanguage::Python),
                documentation: None,
                arity: Some(1),
                is_exported: false,
                is_declaration: false,
                is_conditional: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                alias_of: None,
                object_members: Vec::new(),
                overwritten_by: None,
                exported_as: Vec::new(),
            }))
        );
    }

    #[test]
    fn signatures_preserve_direct_exports_without_implementation_bodies() {
        let source = test_source(
            FileFormat::TypeScript,
            "signatures.ts",
            &[
                "export class Service {",
                "  static create() { return new Service(); }",
                "  private load = async (id: number) => { return id; };",
                "}",
                "export default async function start() { return new Service(); }",
                "export const read = (id: number) => id + 1, write = async () => { return 2; };",
                "const settings = { hidden: 'implementation' };",
                "export const wrapped = memo((id: number) => { return id; });",
                "export declare function declared(value: string): void;",
                "function configure(options = { mode: 'strict  mode' }) { return options; }",
            ]
            .join("\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("typescript extraction");
        for (name, expected) in [
            ("Service", "export class Service"),
            ("create", "static create()"),
            ("load", "private load = async (id: number) =>"),
            ("start", "export default async function start()"),
            ("read", "export const read = (id: number) =>"),
            ("write", "export const write = async () =>"),
            ("settings", "const settings = {}"),
            ("wrapped", "export const wrapped = memo((id: number) => {})"),
            (
                "declared",
                "export declare function declared(value: string): void",
            ),
            (
                "configure",
                "function configure(options = { mode: 'strict  mode' })",
            ),
        ] {
            assert_eq!(signature(&fragments, name), expected, "{name}");
        }
    }

    #[test]
    fn signatures_exclude_python_decorators_and_their_arguments() {
        let source = test_source(
            FileFormat::Python,
            "signatures.py",
            &[
                "@registered(name=\"Service  API\")",
                "class Service:",
                "    @staticmethod",
                "    @route(\"a  b\")",
                "    async def fetch(value: str) -> str:",
                "        return value",
            ]
            .join("\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("python extraction");
        assert_eq!(signature(&fragments, "Service"), "class Service:");
        assert_eq!(
            signature(&fragments, "fetch"),
            "async def fetch(value: str) -> str:"
        );
    }

    #[test]
    fn signatures_exclude_rust_diagnostic_messages() {
        let source = test_source(
            FileFormat::Rust,
            "signatures.rs",
            "#[diagnostic::on_unimplemented(note = \"consider adding Serialize to your type\")]\npub trait Serialize {}",
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("rust extraction");
        assert_eq!(signature(&fragments, "Serialize"), "pub trait Serialize");
    }

    #[test]
    fn signatures_exclude_rust_attributes_and_preserve_visibility_and_documentation() {
        let source = test_source(
            FileFormat::Rust,
            "signatures.rs",
            &[
                "#[must_use = \"use  the result\"]",
                "// Load a value.",
                "#[inline]",
                "/// Keep the result.",
                "pub(crate) async unsafe fn load(value: usize) -> usize { value }",
                "pub fn plain() {}",
            ]
            .join("\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("rust extraction");
        assert_eq!(
            signature(&fragments, "load"),
            "pub(crate) async unsafe fn load(value: usize) -> usize"
        );
        assert_eq!(signature(&fragments, "plain"), "pub fn plain()");
        assert!(matches!(
            test_metadata(named(&fragments, "load")),
            Some(EntityMetadata::Code(CodeMetadata { documentation: Some(doc), .. }))
                if doc == "Load a value.\nKeep the result."
        ));
    }

    /// Retrieval and the resolver read different facts: the graph-free walk
    /// keeps every entity and its text, and leaves the resolver's own facts at
    /// their defaults instead of computing what it would drop.
    fn graph_facts_cleared(metadata: Option<&EntityMetadata>) -> Option<EntityMetadata> {
        let mut metadata = metadata.cloned()?;
        if let EntityMetadata::Code(code) = &mut metadata {
            code.has_internal_linkage = false;
            code.declares_type = false;
            code.alias_of = None;
            code.object_members.clear();
            code.overwritten_by = None;
            code.exported_as.clear();
        }
        Some(metadata)
    }

    #[test]
    fn skipping_graph_collection_keeps_every_entity() {
        let source = test_source(
            FileFormat::Rust,
            "skip.rs",
            "fn caller() { callee(); }\nfn callee() {}\nstruct Api;\nimpl Api { fn run(&self) {} }\n",
        );
        let with_graph =
            extract_for_indexing(&source, ChunkOptions::default()).expect("graph extraction");
        let without = crate::extraction::extract_without_graph(&source, ChunkOptions::default())
            .expect("graph-free extraction");
        assert!(
            with_graph.graph.is_some(),
            "indexing a graph workspace collects a graph"
        );
        assert!(
            without.graph.is_none(),
            "a graph-free workspace must not collect one"
        );
        assert_eq!(
            without.fragments.len(),
            with_graph.fragments.len(),
            "the entity set must not depend on the graph setting"
        );
        for (without, with_graph) in without.fragments.iter().zip(&with_graph.fragments) {
            assert_eq!(without.content, with_graph.content, "indexed text");
            assert_eq!(without.source_range, with_graph.source_range, "text range");
            assert_eq!(
                graph_facts_cleared(test_metadata(without)),
                graph_facts_cleared(test_metadata(with_graph)),
                "retrieval metadata"
            );
        }
        assert!(
            without.fragments.iter().all(|fragment| matches!(
                test_metadata(fragment),
                Some(EntityMetadata::Code(CodeMetadata {
                    has_internal_linkage: false,
                    declares_type: false,
                    alias_of: None,
                    object_members,
                    overwritten_by: None,
                    exported_as,
                    ..
                })) if object_members.is_empty() && exported_as.is_empty()
            )),
            "a graph-free walk leaves the resolver's facts at their defaults"
        );
        // The graph-setting must not change the facts the resolver reads either.
        assert!(
            with_graph.fragments.iter().any(|fragment| matches!(
                test_metadata(fragment),
                Some(EntityMetadata::Code(CodeMetadata {
                    declares_type: true,
                    ..
                }))
            )),
            "the struct introduces its type's name"
        );
    }

    #[test]
    fn unused_initializer_entities_keep_the_files_other_text_searchable() {
        // `ready` owns the initializer's call, so the walk emits it as an
        // entity. The file used to fall back to its whole text; the entities
        // alone would drop the constant beside them from retrieval.
        let source = test_source(
            FileFormat::Cpp,
            "marker.cpp",
            concat!(
                "#include \"api.h\"\n",
                "const char *marker = \"needle\";\n",
                "int ready = initialize();\n",
            ),
        );
        for fragments in [
            extract_for_indexing(&source, ChunkOptions::default())
                .expect("graph extraction")
                .fragments,
            crate::extraction::extract_without_graph(&source, ChunkOptions::default())
                .expect("graph-free extraction")
                .fragments,
        ] {
            assert!(
                fragments.iter().any(|fragment| matches!(
                    &fragment.content,
                    Content::Code(content) if content.contains("needle")
                )),
                "the constant stays searchable beside the initializer entity"
            );
            assert!(
                fragments.iter().any(|fragment| matches!(
                    &fragment.content,
                    Content::Code(content) if content.contains("#include \"api.h\"")
                )),
                "the include stays searchable"
            );
            assert!(
                fragments.iter().any(|fragment| matches!(
                    test_metadata(fragment),
                    Some(EntityMetadata::Code(CodeMetadata {
                        symbol_name: Some(name),
                        ..
                    })) if name == "ready"
                )),
                "the initializer stays an entity"
            );
        }
    }

    #[test]
    fn a_local_objects_properties_do_not_shadow_the_files_own_function() {
        // The property is no workspace-level symbol, so its bare name must not
        // enter the enclosing body's local table: `run()` calls the file's
        // function, not the object's property.
        let source = test_source(
            FileFormat::JavaScript,
            "shadow.js",
            concat!(
                "function run() {}\n",
                "function outer() {\n",
                "  const local = { run: () => {} };\n",
                "  run();\n",
                "}\n",
            ),
        );
        let extracted =
            extract_for_indexing(&source, ChunkOptions::default()).expect("graph extraction");
        assert!(
            !extracted.fragments.iter().any(|fragment| matches!(
                test_metadata(fragment),
                Some(EntityMetadata::Code(CodeMetadata {
                    symbol_name: Some(name),
                    scope: Some(scope),
                    ..
                })) if name == "run" && scope.contains("local")
            )),
            "a local object's property is not an entity"
        );
        let graph = extracted.graph.expect("code sources carry a graph");
        let calls = graph
            .resolved
            .iter()
            .filter(|edge| edge.ref_name == "run" && edge.receiver_name.is_none())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1, "the bare call is the outer body's only one");
        assert_ne!(
            calls[0].target_index, calls[0].source_index,
            "the call must not bind the property that overwrote its name"
        );
    }

    #[test]
    fn object_literal_members_keep_last_property_wins_at_scale() {
        // Every key but the last is overwritten by a later property of its
        // name: one scan of the literal answers all of them.
        use std::fmt::Write as _;

        let mut literal = String::from("export const api = {\n");
        for index in 0..600 {
            write!(
                literal,
                "  run{index}: first{index},\n  run{index}: second{index},\n"
            )
            .expect("append to a string");
        }
        literal.push_str("};\nfunction second0() {}\nfunction first0() {}\n");
        let source = test_source(FileFormat::TypeScript, "scale.ts", &literal);
        let extracted =
            extract_for_indexing(&source, ChunkOptions::default()).expect("graph extraction");
        let metadata = extracted
            .fragments
            .iter()
            .filter_map(test_metadata)
            .find_map(|metadata| match metadata {
                EntityMetadata::Code(code) if code.symbol_name.as_deref() == Some("api") => {
                    Some(code)
                }
                _ => None,
            })
            .expect("the object stays an entity");
        assert_eq!(
            metadata.object_members.len(),
            600,
            "one alias per key, the later property of each name replacing the earlier"
        );
        assert_eq!(
            metadata.object_members[0],
            MemberAlias {
                name: "run0".to_owned(),
                target: "second0".to_owned(),
            },
            "the later property of a key states the member's value"
        );
    }

    #[test]
    fn nested_calls_inside_arguments_reach_the_graph() {
        // `outer(inner())` must report both calls: the walk descends
        // declarations only, so the inner call is reachable solely through
        // the outer call's argument subtree.
        let source = test_source(
            FileFormat::Rust,
            "nested_calls.rs",
            "fn inner() {}\nfn outer(_: ()) {}\nfn caller() { outer(inner()); }\n",
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let mut targets: Vec<usize> = graph
            .resolved
            .iter()
            .map(|edge| edge.target_index)
            .collect();
        targets.sort_unstable();
        assert_eq!(
            targets,
            vec![0, 1],
            "caller must reach both inner and outer"
        );
        assert!(graph.pending.is_empty());
    }

    #[test]
    fn nested_calls_inside_receivers_reach_the_graph() {
        // `factory().run()` spells its member on a call result: the callee text
        // is not identifier-like, so no edge names `run`, but the receiver's
        // own call is only reachable through the call node's subtree.
        use super::{Parser, WalkContext, grammar, resolve_adapter};
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::Rust,
            "chained_calls.rs",
            concat!(
                "struct Api;\n",
                "fn factory() -> Api { Api }\n",
                "impl Api { fn run(&self) {} }\n",
                "fn caller() { factory().run(); }\n",
            ),
        );
        let adapter = resolve_adapter(FileFormat::Rust).expect("rust adapter");
        let language = grammar(FileFormat::Rust, false).expect("rust grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("grammar loads");
        let tree = parser.parse(&source.text, None).expect("source parses");

        let mut entities = Vec::new();
        let mut graph_context = WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            adapter,
            source.text.as_bytes(),
            &[],
            &mut entities,
            &mut graph_context,
            FileFormat::Rust,
        );

        let calls: Vec<&str> = graph_context
            .name_edges()
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| edge.ref_name.as_str())
            .collect();
        assert_eq!(
            calls,
            vec!["factory"],
            "only the receiver's own call is a bindable name"
        );
    }

    #[test]
    fn empty_brace_initializer_queues_no_nameless_construction() {
        // `const Wallet& wallet = {}` spells no type at its initializer, yet
        // error recovery keeps a zero-width `type_identifier` there. Reading
        // that empty text as a type name queues a reference spelled `""`, and
        // the graph write then rejects the file as a whole with
        // "ID or reference name is empty".
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::Cpp,
            "empty_initializer.cpp",
            concat!(
                "struct Wallet {\n",
                "    int id;\n",
                "};\n",
                "int run(const Wallet& wallet = {}, int limit = 0) { return limit; }\n",
            ),
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let nameless: Vec<&str> = graph
            .pending
            .iter()
            .filter(|reference| reference.ref_kind == GraphEdgeKind::Calls)
            .map(|reference| reference.ref_name.as_str())
            .filter(|name| name.trim().is_empty())
            .collect();
        assert!(
            nameless.is_empty(),
            "an empty brace initializer must queue no nameless call reference"
        );
    }

    #[test]
    fn recovery_declarator_binds_no_nameless_name() {
        // An export macro between `class` and the class name leaves the body's
        // statements in error recovery, and a call through a function pointer
        // inside a nested type then leaves a zero-width declarator behind. A
        // `declares` reference spelled `""` fails the whole file's graph write
        // with "ID or reference name is empty".
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::Cpp,
            "recovered_declarator.cpp",
            concat!(
                "class LEVELDB_EXPORT Iterator {\n",
                " public:\n",
                "  struct CleanupNode {\n",
                "    void Run() {\n",
                "      (*function)(arg1, arg2);\n",
                "    }\n",
                "  };\n",
                "};\n",
            ),
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let nameless: Vec<&str> = graph
            .pending
            .iter()
            .filter(|reference| reference.ref_kind == GraphEdgeKind::Declares)
            .map(|reference| reference.ref_name.as_str())
            .filter(|name| name.trim().is_empty())
            .collect();
        assert!(
            nameless.is_empty(),
            "a recovered declarator must bind no nameless declares reference"
        );
    }

    #[test]
    fn php_member_and_static_calls_reach_the_graph() {
        // PHP names the method in its own field, so the receiver must be
        // rejoined. Code that runs nothing at the site (attribute arguments,
        // first-class callables, inline class and closure definitions) is no
        // call, matching the outline. Each element of a split statement owns
        // its own initializer.
        use super::{Parser, WalkContext, grammar, resolve_adapter};
        use crate::domain::GraphEdgeKind;

        let source = concat!(
            "<?php\n",
            "class Svc {\n",
            "    #[Assert(new Length(5))]\n",
            "    public function run() {\n",
            "        $this->repo->find();\n",
            "        $this?->log?->flush();\n",
            "        Audit::record();\n",
            "        \\App\\Audit::trace();\n",
            "        $this->factory()->make();\n",
            "        $cb = helper(...);\n",
            "        $anon = new class {};\n",
            "        (function () { iife(); })();\n",
            "        self::boot();\n",
            "        static::create();\n",
            "        parent::__construct();\n",
            "        return [new static(), new self(), new parent()];\n",
            "    }\n",
            "}\n",
            "const A = new Foo, B = new Bar;\n",
        );
        let adapter = resolve_adapter(FileFormat::Php).expect("php adapter");
        let language = grammar(FileFormat::Php, false).expect("php grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("grammar loads");
        let tree = parser.parse(source, None).expect("source parses");

        let mut entities = Vec::new();
        let mut graph_context = WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            adapter,
            source.as_bytes(),
            &[],
            &mut entities,
            &mut graph_context,
            FileFormat::Php,
        );

        let owner = |name: &str| {
            entities
                .iter()
                .position(|entity| entity.name.as_deref() == Some(name))
                .expect("entity exists")
        };
        let calls: Vec<(usize, &str, Option<&str>)> = graph_context
            .name_edges()
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| {
                (
                    edge.owner_index,
                    edge.ref_name.as_str(),
                    edge.receiver_name.as_deref(),
                )
            })
            .collect();
        let run = owner("run");
        assert_eq!(
            calls,
            vec![
                (run, "find", Some("$this.repo")),
                (run, "flush", Some("$this.log")),
                (run, "record", Some("Audit")),
                (run, "trace", Some("\\App\\Audit")),
                (run, "make", Some("$this->factory()")),
                (run, "factory", Some("$this")),
                (run, "iife", None),
                (run, "boot", Some("self")),
                (run, "create", Some("static")),
                (run, "__construct", Some("parent")),
                (owner("A"), "Foo", None),
                (owner("B"), "Bar", None),
            ]
        );
    }

    #[test]
    fn php_member_calls_never_bind_to_same_named_functions() {
        // A method call keeps its receiver even when the resolver cannot read
        // it, so it stays pending instead of binding to the global `record()`.
        let source = test_source(
            FileFormat::Php,
            "audit.php",
            concat!(
                "<?php\n",
                "function record() {}\n",
                "class Audit { public static function record() {} }\n",
                "function run() {\n",
                "    \\Audit::record();\n",
                "    $this->factory()->record();\n",
                "    $this->{'record'}();\n",
                "    record();\n",
                "}\n",
            ),
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let resolved: Vec<(usize, Option<&str>)> = graph
            .resolved
            .iter()
            .filter(|edge| edge.ref_kind == crate::domain::GraphEdgeKind::Calls)
            .map(|edge| (edge.line, edge.raw_text.as_deref()))
            .collect();
        assert_eq!(
            resolved,
            vec![(8, Some("record"))],
            "only the plain call binds"
        );
        let pending: Vec<(&str, Option<&str>)> = graph
            .pending
            .iter()
            .filter(|edge| edge.ref_kind == crate::domain::GraphEdgeKind::Calls)
            .map(|edge| (edge.ref_name.as_str(), edge.receiver_name.as_deref()))
            .collect();
        assert_eq!(
            pending,
            vec![
                ("record", Some("\\Audit")),
                ("record", Some("$this->factory()")),
                ("factory", Some("$this")),
            ]
        );
    }

    #[test]
    fn nested_calls_stay_inside_their_owning_entity() {
        // The container's scan skips member subtrees, so `outer(inner())`
        // inside a method is claimed once — by the method — instead of being
        // duplicated by the class that also encloses the site.
        let source = test_source(
            FileFormat::Java,
            "Boundary.java",
            "class A { void run() { outer(inner()); } }\n",
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let mut calls: Vec<&str> = graph
            .pending
            .iter()
            .filter(|edge| edge.ref_kind == crate::domain::GraphEdgeKind::Calls)
            .map(|edge| edge.ref_name.as_str())
            .collect();
        calls.sort_unstable();
        assert_eq!(
            calls,
            vec!["inner", "outer"],
            "one owner per site: {:?}",
            graph.pending
        );
        assert!(graph.resolved.is_empty(), "resolved: {:?}", graph.resolved);
    }

    #[test]
    fn type_scoped_member_names_do_not_bind_from_file_scope() {
        // `import { run }` plus `class A { run() {} }`: the member is not a
        // file-level name, so `caller`'s bare `run()` must stay pending rather
        // than claim `A::run` before the resolver weighs the import.
        let source = test_source(
            FileFormat::TypeScript,
            "shadow.ts",
            "import { run } from './other';\nclass A { run() {} }\nfunction caller() { run(); }\n",
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        assert!(graph.resolved.is_empty(), "resolved: {:?}", graph.resolved);
        assert!(
            graph.pending.iter().any(|edge| {
                edge.ref_kind == crate::domain::GraphEdgeKind::Calls && edge.ref_name == "run"
            }),
            "pending: {:?}",
            graph.pending
        );
    }

    #[test]
    fn overload_calls_keep_their_arity() {
        // `x.run()` and `x.run(1)` may name different overloads; partition must
        // keep both call shapes instead of collapsing to the first one.
        let source = test_source(
            FileFormat::Java,
            "Overload.java",
            "class A { void caller(Api x) { x.run(); x.run(1); } }\n",
        );
        let graph = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .graph
            .expect("code sources carry a graph");
        let mut arities: Vec<Option<usize>> = graph
            .pending
            .iter()
            .filter(|edge| {
                edge.ref_kind == crate::domain::GraphEdgeKind::Calls && edge.ref_name == "run"
            })
            .map(|edge| edge.arity)
            .collect();
        arities.sort_unstable();
        assert_eq!(
            arities,
            vec![Some(0), Some(1)],
            "pending: {:?}",
            graph.pending
        );
    }

    #[test]
    fn java_entities_record_the_package_their_source_declares() {
        // A Java name carries no package, so the declaring file's package is
        // the only evidence that tells two same-named classes apart.
        let source = test_source(
            FileFormat::Java,
            "src/main/java/example/java/util/List.java",
            "package example.java.util;\n\npublic class List {\n  public void add(int value) {\n  }\n}\n",
        );
        let entities = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .fragments;
        for name in ["List", "add"] {
            assert!(
                matches!(
                    test_metadata(named(&entities, name)),
                    Some(EntityMetadata::Code(CodeMetadata { package: Some(package), .. }))
                        if package == "example.java.util"
                ),
                "{name} carries its file's package"
            );
        }

        // A source without the declaration is in the default package, which is
        // evidence, unlike a package no index recorded.
        let source = test_source(FileFormat::Java, "List.java", "public class List {\n}\n");
        let entities = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .fragments;
        assert!(
            matches!(
                test_metadata(named(&entities, "List")),
                Some(EntityMetadata::Code(CodeMetadata { package: Some(package), .. }))
                    if package.is_empty()
            ),
            "the default package is an empty declaration"
        );
    }

    #[test]
    fn java_package_names_ignore_comments_and_formatting() {
        // The grammar allows comments and linebreaks between a package
        // declaration's identifiers; the package a file is known by is their
        // dotted name, so an ordinary `import com.acme.Util;` still matches
        // the file that declares it.
        for declaration in [
            "package com /* note */ . acme;",
            "package /* lead */ com.acme;",
            "package com.\n  acme;",
        ] {
            let source = test_source(
                FileFormat::Java,
                "src/main/java/com/acme/Util.java",
                &format!("{declaration}\n\npublic class Util {{\n}}\n"),
            );
            let entities = extract_for_indexing(&source, ChunkOptions::default())
                .expect("extraction")
                .fragments;
            assert!(
                matches!(
                    test_metadata(named(&entities, "Util")),
                    Some(EntityMetadata::Code(CodeMetadata { package: Some(package), .. }))
                        if package == "com.acme"
                ),
                "`{declaration}` records `com.acme`"
            );
        }
    }

    #[test]
    fn documentation_preserves_rust_doc_attributes_in_source_order() {
        let source = test_source(
            FileFormat::Rust,
            "docs.rs",
            r###"/// First paragraph.
#[doc = "Searchable\n\"quoted\" \x74ext \u{4E2D}\\path"]
#[diagnostic::on_unimplemented(note = "diagnostic_only")]
#[doc = r##"Raw // text with "quotes" and #[markers]."##]
/** Last paragraph. */
pub trait Documented {}
#[doc(hidden)]
#[deprecated(note = "deprecated_only")]
pub fn undocumented() {}"###,
        );
        let entities = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .fragments;
        let entity = named(&entities, "Documented");
        assert_source_backed(&source, entity);
        let Some(EntityMetadata::Code(metadata)) = test_metadata(entity) else {
            panic!("code metadata expected");
        };
        assert_eq!(
            metadata.documentation.as_deref(),
            Some(
                "First paragraph.\nSearchable\n\"quoted\" text 中\\path\nRaw // text with \"quotes\" and #[markers].\nLast paragraph."
            )
        );
        assert_eq!(metadata.signature.as_deref(), Some("pub trait Documented"));
        assert!(matches!(
            test_metadata(named(&entities, "undocumented")),
            Some(EntityMetadata::Code(CodeMetadata {
                documentation: None,
                ..
            }))
        ));
    }

    #[test]
    fn documentation_follows_declaration_wrappers() {
        let fixtures = [
            (
                FileFormat::JavaScript,
                "docs.js",
                "/** Searchable documentation. */\nexport function read() {}",
                "read",
            ),
            (
                FileFormat::JavaScript,
                "docs.js",
                "/** Searchable documentation. */\nexport const read = () => {};",
                "read",
            ),
            (
                FileFormat::TypeScript,
                "docs.ts",
                "/** Searchable documentation. */\nexport declare function read(): void;",
                "read",
            ),
            (
                FileFormat::TypeScript,
                "docs.ts",
                "/** Searchable documentation. */\nexport default class Service {}",
                "Service",
            ),
            (
                FileFormat::Go,
                "docs.go",
                "package demo\n// Searchable documentation.\ntype Service struct {}",
                "Service",
            ),
            (
                FileFormat::C,
                "docs.c",
                "/** Searchable documentation. */\nstruct Service {};",
                "Service",
            ),
            (
                FileFormat::Cpp,
                "docs.cpp",
                "/** Searchable documentation. */\nclass Service {};",
                "Service",
            ),
            (
                FileFormat::Java,
                "Docs.java",
                "/** Searchable documentation. */\n@Deprecated\nclass Service {}",
                "Service",
            ),
            (
                FileFormat::Python,
                "docs.py",
                "# Searchable documentation.\n@registered\nclass Service:\n    pass",
                "Service",
            ),
        ];
        let mut missing = Vec::new();
        for (format, path, text, name) in fixtures {
            let source = test_source(format, path, text);
            let entities = extract_for_indexing(&source, ChunkOptions::default())
                .expect("extraction")
                .fragments;
            let entity = named(&entities, name);
            assert_source_backed(&source, entity);
            let Some(EntityMetadata::Code(metadata)) = test_metadata(entity) else {
                panic!("code metadata expected");
            };
            if metadata.documentation.as_deref() != Some("Searchable documentation.") {
                missing.push((format, text, metadata.documentation.clone()));
            }
            assert!(
                !metadata
                    .signature
                    .as_deref()
                    .expect("signature")
                    .contains("Searchable")
            );
        }
        assert!(missing.is_empty(), "missing documentation: {missing:#?}");
    }

    #[test]
    fn documentation_keeps_rust_inner_docs_on_their_owner() {
        let source = test_source(
            FileFormat::Rust,
            "docs.rs",
            "//! Crate documentation.\n#![doc = \"Crate details.\"]\n/// Module summary.\npub mod service {\n    //! Inner module summary.\n    #![doc = \"Additional module details.\"]\n    /*! Final module details. */\n    pub fn undocumented() {}\n}",
        );
        let entities = extract_for_indexing(&source, ChunkOptions::default())
            .expect("extraction")
            .fragments;
        assert!(matches!(
            test_metadata(named(&entities, "service")),
            Some(EntityMetadata::Code(CodeMetadata { documentation: Some(doc), .. }))
                if doc == "Crate documentation.\nCrate details.\nModule summary.\nInner module summary.\nAdditional module details.\nFinal module details."
        ));
        assert!(matches!(
            test_metadata(named(&entities, "undocumented")),
            Some(EntityMetadata::Code(CodeMetadata {
                documentation: None,
                ..
            }))
        ));
    }

    #[test]
    fn documentation_decodes_rust_strings_without_interpreting_other_attributes() {
        let fixtures = [
            (
                r#"#[ /* comment */ doc = r"literal \n text"]"#,
                Some(r"literal \n text"),
            ),
            (
                r#"#[doc = "first\tsecond\r\nthird\0end\'"]"#,
                Some("first\tsecond\r\nthird\0end'"),
            ),
            ("#[doc = \"first\\\n    second\"]", Some("firstsecond")),
            ("#[doc = \"first\\\r\n    second\"]", Some("firstsecond")),
            (r#"#[doc = "\u{1F_600}"]"#, Some("😀")),
            (r#"#[doc = "\xFF"]"#, None),
            (r#"#[doc = "\u{D800}"]"#, None),
            (r#"#[doc = "\q"]"#, None),
            (r#"#[doc = include_str!("external.md")]"#, None),
            (r#"#[tool::doc = "attribute_only"]"#, None),
            (r#"#[other(doc = "attribute_only")]"#, None),
            (r#"#[doc(alias = "attribute_only")]"#, None),
        ];
        for (attribute, expected) in fixtures {
            let source = test_source(
                FileFormat::Rust,
                "docs.rs",
                &format!("{attribute}\npub fn read() {{}}"),
            );
            let entities = extract_for_indexing(&source, ChunkOptions::default())
                .expect("extraction")
                .fragments;
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&entities, "read"))
            else {
                panic!("code metadata expected");
            };
            assert_eq!(metadata.documentation.as_deref(), expected, "{attribute}");
            assert_eq!(metadata.signature.as_deref(), Some("pub fn read()"));
        }
    }

    #[test]
    fn documentation_does_not_cross_symbol_boundaries() {
        let fixtures = [
            (
                FileFormat::TypeScript,
                "docs.ts",
                "/** Parent docs. */\nexport class Service { read() {} }\nexport function other() {}",
                "Service",
                "Parent docs.",
                &["read", "other"][..],
            ),
            (
                FileFormat::JavaScript,
                "docs.js",
                "/** Wrapper docs. */\nexport /* Local docs. */ function read() {}\nexport function other() {}",
                "read",
                "Wrapper docs.\nLocal docs.",
                &["other"],
            ),
            (
                FileFormat::Go,
                "docs.go",
                "package demo\n// Group docs.\ntype (\n// Local docs.\nService struct {}\n)\ntype Other struct {}",
                "Service",
                "Group docs.\nLocal docs.",
                &["Other"],
            ),
        ];
        for (format, path, text, name, expected, undocumented) in fixtures {
            let source = test_source(format, path, text);
            let entities = extract_for_indexing(&source, ChunkOptions::default())
                .expect("extraction")
                .fragments;
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&entities, name)) else {
                panic!("code metadata expected");
            };
            assert_eq!(
                metadata.documentation.as_deref(),
                Some(expected),
                "{format:?}"
            );
            for name in undocumented {
                assert!(
                    matches!(
                        test_metadata(named(&entities, name)),
                        Some(EntityMetadata::Code(CodeMetadata {
                            documentation: None,
                            ..
                        }))
                    ),
                    "{format:?}: {name}"
                );
            }
        }
    }

    #[test]
    fn signatures_exclude_prose_across_languages() {
        let fixtures = [
            (
                FileFormat::Rust,
                "fixture.rs",
                r##"#[cfg_attr(feature = "std", deprecated(note = r#"use another type ] )"#))]
#[doc = "A human-readable type description."]
pub trait Serialize<T /* prose */>: Sized
where T: Send {
    #[must_use = "remember this type"]
    fn serialize(#[allow(unused, reason = "unused type")] value: T) -> Result<(), Error>;
}"##,
                &[
                    ("Serialize", "pub trait Serialize<T >: Sized where T: Send"),
                    ("serialize", "fn serialize( value: T) -> Result<(), Error>"),
                ][..],
            ),
            (
                FileFormat::TypeScript,
                "fixture.ts",
                r#"export /* exported prose */ default class Service {
    @deprecated("use another type")
    load: (value: string) => Result;
}
export /* export prose */ const read /* binding prose */ = (value: Input /* parameter prose */): Output => value;
interface Options {
    /** Top-level prose. */
    config?: {
        /** Nested type prose. */
        mode: "fast" | "safe";
    };
}"#,
                &[
                    ("Service", "export default class Service"),
                    ("load", "load: (value: string) => Result"),
                    ("read", "export const read = (value: Input ): Output =>"),
                    ("config", "config?: { mode: \"fast\" | \"safe\"; }"),
                ],
            ),
            (
                FileFormat::JavaScript,
                "fixture.js",
                "export /* export prose */ function read(value /* parameter prose */) { return value; }",
                &[("read", "export function read(value )")],
            ),
            (
                FileFormat::Java,
                "Fixture.java",
                r#"@Deprecated(since = "use another type")
public class Service {
    @SuppressWarnings("human type description")
    public String read(@Named("parameter prose") String value /* comment prose */) { return value; }
}"#,
                &[
                    ("Service", "public class Service"),
                    ("read", "public String read( String value )"),
                ],
            ),
            (
                FileFormat::Cpp,
                "fixture.cpp",
                r#"[[deprecated("use another type")]] int read(int value /* prose */) { return value; }"#,
                &[("read", "int read(int value )")],
            ),
            (
                FileFormat::C,
                "fixture.c",
                "__attribute__((deprecated(\"use another type\"))) int/**/read(int value) { return value; }",
                &[("read", "int read(int value)")],
            ),
            (
                FileFormat::Go,
                "fixture.go",
                "package demo\nfunc read(value /* prose */ string) string { return value }",
                &[("read", "func read(value string) string")],
            ),
            (
                FileFormat::Python,
                "fixture.py",
                "@deprecated(\"use another type\")\ndef read(\n    value: str, # parameter prose\n) -> str:\n    return value",
                &[("read", "def read( value: str, ) -> str:")],
            ),
        ];
        for (format, path, text, expected) in fixtures {
            let source = test_source(format, path, text);
            let entities = extract_for_indexing(&source, ChunkOptions::default())
                .expect("code extraction for indexing")
                .fragments;
            for &(name, expected_signature) in expected {
                let entity = named(&entities, name);
                assert_source_backed(&source, entity);
                assert_eq!(
                    signature(&entities, name)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    expected_signature,
                    "{format:?}: {name}"
                );
            }
        }
    }

    #[test]
    fn signatures_preserve_literals_that_look_like_comments_or_attributes() {
        let source = test_source(
            FileFormat::TypeScript,
            "literals.ts",
            r##"export function read(value: "/*type*/" | "//type" = "//type", marker = "#[type]  @type") { return value; }"##,
        );
        let entities = extract_for_indexing(&source, ChunkOptions::default())
            .expect("typescript extraction")
            .fragments;
        assert_eq!(
            signature(&entities, "read"),
            r##"export function read(value: "/*type*/" | "//type" = "//type", marker = "#[type]  @type")"##
        );
    }

    #[test]
    fn classifies_enums_across_languages() {
        let fixtures = [
            (
                FileFormat::C,
                "enum State { READY };",
                "State",
                Some(SymbolType::Enum),
            ),
            (
                FileFormat::C,
                "typedef enum { READY } State;",
                "State",
                Some(SymbolType::Enum),
            ),
            (
                FileFormat::Cpp,
                "enum class State { Ready };",
                "State",
                Some(SymbolType::Enum),
            ),
            (
                FileFormat::Java,
                "enum State { READY }",
                "State",
                Some(SymbolType::Enum),
            ),
            (
                FileFormat::Rust,
                "enum State { Ready }",
                "State",
                Some(SymbolType::Enum),
            ),
            (
                FileFormat::TypeScript,
                "enum State { Ready }",
                "State",
                Some(SymbolType::Enum),
            ),
        ];

        for (format, text, name, expected) in fixtures {
            let source = test_source(format, "fixture", text);
            let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&fragments, name))
            else {
                panic!("expected code metadata for {format:?} {name}");
            };
            assert_eq!(metadata.symbol_type, expected, "{format:?}: {text}");
        }
    }

    #[test]
    fn classifies_classes_interfaces_and_aliases() {
        let fixtures = [
            (
                FileFormat::Cpp,
                "struct User {};",
                "User",
                Some(SymbolType::Class),
            ),
            (
                FileFormat::Java,
                "record User(int id) {}",
                "User",
                Some(SymbolType::Class),
            ),
            (
                FileFormat::Go,
                "package demo\ntype User struct { id int }",
                "User",
                Some(SymbolType::Class),
            ),
            (
                FileFormat::Rust,
                "struct User { id: u64 }",
                "User",
                Some(SymbolType::Class),
            ),
            (
                FileFormat::Rust,
                "impl Read for User { fn read(&self) {} }",
                "User",
                Some(SymbolType::Class),
            ),
            (
                FileFormat::Java,
                "@interface Label {}",
                "Label",
                Some(SymbolType::Interface),
            ),
            (
                FileFormat::Rust,
                "trait Read { fn read(&self); }",
                "Read",
                Some(SymbolType::Interface),
            ),
            (
                FileFormat::TypeScript,
                "interface Read { read(): void; }",
                "Read",
                Some(SymbolType::Interface),
            ),
            (
                FileFormat::C,
                "typedef int UserID;",
                "UserID",
                Some(SymbolType::Alias),
            ),
            (
                FileFormat::Go,
                "package demo\ntype UserID = int",
                "UserID",
                Some(SymbolType::Alias),
            ),
            (
                FileFormat::Rust,
                "type UserID = u64;",
                "UserID",
                Some(SymbolType::Alias),
            ),
            (
                FileFormat::TypeScript,
                "type UserID = number;",
                "UserID",
                Some(SymbolType::Alias),
            ),
        ];

        for (format, text, name, expected) in fixtures {
            let source = test_source(format, "fixture", text);
            let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&fragments, name))
            else {
                panic!("expected code metadata for {format:?} {name}");
            };
            assert_eq!(metadata.symbol_type, expected, "{format:?}: {text}");
        }
    }

    #[test]
    fn classifies_type_declarations_without_value_fallback() {
        let fixtures = [
            (
                FileFormat::Go,
                "package demo\ntype UserID int",
                "UserID",
                Some(SymbolType::Alias),
            ),
            (
                FileFormat::Go,
                "package demo\ntype Handler func()",
                "Handler",
                Some(SymbolType::Alias),
            ),
            (
                FileFormat::Rust,
                "union Data { integer: u32, float: f32 }",
                "Data",
                None,
            ),
            (
                FileFormat::C,
                "typedef union { int integer; float real; } Data;",
                "Data",
                None,
            ),
        ];

        for (format, text, name, expected) in fixtures {
            let source = test_source(format, "fixture", text);
            let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
            let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&fragments, name))
            else {
                panic!("expected code metadata for {format:?} {name}");
            };
            assert_eq!(metadata.symbol_type, expected, "{format:?}: {text}");
        }
    }

    #[test]
    fn cpp_namespaces_are_scopes_not_entities() {
        let source = test_source(
            FileFormat::Cpp,
            "fixture.cpp",
            "namespace api { int run() { return 1; } }",
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
        let names = fragments
            .iter()
            .filter_map(|fragment| match test_metadata(fragment) {
                Some(EntityMetadata::Code(metadata)) => metadata.symbol_name.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["run"]);
        let Some(EntityMetadata::Code(metadata)) = test_metadata(named(&fragments, "run")) else {
            panic!("expected code metadata for run");
        };
        assert_eq!(metadata.scope.as_deref(), Some("api"));
    }

    #[test]
    fn extracts_named_modules_and_values_without_local_variable_expansion() {
        let fixtures = [
            (
                FileFormat::Rust,
                "mod api { pub fn run() {} }",
                "api",
                SymbolType::Module,
            ),
            (
                FileFormat::TypeScript,
                "namespace api { export function run() {} }",
                "api",
                SymbolType::Module,
            ),
            (
                FileFormat::TypeScript,
                "declare module 'api' { export function run(): void; }",
                "'api'",
                SymbolType::Module,
            ),
            (
                FileFormat::Rust,
                "const LIMIT: usize = 8;",
                "LIMIT",
                SymbolType::Value,
            ),
            (
                FileFormat::Rust,
                "static LIMIT: usize = 8;",
                "LIMIT",
                SymbolType::Value,
            ),
            (
                FileFormat::JavaScript,
                "const limit = 8;",
                "limit",
                SymbolType::Value,
            ),
            (
                FileFormat::TypeScript,
                "class User { name: string; }",
                "name",
                SymbolType::Value,
            ),
            (
                FileFormat::TypeScript,
                "interface User { name: string; }",
                "name",
                SymbolType::Value,
            ),
            (
                FileFormat::Java,
                "class User { int limit = 8; }",
                "limit",
                SymbolType::Value,
            ),
            (
                FileFormat::Java,
                "interface User { int LIMIT = 8; }",
                "LIMIT",
                SymbolType::Value,
            ),
        ];
        for (format, text, name, expected) in fixtures {
            let source = test_source(format, "fixture", text);
            let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
            assert!(
                matches!(
                    test_metadata(named(&fragments, name)),
                    Some(EntityMetadata::Code(CodeMetadata { symbol_type: Some(actual), .. })) if *actual == expected
                ),
                "{format:?}: {text}"
            );
        }

        let source = test_source(
            FileFormat::TypeScript,
            "locals.ts",
            "const limit = 8; function run() { const local = 1; return local; } const { nested } = input;",
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("symbol extraction");
        let names = fragments
            .iter()
            .filter_map(|fragment| match test_metadata(fragment) {
                Some(EntityMetadata::Code(metadata)) => metadata.symbol_name.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["limit", "run"]);
    }

    #[test]
    fn python_adds_only_module_bindings_to_existing_symbols() {
        let source = test_source(
            FileFormat::Python,
            "args.py",
            &[
                "import argparse",
                "HELP = '''--build=missing",
                "--build=cascade'''",
                "TEMPLATE = '''class Recipe:''' + HEADER + '''\r\n    pass'''",
                "STATUS = 'Newer'",
                "OFFSET = -(0x10)",
                "alias = OPTIONS = {'recipe.py': TEMPLATE}",
                "first, *rest = values",
                "settings.mode = 'attribute'",
                "settings['key'] = 99",
                "register('startup')",
                "class Checker:",
                "    messages = OPTIONS",
                "def check():",
                "    local = 'inside'",
            ]
            .join("\r\n"),
        );
        for graph in [false, true] {
            let output = super::extract_for_indexing(&source, ChunkOptions::default(), graph)
                .expect("Python extraction");
            assert_eq!(output.fragments.len(), 10);
            assert_eq!(named(&output.fragments, "Checker").index, 0);
            assert_eq!(named(&output.fragments, "check").index, 1);
            for (name, expected) in [
                ("HELP", "HELP"),
                ("TEMPLATE", "TEMPLATE"),
                ("STATUS", "STATUS = 'Newer'"),
                ("OFFSET", "OFFSET = -(0x10)"),
                ("alias", "alias"),
                ("OPTIONS", "OPTIONS = {'recipe.py': TEMPLATE}"),
                ("first", "first"),
                ("rest", "rest"),
            ] {
                let variable = named(&output.fragments, name);
                assert_eq!(variable.content, Content::Code(expected.to_owned()));
                assert_eq!(variable.fragments.len(), 1);
                assert!(matches!(
                    test_metadata(variable),
                    Some(EntityMetadata::Code(CodeMetadata {
                        symbol_type: Some(SymbolType::Value),
                        ..
                    }))
                ));
            }
            for entity in &output.fragments {
                assert_source_backed(&source, entity);
            }
            assert_eq!(
                output.graph.map(|g| g.head_fragment_indices),
                graph.then(|| vec![0, 1])
            );
        }
    }

    #[test]
    fn python_container_fragments_preserve_entries_and_their_owner() {
        let pairs = (0..8)
            .map(|i| format!("'key{i}': ('🍇-{i}', {i})"))
            .collect::<Vec<_>>();
        let methods = (0..10)
            .map(|i| format!("'__method_{i}__'"))
            .collect::<Vec<_>>();
        let table = format!(
            "RULES: dict = ({{{}, 'methods': [{}]}})",
            pairs.join(", "),
            methods.join(", ")
        );
        for tail in ["", "\r\nclass Checker:\r\n    messages = RULES"] {
            let source = test_source(FileFormat::Python, "rules.py", &format!("{table}{tail}"));
            let options = ChunkOptions {
                max_chunk_chars: Some(64),
                chunk_overlap_chars: Some(8),
            };
            let entities = extract(&source, options).expect("Python extraction");
            let owner = named(&entities, "RULES");
            assert_source_backed(&source, owner);
            assert_eq!(owner.content, Content::Code(table.clone()));
            let (budget, _) = super::chunk_options_for_metadata(64, 8, owner.metadata.as_ref());
            let chunks: Vec<_> = owner
                .fragments
                .iter()
                .map(|f| {
                    let Range::Byte(r) = f.range else {
                        panic!("expected multiple syntax chunks")
                    };
                    let start = usize::try_from(r.start_offset()).expect("fragment start");
                    let end = usize::try_from(r.end_offset()).expect("fragment end");
                    let text = &table[start..end];
                    assert!(crate::utils::utf16_len(text) <= budget);
                    text
                })
                .collect();
            for entry in pairs.iter().chain(&methods) {
                assert!(
                    chunks.iter().any(|s| s.contains(entry.as_str())),
                    "{entry} split"
                );
            }
        }
    }

    #[test]
    fn keeps_unowned_callbacks_searchable_without_local_symbols() {
        let text = "const head = 1;\n\
                    function helper() {}\n\
                    suite('outside', () => {\n\
                      const expected = 'callbackneedle🙂';\n\
                      function nested() { return 'ownednested'; }\n\
                      suite('inside', function() { const inner = 'innerneedle'; helper(); });\n\
                    });\n\
                    register({ run() { const methodLocal = 'methodneedle'; } });\n\
                    const tail = 2;\n\
                    function covered() { register(() => { const inside = 'coveredneedle'; }); }\n";
        for format in [FileFormat::JavaScript, FileFormat::TypeScript] {
            let source = test_source(format, "callbacks", text);
            for collect_graph in [false, true] {
                let output = super::extract_for_indexing(
                    &source,
                    ChunkOptions {
                        max_chunk_chars: Some(120),
                        chunk_overlap_chars: Some(20),
                    },
                    collect_graph,
                )
                .expect("callback extraction");
                let names = output
                    .fragments
                    .iter()
                    .filter_map(|entity| match test_metadata(entity) {
                        Some(EntityMetadata::Code(metadata)) => metadata.symbol_name.as_deref(),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(names, ["head", "helper", "nested", "tail", "covered"]);
                let anonymous = plain_chunks(&output.fragments).join("\n");
                assert!(anonymous.contains("callbackneedle🙂"), "{format:?}");
                assert!(anonymous.contains("innerneedle"), "{format:?}");
                assert!(anonymous.contains("methodneedle"), "{format:?}");
                // Bodies already owned by symbols are not duplicated in gap chunks.
                assert!(!anonymous.contains("ownednested"));
                assert!(!anonymous.contains("coveredneedle"));
                for (index, entity) in output.fragments.iter().enumerate() {
                    assert_source_backed(&source, entity);
                    assert_eq!(entity.index, index);
                }
                if let Some(graph) = output.graph {
                    assert_eq!(graph.head_fragment_indices.len(), names.len());
                }
            }
        }
    }

    #[test]
    fn value_declarations_preserve_anonymous_class_methods() {
        for (format, text) in [
            (FileFormat::JavaScript, "const Worker = class { run() {} };"),
            (FileFormat::TypeScript, "const Worker = class { run() {} };"),
            (
                FileFormat::JavaScript,
                "class Host { Worker = class { run() {} }; }",
            ),
            (
                FileFormat::Java,
                "class Host { Object worker = new Object() { void run() {} }; }",
            ),
        ] {
            let source = test_source(format, "fixture", text);
            let fragments =
                extract(&source, ChunkOptions::default()).expect("anonymous class extraction");
            assert!(
                matches!(
                    test_metadata(named(&fragments, "run")),
                    Some(EntityMetadata::Code(CodeMetadata {
                        symbol_type: Some(SymbolType::Function),
                        ..
                    }))
                ),
                "{format:?}: {text}"
            );
        }
    }

    #[test]
    fn impl_class_keeps_method_metadata_and_complete_source() {
        let source = test_source(
            FileFormat::Rust,
            "fixture.rs",
            &format!(
                "impl User {{\n    fn name(&self) -> &str {{\n        \"{}\"\n    }}\n}}",
                "a".repeat(300)
            ),
        );
        let fragments = extract(
            &source,
            ChunkOptions {
                max_chunk_chars: Some(160),
                chunk_overlap_chars: Some(20),
            },
        )
        .expect("impl extraction");
        let owner = named(&fragments, "User");
        assert!(owner.fragments.len() > 1);
        assert!(matches!(
            test_metadata(owner),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Class),
                ..
            }))
        ));
        assert_source_backed(&source, owner);
        assert_eq!(owner.content, Content::Code(source.text.clone()));
        assert!(matches!(
            test_metadata(named(&fragments, "name")),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                ..
            }))
        ));
    }

    #[test]
    fn supports_the_typescript_language_matrix() {
        let fixtures = [
            (
                FileFormat::C,
                "fixture.c",
                "int add(int a, int b) { return a + b; }",
                "add",
            ),
            (
                FileFormat::Cpp,
                "fixture.cpp",
                "class Widget { public: int value() { return 1; } };",
                "Widget",
            ),
            (
                FileFormat::Go,
                "fixture.go",
                "package main\nfunc Add(a int, b int) int { return a + b }",
                "Add",
            ),
            (
                FileFormat::Java,
                "fixture.java",
                "class Widget { public int value() { return 1; } }",
                "Widget",
            ),
            (
                FileFormat::Python,
                "fixture.py",
                "class Widget:\n    def value(self):\n        return 1",
                "Widget",
            ),
            (
                FileFormat::Rust,
                "fixture.rs",
                "pub struct Widget { value: i32 }\nimpl Widget { pub fn value(&self) -> i32 { self.value } }",
                "Widget",
            ),
            (
                FileFormat::JavaScript,
                "fixture.js",
                "/** docs */\nexport class Widget { static value() { return 1; } }",
                "Widget",
            ),
            (
                FileFormat::TypeScript,
                "fixture.tsx",
                "export function Widget() { return <div>Hello</div>; }",
                "Widget",
            ),
        ];
        for (format, path, source_text, expected) in fixtures {
            let source = test_source(format, path, source_text);
            let fragments = extract(
                &source,
                ChunkOptions {
                    max_chunk_chars: Some(500),
                    chunk_overlap_chars: Some(50),
                },
            )
            .unwrap_or_else(|error| panic!("{format:?}: {error}"));
            assert!(
                fragments.iter().any(|fragment| matches!(
                    &test_metadata(fragment),
                    Some(EntityMetadata::Code(CodeMetadata { symbol_name: Some(name), .. })) if name == expected
                )),
                "{format:?} should expose {expected}"
            );
        }
    }

    #[test]
    fn long_entities_preserve_headers_delimiters_and_large_whitespace_gaps() {
        for (format, path, text) in [
            (
                FileFormat::TypeScript,
                "large.ts",
                format!(
                    "export function orchestrate() {{\r\n  load();\r\n{}  finalize();\r\n}}",
                    "\r\n".repeat(100)
                ),
            ),
            (
                FileFormat::Python,
                "spaced.py",
                format!(
                    "def spaced() -> str:\n    first_value = prepare()\n{}    return first_value",
                    "\n".repeat(100)
                ),
            ),
        ] {
            let source = test_source(format, path, &text);
            let entities = extract_for_indexing(
                &source,
                ChunkOptions {
                    max_chunk_chars: Some(120),
                    chunk_overlap_chars: Some(18),
                },
            )
            .expect("structured source")
            .fragments;
            let entity = &entities[0];
            assert_source_backed(&source, entity);
            for fragment in &entity.fragments {
                let Content::Code(text) = &entity.content else {
                    panic!("text entity expected");
                };
                let Range::Byte(range) = fragment.range else {
                    panic!("chunked entity expected");
                };
                let start = usize::try_from(range.start_offset()).expect("fragment start");
                let end = usize::try_from(range.end_offset()).expect("fragment end");
                let content = Content::Code(text[start..end].to_owned());
                let vector =
                    vector_content_for_fragment(&content, entity.metadata.as_ref(), Some(120));
                let [Content::Code(vector)] = vector.as_slice() else {
                    panic!("text embedding");
                };
                assert!(crate::utils::utf16_len(vector) <= 120);
                assert!(vector.starts_with("symbol: function"));
            }
        }
    }

    #[test]
    fn remaps_component_script_blocks_and_preserves_fallbacks() {
        let source = test_source(
            FileFormat::Svelte,
            "fixture.svelte",
            &[
                "<h1>你好 😀</h1>",
                "<script>",
                "export const first = () => 1;",
                "</script>",
                "<p>中间</p>",
                "<script lang=\"ts\">",
                "export function second(value: number) { return value; }",
                "</script>",
            ]
            .join("\r\n"),
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("svelte extraction");
        let first = named(&fragments, "first");
        let second = named(&fragments, "second");
        assert_source_backed(&source, first);
        assert_source_backed(&source, second);
        assert!(matches!(
            first.source_range(),
            Range::Text(range) if range.start_line() == 3
        ));
        assert!(matches!(
            second.source_range(),
            Range::Text(range) if range.start_line() == 7
        ));

        let inline_script = test_source(
            FileFormat::Vue,
            "inline.vue",
            "<p>你好 😀</p><script>export function inline() { return 1; }</script>",
        );
        let fragments =
            extract(&inline_script, ChunkOptions::default()).expect("inline script extraction");
        let inline = named(&fragments, "inline");
        assert_source_backed(&inline_script, inline);
        let Range::Text(range) = inline.source_range() else {
            panic!("text range expected");
        };
        assert_eq!(range.start_line(), 1);
        assert_eq!(
            range.start_byte_column(),
            "<p>你好 😀</p><script>export ".len()
        );

        let plain_script = test_source(
            FileFormat::Vue,
            "plain.vue",
            "<template>你好 😀</template>\r\n<script lang=\"ts\">\r\n// 没有声明\r\n</script>",
        );
        let fallback = extract(&plain_script, ChunkOptions::default()).expect("script fallback");
        assert_eq!(fallback.len(), 1);
        assert_source_backed(&plain_script, &fallback[0]);
        assert_eq!(
            test_content(&fallback[0]),
            Content::Code("\r\n// 没有声明\r\n".to_owned())
        );
        assert!(test_metadata(&fallback[0]).is_none());
        assert!(matches!(
            fallback[0].source_range(),
            Range::Text(range) if range.end_line() == 4 && range.end_byte_column() == 0
        ));

        let no_script = test_source(FileFormat::Svelte, "plain.svelte", "<h1>No script</h1>");
        let fallback = extract(&no_script, ChunkOptions::default()).expect("component fallback");
        assert_eq!(fallback.len(), 1);
        assert_eq!(
            test_content(&fallback[0]),
            Content::Code(no_script.text.clone())
        );
        assert!(test_metadata(&fallback[0]).is_none());
    }

    #[test]
    fn preserves_local_fragment_ranges_across_component_script_blocks() {
        let body = (0..12)
            .map(|index| format!("  const value{index} = step({index});"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let text = format!(
            "<p>你好 😀</p><script>export function first() {{\r\n{body}\r\n}}\r\n</script>\r\n\
             <script lang=\"ts\">export function second() {{\r\n{body}\r\n}}\r\n</script>"
        );
        for (format, path) in [
            (FileFormat::Vue, "fixture.vue"),
            (FileFormat::Svelte, "fixture.svelte"),
        ] {
            let source = test_source(format, path, &text);
            let fragments = extract(
                &source,
                ChunkOptions {
                    max_chunk_chars: Some(100),
                    chunk_overlap_chars: Some(10),
                },
            )
            .expect("component extraction");
            let first = named(&fragments, "first");
            let second = named(&fragments, "second");
            assert!(first.fragments.len() > 1);
            assert!(second.fragments.len() > 1);
            assert_ne!(first.index, second.index);
            for (index, entity) in fragments.iter().enumerate() {
                assert_eq!(entity.index, index);
                assert_source_backed(&source, entity);
            }
        }
    }

    #[test]
    fn unicode_windows_are_source_backed_and_character_bounded() {
        let source = test_source(
            FileFormat::TypeScript,
            "unicode.ts",
            &format!(
                "export function emoji() {{ return \"{}\"; }}",
                "😀".repeat(80)
            ),
        );
        for (max_chars, overlap_chars) in [(1, 0), (31, 7)] {
            let fragments = extract(
                &source,
                ChunkOptions {
                    max_chunk_chars: Some(max_chars),
                    chunk_overlap_chars: Some(overlap_chars),
                },
            )
            .expect("unicode extraction");
            let entity = named(&fragments, "emoji");
            assert!(entity.fragments.len() > 2);
            assert_source_backed(&source, entity);
            for fragment in &entity.fragments {
                let Content::Code(text) = &entity.content else {
                    panic!("text entity expected");
                };
                let Range::Byte(range) = fragment.range else {
                    panic!("chunked entity expected");
                };
                let start = usize::try_from(range.start_offset()).expect("fragment start");
                let end = usize::try_from(range.end_offset()).expect("fragment end");
                assert!(text[start..end].chars().count() <= max_chars);
            }
        }
    }

    #[test]
    fn reports_utf8_byte_offsets_before_structured_entities() {
        let source = test_source(
            FileFormat::TypeScript,
            "offsets.ts",
            "const prefix = \"你好 😀\";\r\nexport function afterEmoji() { return true; }",
        );
        let fragments = extract(&source, ChunkOptions::default()).expect("offset extraction");
        let fragment = named(&fragments, "afterEmoji");
        assert_source_backed(&source, fragment);
        let Range::Text(range) = *fragment.source_range() else {
            panic!("text range expected");
        };
        assert_eq!(
            range,
            TextRange::from_coordinates(
                "const prefix = \"你好 😀\";\r\nexport ".len(),
                source.text.len(),
                2,
                2,
                "export ".len(),
                "export function afterEmoji() { return true; }".len(),
            )
            .expect("function coordinates")
        );
    }

    #[test]
    fn unsupported_and_declaration_free_code_fall_back_to_plain_text() {
        for source in [
            test_source(FileFormat::Ruby, "fixture.rb", "puts 'hello'"),
            test_source(FileFormat::TypeScript, "plain.ts", "// no declarations"),
        ] {
            let fragments = extract(&source, ChunkOptions::default()).expect("fallback");
            assert_eq!(fragments.len(), 1);
            assert_eq!(
                test_content(&fragments[0]),
                Content::Code(source.text.clone())
            );
            assert!(test_metadata(&fragments[0]).is_none());
        }
    }

    #[test]
    fn walk_collects_contains_edges_and_pending_references() {
        use super::super::graph::FILE_SCOPE_INDEX;
        use super::{Parser, WalkContext, grammar, resolve_adapter};
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::TypeScript,
            "fixture.ts",
            concat!(
                "import { helper } from \"./utils.js\";\n",
                "\n",
                "class Widget extends Base {\n",
                "  constructor() {\n",
                "    this.init(1, 2);\n",
                "    this.init(3);\n",
                "  }\n",
                "}\n",
                "\n",
                "function main() {\n",
                "  helper();\n",
                "}\n",
            ),
        );
        let adapter = resolve_adapter(FileFormat::TypeScript).expect("typescript adapter");
        let language = grammar(FileFormat::TypeScript, false).expect("typescript grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("grammar loads");
        let tree = parser.parse(&source.text, None).expect("source parses");

        let mut entities = Vec::new();
        let mut graph_context = WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            adapter,
            source.text.as_bytes(),
            &[],
            &mut entities,
            &mut graph_context,
            FileFormat::TypeScript,
        );

        // Walk order allocates entity ordinals: Widget = 0, constructor = 1,
        // main = 2. `helper` is imported, never declared, so it has no entry.
        assert_eq!(graph_context.lookup_symbol("Widget"), Some(&[0][..]));
        assert!(graph_context.is_unique_symbol("Widget"));
        assert_eq!(graph_context.lookup_symbol("helper"), None);

        // The constructor is contained by the class; top-level entities are
        // linked to the file node during assembly, not at walk time.
        let contains = graph_context.resolved_edges();
        assert_eq!(contains.len(), 1);
        assert_eq!(
            (
                contains[0].source_index,
                contains[0].target_index,
                contains[0].line,
                contains[0].column,
            ),
            (0, 1, 4, 2)
        );

        let names = graph_context.name_edges();
        assert_eq!(names.len(), 5);
        // Imports belong to the file scope.
        assert_eq!(names[0].ref_kind, GraphEdgeKind::Imports);
        assert_eq!(names[0].owner_index, FILE_SCOPE_INDEX);
        assert_eq!(names[0].ref_name, "./utils.js");
        assert_eq!((names[0].line, names[0].column), (1, 0));
        // The extends clause is collected from the class node; positions
        // point at the clause itself, not the inherited expression.
        assert_eq!(names[1].ref_kind, GraphEdgeKind::Extends);
        assert_eq!(
            (names[1].owner_index, names[1].ref_name.as_str()),
            (0, "Base")
        );
        assert_eq!(names[1].raw_text.as_deref(), Some("extends Base"));
        assert_eq!((names[1].line, names[1].column), (3, 13));
        // The constructor's own scan attributes both method-body calls to
        // itself; the sites differ, so each `this.init` spelling stays.
        // The class-level scan skips member subtrees, so the class no
        // longer duplicates the same call sites.
        assert_eq!(names[2].ref_kind, GraphEdgeKind::Calls);
        assert_eq!(
            (names[2].owner_index, names[2].ref_name.as_str()),
            (1, "init")
        );
        assert_eq!(names[2].arity, Some(2));
        assert_eq!((names[2].line, names[2].column), (5, 4));
        assert_eq!(names[3].ref_kind, GraphEdgeKind::Calls);
        assert_eq!(
            (names[3].owner_index, names[3].ref_name.as_str()),
            (1, "init")
        );
        assert_eq!(names[3].arity, Some(1));
        assert_eq!((names[3].line, names[3].column), (6, 4));
        // Top-level function scan.
        assert_eq!(names[4].ref_kind, GraphEdgeKind::Calls);
        assert_eq!(
            (names[4].owner_index, names[4].ref_name.as_str()),
            (2, "helper")
        );
        assert_eq!(names[4].arity, Some(0));
    }

    #[test]
    fn walk_collects_rust_imports_and_calls() {
        use super::super::graph::FILE_SCOPE_INDEX;
        use super::{Parser, WalkContext, grammar, resolve_adapter};
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::Rust,
            "fixture.rs",
            concat!(
                "use std::collections::HashMap;\n",
                "\n",
                "pub fn main() {\n",
                "    let map = HashMap::new();\n",
                "}\n",
            ),
        );
        let adapter = resolve_adapter(FileFormat::Rust).expect("rust adapter");
        let language = grammar(FileFormat::Rust, false).expect("rust grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("grammar loads");
        let tree = parser.parse(&source.text, None).expect("source parses");

        let mut entities = Vec::new();
        let mut graph_context = WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            adapter,
            source.text.as_bytes(),
            &[],
            &mut entities,
            &mut graph_context,
            FileFormat::Rust,
        );

        // `use` declarations are not entities, so they take the import branch;
        // `use a::b;` module paths come from the text fallback.
        let names = graph_context.name_edges();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0].ref_kind, GraphEdgeKind::Imports);
        assert_eq!(names[0].owner_index, FILE_SCOPE_INDEX);
        assert_eq!(names[0].ref_name, "std::collections::HashMap");
        // Qualified callees split into receiver and member name.
        assert_eq!(names[1].ref_kind, GraphEdgeKind::Calls);
        assert_eq!(names[1].owner_index, 0);
        assert_eq!(names[1].ref_name, "new");
        assert_eq!(names[1].receiver_name.as_deref(), Some("HashMap"));
    }

    #[test]
    fn partitions_in_file_references_after_the_walk() {
        use super::super::graph::FILE_SCOPE_INDEX;
        use crate::domain::{EdgeProvenance, GraphEdgeKind};

        let source = test_source(
            FileFormat::TypeScript,
            "fixture.ts",
            concat!(
                "import { helper } from \"./utils.js\";\n",
                "\n",
                "class Widget extends Base {\n",
                "  constructor() {\n",
                "    this.init(1, 2);\n",
                "  }\n",
                "}\n",
                "\n",
                "function main() {\n",
                "  helper();\n",
                "  main();\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        // Entities in walk order: Widget = 0, constructor = 1, main = 2. Head
        // fragment indices strictly increase because every entity appends at
        // least one fragment.
        let heads = &graph.head_fragment_indices;
        assert_eq!(heads.len(), 3);
        assert!(heads.windows(2).all(|pair| pair[0] < pair[1]));

        // The constructor's containment under the class passes through.
        assert_eq!(graph.contains.len(), 1);
        assert_eq!(
            (
                graph.contains[0].source_index,
                graph.contains[0].target_index
            ),
            (0, 1)
        );

        // `main` calls itself: the file declares `main` exactly once, so the
        // post-walk partition resolves the reference as a file-local edge —
        // even though the call site sits inside the declaration's own body.
        assert_eq!(graph.resolved.len(), 1);
        let resolved = &graph.resolved[0];
        assert_eq!(resolved.ref_kind, GraphEdgeKind::Calls);
        assert_eq!((resolved.source_index, resolved.target_index), (2, 2));
        assert_eq!(resolved.provenance, EdgeProvenance::FileLocal);
        assert_eq!(resolved.raw_text.as_deref(), Some("main"));
        assert_eq!(resolved.arity, Some(0));

        // Everything else stays pending in walk order: the import (file-owned),
        // the undeclared extends target, the receiver-qualified call attributed
        // to the constructor, and the imported-but-undeclared `helper`.
        let pending = &graph.pending;
        assert_eq!(pending.len(), 4);
        assert_eq!(pending[0].ref_kind, GraphEdgeKind::Imports);
        assert_eq!(pending[0].owner_index, FILE_SCOPE_INDEX);
        assert_eq!(pending[0].ref_name, "./utils.js");
        assert_eq!(
            (pending[1].ref_kind, pending[1].ref_name.as_str()),
            (GraphEdgeKind::Extends, "Base")
        );
        assert_eq!(
            (pending[2].owner_index, pending[2].ref_name.as_str()),
            (1, "init")
        );
        assert_eq!(
            (pending[3].owner_index, pending[3].ref_name.as_str()),
            (2, "helper")
        );
    }

    #[test]
    fn module_local_definition_shadows_the_file_scope_for_bare_calls() {
        use crate::domain::GraphEdgeKind;

        // A `mod storage` declaring its own `save` beside a top-level `save`:
        // `storage::flush`'s bare `save()` reaches the module's definition, and
        // the top-level one keeps only the callers that name it from file scope.
        let source = test_source(
            FileFormat::Rust,
            "lib.rs",
            concat!(
                "/// Normalize a value before storing it.\n",
                "pub fn normalize(value: i32) -> i32 { value.max(0) }\n",
                "\n",
                "pub fn save(value: i32) -> i32 { normalize(value) }\n",
                "\n",
                "pub fn import_record(value: i32) -> i32 { save(value) }\n",
                "\n",
                "pub fn export_record(value: i32) -> i32 { save(value) }\n",
                "\n",
                "pub mod storage {\n",
                "    pub fn save(value: i32) -> i32 { super::normalize(value) }\n",
                "\n",
                "    pub fn flush(value: i32) -> i32 { save(value) }\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        // Walk order: normalize 0, save 1, import_record 2, export_record 3,
        // storage 4, storage::save 5, storage::flush 6.
        let calls: Vec<(usize, usize)> = graph
            .resolved
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| (edge.source_index, edge.target_index))
            .collect();
        assert_eq!(
            calls,
            vec![(1, 0), (2, 1), (3, 1), (6, 5)],
            "`flush` reaches the module's own `save`, not the file-level namesake"
        );
    }

    #[test]
    fn nested_function_items_answer_the_bare_calls_of_their_bodies() {
        use crate::domain::GraphEdgeKind;

        // A function's items are in bare scope for the bodies nested in it:
        // `inner`'s `save()` reaches `outer::save`. The module around them
        // declares a `save` of its own, and the nearer function item wins
        // before the walk accepts that module's answer.
        let source = test_source(
            FileFormat::Rust,
            "lib.rs",
            concat!(
                "pub fn save(value: i32) -> i32 { value }\n",
                "\n",
                "pub mod m {\n",
                "    pub fn save(value: i32) -> i32 { value * 2 }\n",
                "\n",
                "    pub fn outer(value: i32) -> i32 {\n",
                "        fn save(value: i32) -> i32 { value + 1 }\n",
                "\n",
                "        fn inner() -> i32 { save(1) }\n",
                "\n",
                "        inner() + save(value)\n",
                "    }\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        // Walk order: save 0, m 1, m::save 2, m::outer 3, outer::save 4,
        // outer::inner 5.
        let calls: Vec<(usize, usize)> = graph
            .resolved
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| (edge.source_index, edge.target_index))
            .collect();
        assert_eq!(
            calls,
            vec![(3, 5), (3, 4), (5, 4)],
            "`inner` reaches the item its enclosing function declares"
        );
    }

    #[test]
    fn a_module_beside_a_function_of_the_same_name_keeps_the_call_on_the_function() {
        use crate::domain::GraphEdgeKind;

        // Rust keeps the type and value namespaces apart, so `mod save` may sit
        // beside `fn save`. A bare `save()` is a call, and only the function
        // answers it whatever order the two are declared in.
        let source = test_source(
            FileFormat::Rust,
            "lib.rs",
            concat!(
                "pub fn save(value: i32) -> i32 { value }\n",
                "\n",
                "pub mod m {\n",
                "    pub fn save(value: i32) -> i32 { value * 2 }\n",
                "\n",
                "    pub mod save {}\n",
                "\n",
                "    pub fn flush() -> i32 { save(1) }\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        // Walk order: save 0, m 1, m::save 2, m::save (module) 3, m::flush 4.
        let calls: Vec<(usize, usize)> = graph
            .resolved
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| (edge.source_index, edge.target_index))
            .collect();
        assert_eq!(
            calls,
            vec![(4, 2)],
            "`flush` calls the module's function, not the same-named module"
        );
    }

    #[test]
    fn a_local_use_declaration_keeps_its_call_pending() {
        use crate::domain::GraphEdgeKind;

        // `use crate::other::save;` inside `flush` binds the spelling nearer
        // than the module's own `save`: which function the import names is the
        // resolver's question, so the call must not bind the module's namesake.
        let source = test_source(
            FileFormat::Rust,
            "lib.rs",
            concat!(
                "pub mod m {\n",
                "    pub fn save(value: i32) -> i32 { value }\n",
                "\n",
                "    pub fn flush(value: i32) -> i32 {\n",
                "        use crate::other::save;\n",
                "\n",
                "        save(value)\n",
                "    }\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        // Walk order: m 0, m::save 1, m::flush 2.
        assert!(
            graph
                .resolved
                .iter()
                .all(|edge| edge.ref_kind != GraphEdgeKind::Calls),
            "the imported name must not bind the module's own `save`"
        );
        let pending: Vec<(usize, &str)> = graph
            .pending
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Calls)
            .map(|edge| (edge.owner_index, edge.ref_name.as_str()))
            .collect();
        assert_eq!(
            pending,
            vec![(2, "save")],
            "the call waits for the resolver's reading of the import"
        );
    }

    #[test]
    fn c_include_forms_specialize_import_references() {
        use crate::domain::GraphEdgeKind;

        let source = test_source(
            FileFormat::Cpp,
            "fixture.cpp",
            concat!(
                "#include <string>\n",
                "#include \"Foo.h\"\n",
                "#include \"./sub/x.h\"\n",
                "#include \"../peer.h\"\n",
                "\n",
                "int main() {\n",
                "  return 0;\n",
                "}\n",
            ),
        );
        let extracted = extract_for_indexing(&source, ChunkOptions::default()).expect("extracts");
        let graph = extracted.graph.expect("code walk produces a graph");

        let imports: Vec<&str> = graph
            .pending
            .iter()
            .filter(|edge| edge.ref_kind == GraphEdgeKind::Imports)
            .map(|edge| edge.ref_name.as_str())
            .collect();
        // Angle-bracket includes keep their form (the resolver terminates
        // them as external); quoted includes normalize to includer-relative
        // paths per the C search rule.
        assert_eq!(
            imports,
            vec!["<string>", "./Foo.h", "./sub/x.h", "../peer.h"]
        );
    }

    // Manual inspection harness, not part of CI: run with
    // `cargo test -p zg-engine --lib dump_walk_graph -- --ignored --nocapture`
    // to eyeball everything the walk collects over this crate's own graph.rs.
    #[test]
    #[ignore = "manual inspection dump"]
    fn dump_walk_graph_over_graph_rs() {
        use super::super::graph::FILE_SCOPE_INDEX;
        use super::{Parser, WalkContext, grammar, resolve_adapter};
        use crate::domain::GraphEdgeKind;

        let path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/extraction/graph.rs");
        let text = std::fs::read_to_string(&path).expect("graph.rs is readable");
        let adapter = resolve_adapter(FileFormat::Rust).expect("rust adapter");
        let language = grammar(FileFormat::Rust, false).expect("rust grammar");
        let mut parser = Parser::new();
        parser.set_language(&language).expect("grammar loads");
        let tree = parser.parse(&text, None).expect("graph.rs parses");

        let mut entities = Vec::new();
        let mut context = WalkContext::new();
        super::walk_code_node(
            tree.root_node(),
            adapter,
            text.as_bytes(),
            &[],
            &mut entities,
            &mut context,
            FileFormat::Rust,
        );

        println!("=== {} entities ===", entities.len());
        for (index, entity) in entities.iter().enumerate() {
            println!(
                "[{index}] {:?} {} L{}",
                entity.symbol_type,
                entity.name.as_deref().unwrap_or("<anon>"),
                entity.node.start_position().row + 1,
            );
        }

        let contains = context.resolved_edges();
        println!("=== {} contains edges ===", contains.len());
        for edge in contains {
            println!(
                "{} -> {} (L{})",
                edge.source_index, edge.target_index, edge.line
            );
        }

        let names = context.name_edges();
        println!("=== {} name references ===", names.len());
        for edge in names {
            let owner = if edge.owner_index == FILE_SCOPE_INDEX {
                "FILE".to_owned()
            } else {
                edge.owner_index.to_string()
            };
            println!(
                "{:?} owner={} name={:?} recv={:?} arity={:?} L{}:{}",
                edge.ref_kind,
                owner,
                edge.ref_name,
                edge.receiver_name,
                edge.arity,
                edge.line,
                edge.column
            );
        }

        assert!(!entities.is_empty());
        assert!(contains.len() >= 10);
        assert!(
            names
                .iter()
                .any(|edge| edge.ref_kind == GraphEdgeKind::Imports)
        );
    }

    fn code_fields(entity: &super::ExtractedEntity) -> (Option<usize>, bool) {
        let Some(EntityMetadata::Code(metadata)) = test_metadata(entity) else {
            panic!("code metadata expected");
        };
        (metadata.arity, metadata.is_exported)
    }

    #[test]
    fn arity_and_export_flags_follow_declaration_shapes() {
        let typescript = test_source(
            FileFormat::TypeScript,
            "fixture.ts",
            &[
                "export function visible(count: number): void {}",
                "function hidden() {}",
                "export const bag = { grab(item: string) { return item; } };",
            ]
            .join("\n"),
        );
        let fragments = extract(&typescript, ChunkOptions::default()).expect("ts extraction");
        assert_eq!(code_fields(named(&fragments, "visible")), (Some(1), true));
        assert_eq!(code_fields(named(&fragments, "hidden")), (Some(0), false));
        // The bag owns the export; its members stay module-internal.
        assert_eq!(code_fields(named(&fragments, "grab")), (Some(1), false));

        let rust = test_source(
            FileFormat::Rust,
            "lib.rs",
            &[
                "pub struct Gauge;",
                "impl Gauge {",
                "    pub fn add(&mut self, delta: u32) -> u32 { delta }",
                "    fn reset(&self) {}",
                "}",
            ]
            .join("\n"),
        );
        let fragments = extract(&rust, ChunkOptions::default()).expect("rust extraction");
        assert_eq!(code_fields(named(&fragments, "Gauge")), (None, true));
        assert_eq!(code_fields(named(&fragments, "add")), (Some(1), true));
        assert_eq!(code_fields(named(&fragments, "reset")), (Some(0), false));

        let python = test_source(
            FileFormat::Python,
            "mod.py",
            &["def top(level):", "    return level", ""].join("\n"),
        );
        let fragments = extract(&python, ChunkOptions::default()).expect("py extraction");
        assert_eq!(code_fields(named(&fragments, "top")), (Some(1), true));

        let member = test_source(
            FileFormat::Python,
            "svc.py",
            &[
                "class Service:",
                "    def fetch(self, value):",
                "        return value",
            ]
            .join("\n"),
        );
        let fragments = extract(&member, ChunkOptions::default()).expect("py member extraction");
        // The leading receiver is excluded; class members are not importable.
        assert_eq!(code_fields(named(&fragments, "fetch")), (Some(1), false));
    }

    /// One function whose body nests `depth` blocks, each holding the next, so
    /// the syntax tree grows with the argument.
    fn nested_blocks(depth: usize) -> String {
        let mut text = String::from("fn deep() {\n");
        for _ in 0..depth {
            text.push_str("    if flag { ");
        }
        text.push_str("let leaf = 1;");
        for _ in 0..depth {
            text.push_str(" }");
        }
        text.push_str("\n}\n");
        text
    }

    #[test]
    fn a_tree_deeper_than_the_walk_bound_answers_as_plain_text() {
        // Generated sources nest far past what the walk and the graph scans can
        // follow; walking this one used to abort the whole index.
        let source = test_source(FileFormat::Rust, "generated.rs", &nested_blocks(8_000));
        let indexed = extract_for_indexing(&source, ChunkOptions::default()).expect("extraction");
        let searched = crate::extraction::extract_without_graph(&source, ChunkOptions::default())
            .expect("graph-free extraction");
        for (setting, output) in [("indexing", &indexed), ("search", &searched)] {
            assert!(
                output.graph.is_none(),
                "{setting}: a tree this deep carries no graph"
            );
            assert!(
                !output.fragments.is_empty(),
                "{setting}: the text must stay searchable"
            );
            for fragment in &output.fragments {
                assert!(
                    test_metadata(fragment).is_none(),
                    "{setting}: plain text carries no entity metadata"
                );
            }
        }
        assert_eq!(
            indexed.fragments.len(),
            searched.fragments.len(),
            "the entity set must not depend on the graph setting"
        );
        let text: String = indexed
            .fragments
            .iter()
            .filter_map(|fragment| match test_content(fragment) {
                Content::Code(text) => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            text.contains("let leaf"),
            "the source text survives the fallback"
        );
    }

    #[test]
    fn a_tree_within_the_walk_bound_still_names_its_entities() {
        // Hand-written nesting stays well under the bound, and the guard must
        // leave ordinary files with their named entities and their graph.
        let source = test_source(FileFormat::Rust, "nested.rs", &nested_blocks(40));
        let output = extract_for_indexing(&source, ChunkOptions::default()).expect("extraction");
        assert!(
            matches!(
                test_metadata(named(&output.fragments, "deep")),
                Some(EntityMetadata::Code(_))
            ),
            "an ordinary tree keeps its code metadata"
        );
        assert!(
            output.graph.is_some(),
            "an ordinary tree still builds its graph"
        );
    }
}

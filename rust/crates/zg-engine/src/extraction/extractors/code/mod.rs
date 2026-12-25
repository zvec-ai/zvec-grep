mod adapter;
mod csharp_preprocessor;
pub(in crate::extraction) mod graph;
mod outline;
mod rust_modules;

pub(crate) use outline::code_outline;
pub(crate) use rust_modules::rust_file_modules;

use tree_sitter::{Language, Node, Parser};

use std::{borrow::Cow, collections::HashMap};

use crate::{
    EngineError,
    domain::{
        CodeMetadata, Content, EntityMetadata, FileFormat, MemberAlias, Range, SymbolType,
        TextRange,
    },
    utils::line_byte_offsets,
};

use self::adapter::{
    LanguageAdapter, ObjectLiteral, declares_type, kotlin, named_children, php_declaration,
    resolve_adapter, text,
};
use self::graph::{
    WalkContext, alias_target_of, collect_import_edge, collect_inheritance_edges, is_import_node,
    partition_walk, scan_binding_declarations, scan_call_edges, scan_preprocessor,
    scan_return_types,
};
use super::plain_text::extract_plain_text_entities;
use crate::extraction::{
    ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource,
    chunk_options_for_metadata_with_path, chunking::text_fragments,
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

pub(crate) fn supports_symbol_extraction(formats: &[FileFormat]) -> bool {
    super::is_code_source(formats)
        && formats.iter().any(|format| {
            COMPONENT_CODE_FORMATS.contains(format) || resolve_adapter(*format).is_some()
        })
}

pub(super) fn extract(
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
    if !super::is_code_source(source.formats) {
        return Ok(ExtractionOutput {
            fragments: Vec::new(),
            graph: None,
        });
    }
    let (max_chars, overlap_chars) = resolve_options(options)?;

    if source
        .formats
        .iter()
        .any(|format| COMPONENT_CODE_FORMATS.contains(format))
    {
        let fragments = extract_script_blocks(source, max_chars, overlap_chars)?;
        return if fragments.is_empty() {
            Ok(ExtractionOutput {
                fragments: extract_plain_code_entities(source, max_chars, overlap_chars),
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

    // The walk buffers containment edges and name references; the post-walk
    // partition splits them into in-file resolved edges and pending refs.
    // A workspace without graph storage gets a context that records nothing.
    let mut graph_context = if collect_graph {
        WalkContext::new()
    } else {
        WalkContext::disabled()
    };
    let Some((tree, input)) = parse_code(source.text, &language, code_format, &mut graph_context)
    else {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    };
    let bytes = input.as_ref();
    // The scan and the walk that follow recurse once per level of this tree,
    // and a generated file can nest deeper than the stack the pass runs on. The
    // depth is read without recursion, before either pass starts, so a tree
    // neither of them can bound answers as plain text in both graph settings:
    // the file stays searchable and no abort ends the whole index.
    if tree_depth(&tree) > MAX_TREE_DEPTH {
        return Ok(fallback_output(source, max_chars, overlap_chars));
    }
    let mut entities = Vec::new();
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
    if code_format == FileFormat::CSharp
        || (code_format == FileFormat::Kotlin
            && source
                .relative_path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("kts")))
    {
        add_script_entry(
            tree.root_node(),
            adapter,
            code_format,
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

fn parse_code<'a>(
    source: &'a str,
    language: &Language,
    format: FileFormat,
    context: &mut WalkContext,
) -> Option<(tree_sitter::Tree, Cow<'a, [u8]>)> {
    let mut parser = Parser::new();
    parser.set_language(language).ok()?;
    let tree = parser.parse(source, None)?;
    if format == FileFormat::Cpp
        && tree.root_node().has_error()
        && let Some((input, offsets)) = cpp_shared_body_input(source)
        && let Some(recovered) = parser.parse(&input, None)
        && !recovered.root_node().has_error()
    {
        context.cpp_shared_bodies = offsets;
        return Some((recovered, Cow::Owned(input)));
    }
    Some((tree, Cow::Borrowed(source.as_bytes())))
}

// Two alternative signatures sharing one body can flatten the entire class
// into an ERROR node. Give the first a temporary empty body in the #else
// line. The walk maps it back to the real body without moving any offsets.
fn cpp_shared_body_input(source: &str) -> Option<(Vec<u8>, Vec<usize>)> {
    let mut input = None;
    let mut bodies = Vec::new();
    let signature = |s: &str| s.contains('(') && s.contains(')') && !s.contains([';', '{', '}']);
    for offsets in line_byte_offsets(source).windows(6) {
        let line = |i: usize| source[offsets[i]..offsets[i + 1]].trim();
        if line(2) != "#else"
            || line(4) != "#endif"
            || !line(0).starts_with("#if")
            || !source[offsets[5]..].trim_start().starts_with('{')
            || !signature(line(1))
            || !signature(line(3))
        {
            continue;
        }
        let bytes = input.get_or_insert_with(|| source.as_bytes().to_vec());
        for i in [0, 2, 4] {
            bytes[offsets[i]..offsets[i + 1] - 1].fill(b' ');
        }
        bytes[offsets[2]..offsets[2] + 2].copy_from_slice(b"{}");
        bodies.push(offsets[2]);
    }
    input.map(|bytes| (bytes, bodies))
}

fn cpp_shared_body<'tree>(node: Node<'tree>, offsets: &[usize]) -> Option<Node<'tree>> {
    if offsets.is_empty() || node.kind() != "function_definition" {
        return None;
    }
    let body = node.child_by_field_name("body")?;
    offsets.binary_search(&body.start_byte()).ok()?;
    node.next_named_sibling()?.child_by_field_name("body")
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
    let package = source_package(tree.root_node(), source.text.as_bytes(), code_format);
    for entity in entities {
        // Fragments are appended contiguously in walk order, so the output
        // length before each append is that entity's head fragment index.
        entity_heads.push(output.len());
        append_entity(
            source,
            entity,
            package.as_deref(),
            max_chars,
            overlap_chars,
            &mut output,
        );
    }
    // Anonymous retrieval chunks follow the symbols, preserving graph ordinals.
    append_code_gaps(
        source,
        entities,
        tree.root_node(),
        code_format,
        max_chars,
        overlap_chars,
        &mut output,
    );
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
            fragments: extract_plain_code_entities(source, max_chars, overlap_chars),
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
        FileFormat::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
        FileFormat::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        FileFormat::Php => tree_sitter_php::LANGUAGE_PHP.into(),
        FileFormat::Python => tree_sitter_python::LANGUAGE.into(),
        FileFormat::Ruby => tree_sitter_ruby::LANGUAGE.into(),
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

/// Reserves space for the `file:` prefix before slicing metadata-free code text.
fn plain_code_chunk_options(
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
) -> (usize, usize) {
    chunk_options_for_metadata_with_path(max_chars, overlap_chars, None, Some(source.relative_path))
}

fn extract_plain_code_entities(
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ExtractedEntity> {
    let (content_max, content_overlap) = plain_code_chunk_options(source, max_chars, overlap_chars);
    extract_plain_text_entities(source.text, content_max, content_overlap)
}

/// What a file no adapter parses still yields: its text, chunked, and no
/// graph. Nothing was walked, so there are no edges to partition.
fn fallback_output(
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
) -> ExtractionOutput {
    ExtractionOutput {
        fragments: extract_plain_code_entities(source, max_chars, overlap_chars),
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
    /// Drives the language-specific scope separator; queries spell Java and Kotlin
    /// scopes with dots (`CallHierarchy.Base::bar`) and the rest with `::`.
    format: FileFormat,
    /// Pure declaration without a body (C/C++ prototypes); definitions
    /// shadow them in name-based binding.
    is_declaration: bool,
    is_conditional: bool,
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
        // Kotlin package members and explicit imports compete even with a
        // same-file declaration. Only the resolver sees the full candidate set.
        if format != FileFormat::Kotlin && !adapter.is_declaration(entity, source) {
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
            && (csharp_preprocessor::activity(entity, source).is_none()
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
            end_node: cpp_shared_body(entity, &graph_context.cpp_shared_bodies).unwrap_or(entity),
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
        // Both alternative C++ methods own the calls in the shared body.
        let shared = (entity.end_node != entity.node).then_some(entity.end_node);
        for part in std::iter::once(entity.node).chain(shared) {
            scan_call_edges(part, entity_index, source, format, graph_context, boundary);
            scan_binding_declarations(part, entity_index, source, format, graph_context, boundary);
        }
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

fn script_statement(node: Node<'_>, format: FileFormat, adapter: &LanguageAdapter) -> bool {
    if format == FileFormat::CSharp {
        return csharp_top_level_statement(node);
    }
    node.parent()
        .is_some_and(|parent| parent.kind() == "source_file")
        && !node.is_extra()
        && !node.is_error()
        && !adapter.is_entity(node)
        && !matches!(
            node.kind(),
            "shebang" | "file_annotation" | "package_header" | "import"
        )
}

fn add_script_entry<'tree>(
    root: Node<'tree>,
    adapter: &LanguageAdapter,
    format: FileFormat,
    source: &[u8],
    out: &mut Vec<CodeEntity<'tree>>,
    context: &mut WalkContext,
) {
    let mut pending = vec![root];
    let mut statements = Vec::new();
    while let Some(node) = pending.pop() {
        for child in named_children(node) {
            if format == FileFormat::CSharp
                && csharp_preprocessor::activity(child, source) == Some(false)
            {
                continue;
            }
            if script_statement(child, format, adapter) {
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
    context.script_entry = Some(owner);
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
        format,
        is_declaration: false,
        is_conditional: false,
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
        if format == FileFormat::CSharp
            && csharp_preprocessor::activity(child, source) == Some(false)
        {
            continue;
        }
        if condition_id == Some(child.id()) || alternative == Some(child) {
            continue;
        }
        let is_scope = adapter.is_scope(child);
        let is_entity = adapter.is_entity(child);
        let entry = graph_context
            .script_entry
            .filter(|_| script_statement(child, format, adapter));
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
            let mut child_breadcrumb = if format == FileFormat::Ruby {
                adapter.scope_breadcrumb(child, source, &breadcrumb)
            } else {
                breadcrumb.to_vec()
            };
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
            .and_then(|cond| csharp_preprocessor::condition(cond, source))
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
    package: Option<&str>,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    let metadata = code_entity_metadata(entity, source.text, package);
    let (content_max, content_overlap) = chunk_options_for_metadata_with_path(
        max_chars,
        overlap_chars,
        Some(&metadata),
        Some(source.relative_path),
    );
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
        source.text,
        range.start_byte_offset(),
        range.end_byte_offset(),
    )
    .expect("parser range is valid UTF-8")
    .to_owned();
    output.push(ExtractedEntity {
        source_range: Range::Text(range),
        source_map: None,
        fragments: text_fragments(&content, content_max, content_overlap),
        content: Content::Text(content),
        metadata: Some(metadata),
    });
}

// PHP, Kotlin, Ruby and C# retain all code outside declarations. JS/TS also needs the bodies of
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
                | FileFormat::Kotlin
                | FileFormat::Php
                | FileFormat::Ruby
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
            while let Some(comment) = sibling.filter(|node| {
                node.kind() == "comment"
                    || (format == FileFormat::Kotlin
                        && matches!(node.kind(), "line_comment" | "block_comment"))
            }) {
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
    // the statements between declarations. C/C++, C#, Kotlin, Ruby and PHP gaps are the whole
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

    let (gap_max, gap_overlap) = plain_code_chunk_options(source, max_chars, overlap_chars);
    let line_offsets = line_byte_offsets(source.text);
    for (start, end) in gaps {
        let gap = &source.text[start..end];
        let text = gap.trim();
        if !has_searchable_text(text, format) {
            continue;
        }
        let text_start = start + (gap.len() - gap.trim_start().len());
        let chunks = extract_plain_text_entities(text, gap_max, gap_overlap);
        let remapped = remap_script_block_entities(source, chunks, &line_offsets, text_start);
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
fn has_searchable_text(text: &str, format: FileFormat) -> bool {
    // Ruby expressions like $! and $/ contain no letters or digits.
    if format == FileFormat::Ruby {
        return text.chars().any(|ch| !ch.is_whitespace() && ch != ';');
    }
    text.replace("<?php", "")
        .replace("<?=", "")
        .replace("<?", "")
        .replace("?>", "")
        .chars()
        .any(char::is_alphanumeric)
}

fn code_entity_metadata(
    entity: &CodeEntity<'_>,
    source: &str,
    package: Option<&str>,
) -> EntityMetadata {
    // Java and Kotlin scopes join with dots — `CallHierarchy.Base::bar` is the language's
    // own qualified-member spelling, and relationship queries split the symbol
    // at the last `::` expecting exactly that scope spelling.
    let scope_separator = match entity.format {
        FileFormat::Java | FileFormat::Kotlin => ".",
        _ => "::",
    };
    EntityMetadata::Code(CodeMetadata {
        symbol_type: entity.symbol_type,
        symbol_name: entity.name.clone(),
        scope: (!entity.breadcrumb.is_empty()).then(|| entity.breadcrumb.join(scope_separator)),
        signature: entity.signature.clone(),
        documentation: entity.documentation.clone(),
        visibility: (entity.format == FileFormat::Kotlin
            && entity.name.as_deref() != Some("<top-level>"))
        .then(|| kotlin::visibility(entity.node)),
        language: Some(entity.language),
        arity: entity.arity,
        is_exported: entity.is_exported,
        is_declaration: entity.is_declaration,
        is_conditional: entity.is_conditional,
        has_rust_path_override: entity.format == FileFormat::Rust
            && entity.node.kind() == "mod_item"
            && rust_modules::has_path_override(entity.node, source),
        package: package.map(str::to_owned),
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

/// The `package` a Java or Kotlin source declares, read once at the root
/// of its syntax tree: `Some("")` when the file declares none (the default
/// package), `None` for languages without the declaration. A Java symbol's
/// name does not carry the package, so this is the only evidence that
/// distinguishes `my.List` from a same-named class elsewhere.
///
/// The name is rebuilt from the declaration's identifiers rather than sliced
/// from the source: comments and linebreaks between the segments are extras
/// the grammar allows (`package com /* note */ . acme;`), and they would
/// otherwise become part of the package this file is known by.
fn source_package(root: Node<'_>, source: &[u8], format: FileFormat) -> Option<String> {
    if format == FileFormat::Kotlin {
        let package = kotlin::child(root, "package_header")
            .and_then(|header| kotlin::child(header, "qualified_identifier"))
            .map(|path| kotlin::dotted(path, source));
        return Some(package.unwrap_or_default());
    }
    if format != FileFormat::Java {
        return None;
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
    let line_offsets = line_byte_offsets(source.text);
    let mut fragments = Vec::new();
    for block in find_script_blocks(source.text) {
        let block_source = TextSource {
            relative_path: source.relative_path,
            formats: std::slice::from_ref(&block.format),
            text: block.text,
        };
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
    line_offsets: &[usize],
    start_byte_offset: usize,
) -> Vec<ExtractedEntity> {
    fragments
        .into_iter()
        .map(|mut entity| {
            if let Range::Text(range) = &mut entity.source_range {
                *range = crate::utils::text_range_from_offsets(
                    source.text,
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
mod tests;

//! C#-specific cross-file resolution rules.
//!
//! Keeps C# project boundaries (`.csproj`), `partial` type identity,
//! `using Alias = Target;` shadowing, generic type/method arity, overload
//! arity disambiguation, constructor lookup, and `Contains`-based scope walks
//! isolated from the shared language-agnostic resolver.

mod compile_items;
mod factories;
mod projects;

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Outcome, Rule, RuleCaches, compatible_candidates, importing_dir, member_resolution};
use crate::domain::{FileFormat, GraphEdgeKind, SymbolType, formats_for_path};
use crate::storage::graph::{NameIndexEntry, Resolution, StoredPendingRef};
use crate::storage::{IndexStore, ResolutionSnapshot};

const PROJECT_LAYOUT_KEY: &str = "csharp_projects";

/// Resolved `.csproj` ownership of a workspace directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum CSharpProject {
    /// Exactly one `.csproj` file owns the directory (workspace-relative path).
    Single(String),
    /// Multiple `.csproj` files live in the same directory; without `MSBuild`
    /// `<Compile>` evaluation, cross-file `partial` merging is refused.
    Ambiguous(String),
    /// No enclosing `.csproj` exists within the workspace root.
    None,
}

impl CSharpProject {
    fn fingerprint(&self) -> String {
        match self {
            Self::Single(path) => format!("single:{path}"),
            Self::Ambiguous(dir) => format!("ambiguous:{dir}"),
            Self::None => "none".to_owned(),
        }
    }
}

/// Parsed file- or namespace-scoped import; `*` denotes an unmodeled import.
#[derive(Clone, Debug)]
struct UsingAlias {
    scope: Option<String>,
    block: Option<std::ops::Range<(usize, usize)>>,
    alias: String,
    target: String,
}

/// Per-sweep C# caches held inside [`RuleCaches`].
#[derive(Default)]
pub(super) struct CSharpCaches {
    projects: HashMap<String, CSharpProject>,
    contains_parent: HashMap<String, Option<String>>,
    using_aliases: HashMap<u32, Vec<UsingAlias>>,
    type_identities: HashMap<String, Vec<(String, u32)>>,
    linked_sources: HashMap<String, compile_items::Includes>,
    project_references: HashMap<String, BTreeSet<String>>,
    namespace_prefixes: Option<HashMap<String, HashSet<u32>>>,
}

/// Canonical C# namespace/type path: collapses dotted namespace segments
/// (`Acme.Models::Worker`) into the same `::` form as nested namespaces
/// (`Acme::Models::Worker`) and qualified type references
/// (`Acme.Models.Worker` → `Acme::Models::Worker`).
pub(super) fn canonical_path(path: &str) -> std::borrow::Cow<'_, str> {
    if path.contains('.') {
        std::borrow::Cow::Owned(path.replace('.', "::"))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// Detects whether the `.csproj` project layout for indexed C# files changed
/// since the previous sweep and requeues resolved/failed C# references so
/// incremental refreshes stay consistent with a full rebuild.
pub(super) fn sync_project_layout(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    caches: &mut RuleCaches,
    signal: Option<&CancellationToken>,
) -> crate::EngineResult<()> {
    let Some(root) = caches.source_root.clone() else {
        return Ok(());
    };
    let mut dirs = BTreeSet::new();
    for (_, path) in snapshot.indexed_paths() {
        super::throw_if_cancelled(signal)?;
        if formats_for_path(Path::new(path)).contains(&FileFormat::CSharp) {
            dirs.insert(importing_dir(path).to_owned());
        }
    }
    if dirs.is_empty() {
        if store.resolver_state(PROJECT_LAYOUT_KEY)?.is_some() {
            store.delete_resolver_state(PROJECT_LAYOUT_KEY)?;
        }
        return Ok(());
    }
    let mut layout = serde_json::Map::new();
    for dir in dirs {
        super::throw_if_cancelled(signal)?;
        let project = nearest_project(&dir, Some(root.as_path()), &mut caches.csharp.projects);
        let references = match &project {
            CSharpProject::Single(path) => project_references(path, caches).clone(),
            _ => BTreeSet::new(),
        };
        let linked = match &project {
            CSharpProject::Single(path) => caches
                .csharp
                .linked_sources
                .entry(path.clone())
                .or_insert_with(|| compile_items::read(&root, path))
                .fingerprint(),
            _ => (Vec::new(), Vec::new()),
        };
        layout.insert(
            dir,
            serde_json::json!({"project": project.fingerprint(), "references": references, "linked": linked}),
        );
    }
    super::throw_if_cancelled(signal)?;
    let previous = store.resolver_state(PROJECT_LAYOUT_KEY)?;
    let fingerprint = Value::Object(layout.clone()).to_string();
    if previous.as_deref() != Some(fingerprint.as_str()) {
        if previous
            .as_deref()
            .is_some_and(|old| project_ownership_changed(old, &layout))
        {
            store.requeue_language_resolutions("csharp")?;
        }
        store.set_resolver_state(PROJECT_LAYOUT_KEY, &fingerprint)?;
    }
    Ok(())
}

fn project_ownership_changed(previous: &str, layout: &serde_json::Map<String, Value>) -> bool {
    let Ok(previous) = serde_json::from_str::<serde_json::Map<String, Value>>(previous) else {
        return true;
    };
    layout
        .iter()
        .any(|(dir, owner)| previous.get(dir).is_some_and(|old| old != owner))
}

/// Entity IDs of the calling C# owner followed by any enclosing non-type
/// callable scopes (overloaded methods, constructors, properties, indexers,
/// operators, destructors, events, nested local functions) via persisted
/// `Contains` edges, innermost first.
pub(super) fn enclosing_function_ids(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<String>> {
    let mut ids = vec![stored.reference.owner_id.clone()];
    let mut current = stored.reference.owner_id.clone();
    for _ in 0..32 {
        let Some(parent_id) = containing_entity(store, &current, caches)? else {
            break;
        };
        let Some(parent) = entry_by_id(snapshot, &parent_id) else {
            break;
        };
        if parent.declares_type
            || matches!(
                parent.symbol_type,
                Some(SymbolType::Class | SymbolType::Interface | SymbolType::Module)
            )
        {
            break;
        }
        ids.push(parent_id.clone());
        current = parent_id;
    }
    Ok(ids)
}

/// Resolves a C# `new Type(...)` construction site before parameter shadowing
/// and implicit-`this` member lookup run, so `new Item()` never binds to a
/// same-named method `Item Item()` or gets shadowed by a parameter named `Item`.
pub(super) fn resolve_constructor(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<Outcome>> {
    if stored.language != "csharp" || stored.reference.ref_kind != GraphEdgeKind::Calls {
        return Ok(None);
    }
    let is_new = stored
        .reference
        .metadata
        .get("constructs")
        .and_then(Value::as_str)
        == Some("new");
    if !is_new {
        return Ok(None);
    }
    let type_spelling = stored
        .reference
        .metadata
        .get("rawText")
        .and_then(Value::as_str)
        .map_or_else(
            || match stored.reference.receiver_name.as_deref() {
                Some(receiver) => format!("{receiver}.{}", stored.reference.ref_name),
                None => stored.reference.ref_name.clone(),
            },
            str::to_owned,
        );
    let Some(resolved_type) =
        resolve_type_candidates(store, snapshot, stored, &type_spelling, caches)?
    else {
        return Ok(Some(Outcome::Deferred));
    };
    let Some(tail) = resolved_type.canonical_scope.rsplit("::").next() else {
        return Ok(Some(Outcome::Deferred));
    };
    let Some(compatible) = compatible_candidates(snapshot, tail, &stored.language) else {
        return Ok(Some(Outcome::Deferred));
    };
    let mut constructors = Vec::new();
    for hit in compatible {
        if !hit.is_constructor {
            continue;
        }
        if hit.has_internal_linkage && hit.file_id != stored.file_id {
            continue;
        }
        if containing_entity(store, &hit.entity_id, caches)?
            .is_some_and(|parent| resolved_type.type_ids.contains(&parent))
        {
            constructors.push(hit);
        }
    }
    if stored.reference.arity == Some(0)
        && let [only] = resolved_type.candidates.as_slice()
        && only.is_csharp_struct
        && !constructors.iter().any(|hit| hit.arity == Some(0))
    {
        return Ok(Some(Outcome::Resolved {
            resolution: member_resolution(stored, only),
            rule: Rule::Receiver,
        }));
    }
    constructors.extend(
        resolved_type
            .candidates
            .iter()
            .copied()
            .filter(|hit| hit.symbol_type == Some(SymbolType::Class) && hit.arity.is_some()),
    );
    if !constructors.is_empty() {
        if let [only] = resolved_type.candidates.as_slice()
            && conditional_overloads(snapshot, stored.reference.arity, &constructors)
        {
            return Ok(Some(Outcome::Resolved {
                resolution: member_resolution(stored, only),
                rule: Rule::Receiver,
            }));
        }
        let constructor = select_callable(stored.reference.arity, None, constructors)
            .filter(|hit| !snapshot.is_conditional(&hit.entity_id));
        return Ok(Some(match constructor {
            Some(hit) => Outcome::Resolved {
                resolution: member_resolution(stored, hit),
                rule: Rule::Receiver,
            },
            None => Outcome::Deferred,
        }));
    }
    // With no explicit constructor, a 0-argument `new T()` resolves to the
    // type itself when it is an unambiguous single-declaration class/struct/record.
    if stored.reference.arity == Some(0)
        && let [only] = resolved_type.candidates.as_slice()
        && only.symbol_type == Some(SymbolType::Class)
    {
        return Ok(Some(Outcome::Resolved {
            resolution: member_resolution(stored, only),
            rule: Rule::Receiver,
        }));
    }
    Ok(Some(Outcome::Deferred))
}

// Build-dependent overloads can still identify one unconditional type.
// Never pick an individual constructor without knowing the build symbols.
// Count only exact arities here. Optional parameters cannot establish that
// different conditional declarations are interchangeable.
fn conditional_overloads(
    snapshot: &ResolutionSnapshot,
    arity: Option<usize>,
    candidates: &[&NameIndexEntry],
) -> bool {
    let Some(count) = arity.and_then(|n| u32::try_from(n).ok()) else {
        return false;
    };
    candidates
        .iter()
        .filter(|hit| hit.arity == Some(count))
        .nth(1)
        .is_some()
        && candidates
            .iter()
            .all(|hit| snapshot.is_conditional(&hit.entity_id))
}

pub(super) fn resolve_call(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    hits: &[&NameIndexEntry],
    caches: &mut RuleCaches,
) -> crate::EngineResult<Outcome> {
    let receiver = stored.reference.receiver_name.as_deref();
    let constructed_type = receiver
        .and_then(|receiver| receiver.strip_prefix("[[new:"))
        .and_then(|ty| ty.strip_suffix("]]"));
    let resolved = match (receiver, constructed_type) {
        (_, Some(ty)) => resolve_typed_member(store, snapshot, stored, ty, hits, caches)?,
        (None | Some("this"), None) => {
            resolve_enclosing(store, snapshot, stored, hits, receiver.is_some(), caches)?
        }
        (Some("base"), None) => None,
        (Some(receiver), None)
            if receiver_starts_with_generic_type(receiver) || receiver.contains("::") =>
        {
            resolve_typed_member(store, snapshot, stored, receiver, hits, caches)?
        }
        (Some(receiver), None) => {
            let explicit_member = receiver.strip_prefix("this.");
            let spelling = explicit_member.unwrap_or(receiver);
            let head = spelling.split(['.', ':']).next().unwrap_or(spelling);
            let name = head.strip_prefix('@').unwrap_or(head);
            let binding = if explicit_member.is_some() {
                super::ReceiverBinding::Absent
            } else {
                super::declared_receiver_type(store, snapshot, stored, name, caches)?
            };
            match binding {
                super::ReceiverBinding::Known(bound) if head == receiver => {
                    let declaration =
                        receiver_declaration_context(store, snapshot, stored, name, caches)?;
                    if let Some(factory) = bound.strip_prefix("$factory:") {
                        factories::resolve(store, snapshot, &declaration, factory, hits, caches)?
                    } else {
                        resolve_typed_member(store, snapshot, &declaration, &bound, hits, caches)?
                    }
                }
                super::ReceiverBinding::Absent => {
                    match value_members(store, snapshot, stored, name, caches)?.as_slice() {
                        [member] if head == spelling => resolve_value_member_call(
                            store, snapshot, stored, member, hits, caches,
                        )?,
                        [] if explicit_member.is_none() => {
                            resolve_typed_member(store, snapshot, stored, receiver, hits, caches)?
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
    };
    Ok(
        match resolved.filter(|resolution| !snapshot.is_conditional(&resolution.target_id)) {
            Some(resolution) => Outcome::Resolved {
                resolution,
                rule: Rule::Receiver,
            },
            None => Outcome::Deferred,
        },
    )
}

fn receiver_starts_with_generic_type(receiver: &str) -> bool {
    receiver
        .split(['.', ':'])
        .next()
        .is_some_and(|head| head.contains('<'))
}

/// Captured values keep the type scope of their declaration. A type parameter
/// on a nested local function must not reinterpret an outer concrete binding.
fn receiver_declaration_context(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    name: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<StoredPendingRef> {
    let mut owners = enclosing_function_ids(store, snapshot, stored, caches)?;
    owners.extend(
        enclosing_type_ids(store, snapshot, &stored.reference.owner_id, caches)?
            .into_iter()
            .take(1),
    );
    for owner in owners {
        let bindings = match caches.declared_bindings.entry(owner.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(store.declared_bindings(&owner)?),
        };
        if let Some(binding) = bindings.iter().rev().find(|binding| {
            binding.name == name
                && super::binding_holds_at_position(
                    binding,
                    stored.reference.line,
                    stored.reference.column,
                )
        }) {
            let mut declaration = stored.clone();
            declaration.reference.owner_id = owner;
            declaration.reference.line = binding.line as usize;
            declaration.reference.column = binding.column as usize;
            return Ok(declaration);
        }
    }
    Ok(stored.clone())
}

fn resolve_value_member_call(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    member: &NameIndexEntry,
    hits: &[&NameIndexEntry],
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<Resolution>> {
    if snapshot.is_conditional(&member.entity_id) {
        return Ok(None);
    }
    let bindings = match caches.declared_bindings.entry(member.entity_id.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(store.declared_bindings(&member.entity_id)?),
    };
    let Some(binding) = bindings
        .iter()
        .find(|binding| binding.name == "$member_type")
    else {
        return Ok(None);
    };
    let bound = binding.bound_type.clone();
    let mut declaration = stored.clone();
    declaration.file_id = member.file_id;
    declaration.reference.owner_id.clone_from(&member.entity_id);
    declaration.reference.line = binding.line as usize;
    declaration.reference.column = binding.column as usize;
    resolve_typed_member(store, snapshot, &declaration, &bound, hits, caches)
}

fn value_members<'s>(
    store: &IndexStore,
    snapshot: &'s ResolutionSnapshot,
    stored: &StoredPendingRef,
    name: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<&'s NameIndexEntry>> {
    let Some(hits) = snapshot.lookup_candidates(name) else {
        return Ok(Vec::new());
    };
    let mut members = Vec::new();
    for hit in hits
        .iter()
        .filter(|hit| hit.symbol_type == Some(SymbolType::Value))
    {
        if let Some(parent) = containing_entity(store, &hit.entity_id, caches)? {
            members.push((parent, hit));
        }
    }
    if !members.is_empty() {
        for enclosing in enclosing_type_ids(store, snapshot, &stored.reference.owner_id, caches)? {
            if let Some(entry) = entry_by_id(snapshot, &enclosing) {
                let owners = same_type_entity_ids(store, snapshot, stored, entry, caches)?;
                let found: Vec<_> = members
                    .iter()
                    .filter(|(parent, _)| owners.contains(parent))
                    .map(|(_, hit)| *hit)
                    .collect();
                if !found.is_empty() {
                    return Ok(found);
                }
                if types_have_bases(store, &owners, caches)? {
                    return Ok(Vec::new());
                }
            }
        }
    }
    Ok(Vec::new())
}

/// Resolves a C# bare or `this`-qualified call against enclosing **type**
/// scopes (in-file or across same-project `partial` declarations of the same
/// generic arity), innermost first.
///
/// In-scope local functions are bound during file partition with block-extent
/// checks, so walking enclosing type entities alone ensures an out-of-block
/// local function can never hijack a bare call meant for a class member.
fn resolve_enclosing(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    hits: &[&NameIndexEntry],
    explicit_this: bool,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<Resolution>> {
    let mut type_ids = enclosing_type_ids(store, snapshot, &stored.reference.owner_id, caches)?;
    let entry_scope = type_ids.is_empty()
        && !explicit_this
        && enclosing_function_ids(store, snapshot, stored, caches)?
            .iter()
            .any(|id| {
                snapshot
                    .entity_record(id)
                    .is_some_and(|record| record.name == "<top-level>")
            });
    if entry_scope {
        // The generated entry belongs to the global partial Program type.
        // Only explicit static members can be used without an instance here.
        if let Some(program) =
            resolve_type_candidates(store, snapshot, stored, "global::Program", caches)?
        {
            type_ids.extend(
                program
                    .candidates
                    .into_iter()
                    .filter(|hit| hit.is_partial)
                    .map(|hit| hit.entity_id.clone()),
            );
        }
    }
    let scopes: Vec<String> = if explicit_this {
        type_ids.into_iter().take(1).collect()
    } else {
        type_ids
    };
    for enclosing_type_id in scopes {
        let Some(enclosing_entry) = entry_by_id(snapshot, &enclosing_type_id) else {
            continue;
        };
        let matching_type_ids =
            same_type_entity_ids(store, snapshot, stored, enclosing_entry, caches)?;
        let mut found = Vec::new();
        for &hit in hits {
            if entry_scope {
                let bindings = match caches.declared_bindings.entry(hit.entity_id.clone()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(store.declared_bindings(&hit.entity_id)?),
                };
                if !bindings
                    .iter()
                    .any(|binding| binding.name == "$static_member")
                {
                    continue;
                }
            }
            if hit.is_constructor {
                continue;
            }
            if hit.has_internal_linkage && hit.file_id != stored.file_id {
                continue;
            }
            if containing_entity(store, &hit.entity_id, caches)?
                .is_some_and(|parent| matching_type_ids.contains(&parent))
            {
                found.push(hit);
            }
        }
        if !found.is_empty() {
            return Ok(select_member(stored, found));
        }
        if types_have_bases(store, &matching_type_ids, caches)? {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Resolves a C# member call through a typed receiver (`worker.Flush()`,
/// `other?.Flush()`, `cache.Get()`), respecting `using` aliases, language
/// compatibility, `.csproj` project boundaries (before namespace narrowing),
/// generic arity, partial type merging, and overload argument counts.
fn resolve_typed_member(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    bound_type: &str,
    hits: &[&NameIndexEntry],
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<Resolution>> {
    let Some(resolved_type) = resolve_type_candidates(store, snapshot, stored, bound_type, caches)?
    else {
        return Ok(None);
    };
    let mut found = Vec::new();
    for &hit in hits {
        if hit.is_constructor {
            continue;
        }
        if hit.has_internal_linkage && hit.file_id != stored.file_id {
            continue;
        }
        if containing_entity(store, &hit.entity_id, caches)?
            .is_some_and(|parent| resolved_type.type_ids.contains(&parent))
        {
            found.push(hit);
        }
    }
    Ok(select_member(stored, found))
}

fn select_member(stored: &StoredPendingRef, found: Vec<&NameIndexEntry>) -> Option<Resolution> {
    let mut pairs = HashMap::new();
    let mut paired_definitions = HashSet::new();
    for declaration in found.iter().filter(|hit| hit.is_declaration) {
        let mut matching = found.iter().copied().filter(|definition| {
            !definition.is_declaration
                && definition.csharp_generic_arity == declaration.csharp_generic_arity
                && definition
                    .parameters
                    .as_deref()
                    .zip(declaration.parameters.as_deref())
                    .is_some_and(|(left, right)| {
                        left == right || canonical_parameters(left) == canonical_parameters(right)
                    })
        });
        if let Some(only) = matching.next()
            && matching.next().is_none()
        {
            pairs.insert(declaration.entity_id.as_str(), only);
            paired_definitions.insert(only.entity_id.as_str());
        }
    }
    let mut candidates = found;
    if !pairs.is_empty() {
        candidates.retain(|hit| !paired_definitions.contains(hit.entity_id.as_str()));
    }
    let selected = select_callable(stored.reference.arity, call_type_arity(stored), candidates)?;
    let target = if selected.is_declaration {
        *pairs.get(selected.entity_id.as_str())?
    } else {
        selected
    };
    Some(member_resolution(stored, target))
}

fn canonical_parameters(parameters: &str) -> String {
    let mut canonical = String::new();
    let mut rest = parameters;
    while !rest.is_empty() {
        let end = rest
            .find(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '@')
            .unwrap_or(rest.len());
        let (token, tail) = rest.split_at(end);
        let intrinsic = match token {
            "bool" => "Boolean",
            "byte" => "Byte",
            "sbyte" => "SByte",
            "short" => "Int16",
            "ushort" => "UInt16",
            "int" => "Int32",
            "uint" => "UInt32",
            "long" => "Int64",
            "ulong" => "UInt64",
            "nint" => "IntPtr",
            "nuint" => "UIntPtr",
            "char" => "Char",
            "float" => "Single",
            "double" => "Double",
            "decimal" => "Decimal",
            "string" => "String",
            "object" => "Object",
            _ => "",
        };
        if intrinsic.is_empty() {
            canonical.push_str(token);
        } else {
            canonical.push_str("global::System.");
            canonical.push_str(intrinsic);
        }
        let Some(separator) = tail.chars().next() else {
            break;
        };
        canonical.push(separator);
        rest = &tail[separator.len_utf8()..];
    }
    canonical
}

struct ResolvedType<'s> {
    canonical_scope: String,
    type_ids: HashSet<String>,
    candidates: Vec<&'s NameIndexEntry>,
}

#[derive(Clone, Debug)]
struct ParsedTypePath {
    global: bool,
    alias_qualified: bool,
    segments: Vec<(String, u32)>,
}

impl ParsedTypePath {
    fn canonical_names(&self) -> String {
        self.segments
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join("::")
    }

    fn tail(&self) -> Option<(&str, u32)> {
        self.segments
            .last()
            .map(|(name, arity)| (name.as_str(), *arity))
    }
}

/// Parses a C# type spelling from either a `Declares` bound type
/// (``Acme.Models.Cache`1``, `::Worker`) or constructor `rawText`
/// (`Acme.Models.Cache<int>`, `global::@Worker`).
fn parse_type_path(raw: &str) -> Option<ParsedTypePath> {
    let mut text = raw.trim();
    if text.is_empty() || text == "?" {
        return None;
    }
    // Strip trailing nullable `?` or pointer `*`.
    while let Some(stripped) = text.strip_suffix(['?', '*']) {
        text = stripped.trim_end();
    }
    let mut global = false;
    if let Some(rest) = text.strip_prefix("::") {
        global = true;
        text = rest.trim_start();
    } else if let Some(rest) = text.strip_prefix("global::") {
        global = true;
        text = rest.trim_start();
    }
    let alias_qualified = !global
        && text
            .split(['.', '<', '`'])
            .next()
            .is_some_and(|head| head.contains("::"));
    let mut segments = Vec::new();
    let mut angle_depth = 0usize;
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = text[i..].chars().next()?;
        match ch {
            '<' => {
                angle_depth += 1;
                i += 1;
            }
            '>' => {
                angle_depth = angle_depth.saturating_sub(1);
                i += 1;
            }
            '.' if angle_depth == 0 => {
                segments.push(parse_type_segment(&text[start..i])?);
                i += 1;
                start = i;
            }
            ':' if angle_depth == 0 && text[i..].starts_with("::") => {
                segments.push(parse_type_segment(&text[start..i])?);
                i += 2;
                start = i;
            }
            _ => i += ch.len_utf8(),
        }
    }
    if start < text.len() {
        segments.push(parse_type_segment(&text[start..])?);
    }
    (!segments.is_empty()).then_some(ParsedTypePath {
        global,
        alias_qualified,
        segments,
    })
}

fn parse_type_segment(segment: &str) -> Option<(String, u32)> {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((name, arity_str)) = trimmed.split_once('`') {
        let arity = arity_str.trim().parse::<u32>().ok()?;
        let normalized = name.trim().strip_prefix('@').unwrap_or(name.trim());
        return (!normalized.is_empty()).then(|| (normalized.to_owned(), arity));
    }
    if let Some(open) = trimmed.find('<') {
        let name = trimmed[..open].trim();
        let normalized = name.strip_prefix('@').unwrap_or(name);
        let arity = count_angle_args(&trimmed[open..])?;
        return (!normalized.is_empty()).then(|| (normalized.to_owned(), arity));
    }
    let normalized = trimmed.strip_prefix('@').unwrap_or(trimmed);
    (!normalized.is_empty()).then(|| (normalized.to_owned(), 0))
}

fn count_angle_args(slice: &str) -> Option<u32> {
    if !slice.starts_with('<') {
        return None;
    }
    let mut depth = 0usize;
    let mut commas = 0u32;
    let mut saw_token = false;
    for ch in slice.chars() {
        match ch {
            '<' => depth += 1,
            '(' | '[' => {
                saw_token = true;
                depth += 1;
            }
            ')' | ']' => depth = depth.checked_sub(1)?,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    // `<,>` has no tokens but still names two parameters.
                    return (saw_token || commas > 0).then_some(commas + 1);
                }
            }
            ',' if depth == 1 => commas += 1,
            c if depth == 1 && !c.is_whitespace() => saw_token = true,
            _ => {}
        }
    }
    None
}

enum AliasMatch {
    None,
    /// Matched a `using Alias = Target;` whose target cannot be resolved to a
    /// named type (e.g. a tuple or predefined type), shadowing any decoy.
    Opaque {
        scope: Option<String>,
    },
    /// Matched a `using Alias = Target;` with an expanded global target path.
    Expanded {
        scope: Option<String>,
        path: ParsedTypePath,
    },
}

// The alias, project, arity and scope narrowing steps share one candidate
// list; splitting them would only pass that list between helpers.
#[allow(clippy::too_many_lines)]
fn resolve_type_candidates<'s>(
    store: &IndexStore,
    snapshot: &'s ResolutionSnapshot,
    stored: &StoredPendingRef,
    bound_type: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<ResolvedType<'s>>> {
    let Some(mut parsed) = parse_type_path(bound_type) else {
        return Ok(None);
    };
    let mut owner_scopes = snapshot
        .entity_record(&stored.reference.owner_id)
        .map(|record| enclosing_scopes(&record.qualified_name))
        .unwrap_or_default();
    // Primary-constructor annotations are owned by the type itself; its
    // nested types remain visible when resolving in that declaration context.
    if let Some(owner) = entry_by_id(snapshot, &stored.reference.owner_id)
        && owner.declares_type
    {
        owner_scopes.insert(0, canonical_path(&owner.qualified_name).into_owned());
    }

    let mut lookup_scopes = owner_scopes.as_slice();
    if !parsed.global
        && let Some((head, head_arity)) = parsed.segments.first()
        && *head_arity == 0
    {
        if !parsed.alias_qualified
            && let Some((owner, scope)) =
                type_parameter_scope(store, snapshot, stored, head, caches)?
            && (owner == stored.reference.owner_id
                || !exists_strictly_inside_scope(
                    store,
                    snapshot,
                    stored,
                    &parsed,
                    &owner_scopes,
                    Some(&scope),
                    caches,
                )?)
        {
            return Ok(None);
        }
        let aliases = file_using_aliases(store, stored.file_id, caches)?;
        match match_using_alias(
            &aliases,
            &owner_scopes,
            head,
            &parsed.segments[1..],
            (stored.reference.line, stored.reference.column),
        ) {
            AliasMatch::None if parsed.alias_qualified => return Ok(None),
            AliasMatch::None => {}
            AliasMatch::Opaque { scope } => {
                if parsed.alias_qualified
                    || !exists_strictly_inside_scope(
                        store,
                        snapshot,
                        stored,
                        &parsed,
                        &owner_scopes,
                        scope.as_deref(),
                        caches,
                    )?
                {
                    return Ok(None);
                }
            }
            AliasMatch::Expanded { scope, path } => {
                if parsed.alias_qualified
                    || !exists_strictly_inside_scope(
                        store,
                        snapshot,
                        stored,
                        &parsed,
                        &owner_scopes,
                        scope.as_deref(),
                        caches,
                    )?
                {
                    parsed = path;
                    lookup_scopes = scope
                        .as_ref()
                        .and_then(|scope| owner_scopes.iter().position(|owner| owner == scope))
                        .map_or(&[], |start| &owner_scopes[start..]);
                }
            }
        }
    }

    let Some((tail_name, tail_arity)) = parsed.tail() else {
        return Ok(None);
    };
    let Some(raw) = compatible_candidates(snapshot, tail_name, &stored.language) else {
        return Ok(None);
    };
    let head_path = parsed.canonical_names();
    let suffix = format!("::{head_path}");
    let exact_global = parsed.global;

    // 1. Language gate + type filter + internal-linkage filter + generic arity
    //    + path spelling filter.
    let mut candidates = Vec::new();
    for hit in raw {
        if !is_type_candidate(hit) {
            continue;
        }
        if hit.has_internal_linkage && hit.file_id != stored.file_id {
            continue;
        }
        if hit
            .csharp_generic_arity
            .is_some_and(|arity| arity != tail_arity)
        {
            continue;
        }
        let canonical = canonical_path(&hit.qualified_name);
        let path_matches = if exact_global {
            canonical == head_path
        } else if parsed.segments.len() > 1 {
            canonical == head_path || canonical.ends_with(&suffix)
        } else {
            true
        };
        if !path_matches {
            continue;
        }
        if !matches_enclosing_type_arities(store, snapshot, hit, &parsed.segments, caches)? {
            continue;
        }
        if !project_is_visible(snapshot, stored.file_id, hit.file_id, caches)
            || !type_qualifiers_are_visible(store, snapshot, stored, hit, caches)?
        {
            continue;
        }
        candidates.push(hit);
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    // 2. Narrow visible projects by lexical scope before preferring local
    //    definitions. An unrelated local namespace cannot hide a referenced type.
    if !exact_global {
        candidates = narrow_type_hits(
            store,
            snapshot,
            lookup_scopes,
            stored,
            &parsed.segments,
            &candidates,
            caches,
        )?;
    }

    // 3. Prefer the caller's own project and file-local declarations in that scope.
    candidates = prefer_type_candidates(snapshot, stored, candidates, caches);
    if candidates.is_empty() {
        return Ok(None);
    }

    if candidates
        .iter()
        .any(|candidate| snapshot.is_conditional(&candidate.entity_id))
    {
        return Ok(None);
    }

    // 4. Verify every surviving candidate denotes the same canonical type and
    //    legal cross-file `partial` group within one project.
    let canonical_scope = canonical_path(&candidates[0].qualified_name).into_owned();
    let identity = type_identity(store, snapshot, &candidates[0].entity_id, caches)?;
    for candidate in &candidates {
        if type_identity(store, snapshot, &candidate.entity_id, caches)? != identity {
            return Ok(None);
        }
    }
    let target_files: HashSet<u32> = candidates.iter().map(|hit| hit.file_id).collect();
    if target_files.len() > 1 {
        let target_project = project_for_file(snapshot, candidates[0].file_id, caches);
        if candidates.iter().any(|candidate| {
            !candidate.is_partial
                || !same_project_for_partial(
                    &target_project,
                    &project_for_file(snapshot, candidate.file_id, caches),
                )
        }) {
            return Ok(None);
        }
    }
    let type_ids = candidates
        .iter()
        .map(|hit| hit.entity_id.clone())
        .collect::<HashSet<_>>();
    Ok(Some(ResolvedType {
        canonical_scope,
        type_ids,
        candidates,
    }))
}

fn prefer_type_candidates<'s>(
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    mut candidates: Vec<&'s NameIndexEntry>,
    caches: &mut RuleCaches,
) -> Vec<&'s NameIndexEntry> {
    if candidates.len() >= 2 {
        let caller_project = project_for_file(snapshot, stored.file_id, caches);
        let in_project: Vec<&NameIndexEntry> = candidates
            .iter()
            .copied()
            .filter(|hit| {
                same_project_preference(
                    &caller_project,
                    &project_for_file(snapshot, hit.file_id, caches),
                )
            })
            .collect();
        if !in_project.is_empty() {
            candidates = in_project;
        }
    }

    if candidates
        .iter()
        .any(|hit| hit.has_internal_linkage && hit.file_id == stored.file_id)
    {
        candidates.retain(|hit| hit.has_internal_linkage && hit.file_id == stored.file_id);
    }
    candidates
}

/// Each prefix selects a type or namespace before its members are considered.
/// Local declarations win over imported declarations of either kind.
fn type_qualifiers_are_visible(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    hit: &NameIndexEntry,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let mut current = Some(hit.entity_id.clone());
    for _ in 0..32 {
        let Some(id) = current else { break };
        current = containing_entity(store, &id, caches)?;
        let Some(owner) = entry_by_id(snapshot, &id) else {
            // A named record without candidates is hidden by unfinished same-name
            // evidence. Explicit global paths must not skip that uncertainty.
            if snapshot.entity_record(&id).is_some() {
                return Ok(false);
            }
            continue;
        };
        let identity = type_identity(store, snapshot, &id, caches)?;
        if is_type_candidate(owner) {
            if !qualifier_matches(store, snapshot, stored, &identity, Some(&id), caches)? {
                return Ok(false);
            }
        } else if owner.symbol_type == Some(SymbolType::Module) {
            // Dotted namespaces may have a single Contains edge for many prefixes.
            for end in 1..=identity.len() {
                if !qualifier_matches(store, snapshot, stored, &identity[..end], None, caches)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn qualifier_matches(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    identity: &[(String, u32)],
    type_id: Option<&str>,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let Some((name, _)) = identity.last() else {
        return Ok(false);
    };
    let Some(hits) = compatible_candidates(snapshot, name, &stored.language) else {
        return Ok(false);
    };
    let mut types = Vec::new();
    for candidate in hits {
        if is_type_candidate(candidate)
            && (!candidate.has_internal_linkage || candidate.file_id == stored.file_id)
            && project_is_visible(snapshot, stored.file_id, candidate.file_id, caches)
            && type_identity(store, snapshot, &candidate.entity_id, caches)? == identity
        {
            types.push(candidate);
        }
    }
    let mut namespaces = visible_namespace_files(snapshot, stored, identity, caches);
    let caller_project = project_for_file(snapshot, stored.file_id, caches);
    let has_local_type = types.iter().any(|candidate| {
        same_project_preference(
            &caller_project,
            &project_for_file(snapshot, candidate.file_id, caches),
        )
    });
    let has_local_namespace = namespaces.iter().any(|&file| {
        same_project_preference(&caller_project, &project_for_file(snapshot, file, caches))
    });
    if types
        .iter()
        .any(|candidate| candidate.has_internal_linkage && candidate.file_id == stored.file_id)
        || (has_local_type && !has_local_namespace)
    {
        namespaces.clear();
    } else if has_local_namespace && !has_local_type {
        types.clear();
    }
    let types = prefer_type_candidates(snapshot, stored, types, caches);
    Ok(match type_id {
        Some(id) => {
            namespaces.is_empty()
                && types.iter().any(|candidate| candidate.entity_id == id)
                && !types
                    .iter()
                    .any(|candidate| snapshot.is_conditional(&candidate.entity_id))
        }
        None => types.is_empty() && !namespaces.is_empty(),
    })
}

fn type_parameter_scope(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    name: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<(String, String)>> {
    let marker = format!("$type_parameter:{name}");
    let mut current = Some(stored.reference.owner_id.clone());
    for _ in 0..32 {
        let Some(owner) = current else { break };
        let bindings = match caches.declared_bindings.entry(owner.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(store.declared_bindings(&owner)?),
        };
        if bindings.iter().any(|binding| binding.name == marker)
            && let Some(entry) = snapshot.entity_record(&owner)
        {
            return Ok(Some((
                owner,
                canonical_path(&entry.qualified_name).into_owned(),
            )));
        }
        current = containing_entity(store, &owner, caches)?;
    }
    Ok(None)
}

/// Checks whether the first segment is occupied strictly inside `alias_scope`.
/// A nearer type, namespace, import or base list takes precedence over an outer
/// alias even when the remainder of the qualified path cannot be resolved.
fn exists_strictly_inside_scope(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    parsed: &ParsedTypePath,
    owner_scopes: &[String],
    alias_scope: Option<&str>,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let Some(head) = parsed.segments.first() else {
        return Ok(false);
    };
    let owner_identity = type_identity(store, snapshot, &stored.reference.owner_id, caches)?;
    for scope in owner_scopes
        .iter()
        .map(String::as_str)
        .take_while(|scope| Some(*scope) != alias_scope)
    {
        let mut expected = owner_identity[..scope.split("::").count()].to_vec();
        expected.push(head.clone());
        if scope_declares_head(store, snapshot, stored, &expected, caches)?
            || scope_has_unmodeled_lookup(store, snapshot, stored, scope, None, caches)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Verifies every written qualifier, including non-generic types. Namespace
/// declarations may contain multiple dotted segments but only one Contains edge.
fn matches_enclosing_type_arities(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    hit: &NameIndexEntry,
    segments: &[(String, u32)],
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    Ok(type_identity(store, snapshot, &hit.entity_id, caches)?.ends_with(segments))
}

/// Canonical namespace segments and the arity of every enclosing type form
/// one identity, so `Outer.Inner` and `Outer<T>.Inner` cannot merge.
fn type_identity(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    entity_id: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<(String, u32)>> {
    if let Some(cached) = caches.csharp.type_identities.get(entity_id) {
        return Ok(cached.clone());
    }
    let Some(record) = snapshot.entity_record(entity_id) else {
        return Ok(Vec::new());
    };
    let mut identity: Vec<_> = canonical_path(&record.qualified_name)
        .split("::")
        .map(|name| (name.to_owned(), 0))
        .collect();
    let mut current = Some(entity_id.to_owned());
    for _ in 0..32 {
        let Some(id) = current else { break };
        if let Some(entry) = entry_by_id(snapshot, &id)
            && is_type_candidate(entry)
        {
            let index = canonical_path(&entry.qualified_name).split("::").count() - 1;
            if let Some((_, arity)) = identity.get_mut(index) {
                *arity = entry.csharp_generic_arity.unwrap_or(0);
            }
        }
        current = containing_entity(store, &id, caches)?;
    }
    caches
        .csharp
        .type_identities
        .insert(entity_id.to_owned(), identity.clone());
    Ok(identity)
}

fn match_using_alias(
    aliases: &[UsingAlias],
    owner_scopes: &[String],
    head: &str,
    rest: &[(String, u32)],
    site: (usize, usize),
) -> AliasMatch {
    if aliases.is_empty() {
        return AliasMatch::None;
    }
    // Check innermost enclosing namespace scope first, then outer namespaces,
    // then file-level (`scope == None`).
    for scope in owner_scopes
        .iter()
        .map(|s| Some(s.as_str()))
        .chain(std::iter::once(None))
    {
        if let Some(found) = aliases.iter().rev().find(|alias| {
            alias.alias == head
                && alias.scope.as_deref() == scope
                && alias
                    .block
                    .as_ref()
                    .is_none_or(|block| block.contains(&site))
        }) {
            let Some(mut target) = parse_type_path(&found.target) else {
                return AliasMatch::Opaque {
                    scope: found.scope.clone(),
                };
            };
            target.segments.extend_from_slice(rest);
            return AliasMatch::Expanded {
                scope: found.scope.clone(),
                path: target,
            };
        }
    }
    AliasMatch::None
}

fn file_using_aliases(
    store: &IndexStore,
    file_id: u32,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<UsingAlias>> {
    if let Some(cached) = caches.csharp.using_aliases.get(&file_id) {
        return Ok(cached.clone());
    }
    let imports = caches.imports(store, file_id)?;
    let mut parsed = Vec::new();
    for import in imports.iter() {
        let (scope, block, binding) = match import.specifier.split_once('|') {
            Some((qualified, binding)) => {
                if let Some((scope, bounds)) = qualified.split_once('#') {
                    let point = |text: &str| -> Option<(usize, usize)> {
                        let (line, col) = text.split_once(':')?;
                        Some((line.parse().ok()?, col.parse().ok()?))
                    };
                    let Some(block) = bounds
                        .split_once(',')
                        .and_then(|(start, end)| Some(point(start)?..point(end)?))
                    else {
                        continue;
                    };
                    (Some(scope.to_owned()), Some(block), binding)
                } else {
                    (Some(qualified.to_owned()), None, binding)
                }
            }
            None => (None, None, import.specifier.as_str()),
        };
        let Some((alias, target)) = binding.split_once('=') else {
            continue;
        };
        parsed.push(UsingAlias {
            scope,
            block,
            alias: alias.to_owned(),
            target: target.to_owned(),
        });
    }
    caches.csharp.using_aliases.insert(file_id, parsed.clone());
    Ok(parsed)
}

/// Narrows C# type candidates to the nearest enclosing scope of the caller
/// (nested types, enclosing namespaces, then the global namespace). An
/// unrelated namespace is not visible merely because its type is unique.
fn narrow_type_hits<'s>(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    owner_scopes: &[String],
    stored: &StoredPendingRef,
    segments: &[(String, u32)],
    hits: &[&'s NameIndexEntry],
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<&'s NameIndexEntry>> {
    let owner_identity = type_identity(store, snapshot, &stored.reference.owner_id, caches)?;
    for scope in owner_scopes
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(""))
    {
        let prefix_len = if scope.is_empty() {
            0
        } else {
            scope.split("::").count()
        };
        let mut expected = owner_identity[..prefix_len].to_vec();
        expected.extend_from_slice(segments);
        let mut narrowed = Vec::new();
        for &hit in hits {
            if type_identity(store, snapshot, &hit.entity_id, caches)? == expected {
                narrowed.push(hit);
            }
        }
        if !narrowed.is_empty() {
            return Ok(narrowed);
        }
        // Bind the first segment before looking for the rest. A nearer Q
        // without Worker still prevents retrying Q.Worker in an outer scope.
        if segments.len() > 1
            && scope_declares_head(store, snapshot, stored, &expected[..=prefix_len], caches)?
        {
            return Ok(Vec::new());
        }
        let qualifier = (segments.len() > 1).then(|| segments[0].0.as_str());
        if scope_has_unmodeled_lookup(store, snapshot, stored, scope, qualifier, caches)? {
            return Ok(Vec::new());
        }
    }
    Ok(Vec::new())
}

fn scope_declares_head(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    expected: &[(String, u32)],
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let Some((head, _)) = expected.last() else {
        return Ok(false);
    };
    let Some(hits) = compatible_candidates(snapshot, head, &stored.language) else {
        return Ok(true);
    };
    for hit in hits {
        if is_type_candidate(hit)
            && (!hit.has_internal_linkage || hit.file_id == stored.file_id)
            && project_is_visible(snapshot, stored.file_id, hit.file_id, caches)
            && type_identity(store, snapshot, &hit.entity_id, caches)? == expected
        {
            return Ok(true);
        }
    }
    Ok(!visible_namespace_files(snapshot, stored, expected, caches).is_empty())
}

fn visible_namespace_files(
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    expected: &[(String, u32)],
    caches: &mut RuleCaches,
) -> Vec<u32> {
    if expected.iter().any(|(_, arity)| *arity != 0) {
        return Vec::new();
    }
    // A dotted namespace declaration also declares its intermediate prefixes.
    let namespaces = caches.csharp.namespace_prefixes.get_or_insert_with(|| {
        let mut namespaces: HashMap<String, HashSet<u32>> = HashMap::new();
        for hit in snapshot.namespace_candidates().filter(|hit| {
            snapshot
                .file_formats(hit.file_id)
                .is_some_and(|formats| formats.contains(&FileFormat::CSharp))
        }) {
            let canonical = canonical_path(&hit.qualified_name);
            let mut prefix = canonical.as_ref();
            loop {
                namespaces
                    .entry(prefix.to_owned())
                    .or_default()
                    .insert(hit.file_id);
                let Some((parent, _)) = prefix.rsplit_once("::") else {
                    break;
                };
                prefix = parent;
            }
        }
        namespaces
    });
    let path = expected
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join("::");
    let files = namespaces.get(&path).cloned().unwrap_or_default();
    files
        .into_iter()
        .filter(|&file| project_is_visible(snapshot, stored.file_id, file, caches))
        .collect()
}

fn types_have_bases(
    store: &IndexStore,
    owners: &HashSet<String>,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    for owner in owners {
        let bindings = match caches.declared_bindings.entry(owner.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(store.declared_bindings(owner)?),
        };
        if bindings.iter().any(|binding| binding.name == "$base_types") {
            return Ok(true);
        }
    }
    Ok(false)
}

// Framework disposal interfaces cannot introduce inherited class members.
// A workspace namesake or an alias in this partial declaration can change
// the meaning, so keep the normal inherited-name barrier in those cases.
// This exception is for type lookup only. Bare calls and value members keep
// their existing inherited-name checks. Linked files have no single consuming
// project, so names declared only in a consumer are outside this lookup.
fn has_unmodeled_base(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    part: &NameIndexEntry,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let bindings = match caches.declared_bindings.entry(part.entity_id.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(store.declared_bindings(&part.entity_id)?),
    };
    let Some(binding) = bindings.iter().find(|b| b.name == "$base_types") else {
        return Ok(false);
    };
    let bases = binding.bound_type.clone();
    for base in bases.split('|') {
        let simple = base
            .trim_start_matches("::")
            .strip_prefix("System.")
            .unwrap_or(base);
        if !matches!(simple, "IDisposable" | "IAsyncDisposable")
            || compatible_candidates(snapshot, simple, "csharp").is_some_and(|hits| {
                hits.into_iter().any(|candidate| {
                    is_type_candidate(candidate)
                        && (!candidate.has_internal_linkage || candidate.file_id == part.file_id)
                        && project_is_visible(snapshot, part.file_id, candidate.file_id, caches)
                })
            })
            || file_using_aliases(store, part.file_id, caches)?
                .iter()
                .any(|a| a.alias == simple || a.alias == "System")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Imported or inherited names precede outer scopes even when their actual
/// targets are not modeled. Refuse that fallback after checking own declarations.
fn scope_has_unmodeled_lookup(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    scope: &str,
    qualifier: Option<&str>,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let site = (stored.reference.line, stored.reference.column);
    if file_using_aliases(store, stored.file_id, caches)?
        .iter()
        .any(|import| {
            import.alias == "*"
                && import.scope.as_deref().unwrap_or("") == scope
                && import
                    .block
                    .as_ref()
                    .is_none_or(|block| block.contains(&site))
        })
    {
        return Ok(true);
    }
    let mut owners = enclosing_type_ids(store, snapshot, &stored.reference.owner_id, caches)?;
    // A primary-constructor parameter resolves its type at the type owner itself.
    owners.push(stored.reference.owner_id.clone());
    for owner in owners {
        if let Some(entry) = entry_by_id(snapshot, &owner)
            && entry.declares_type
            && canonical_path(&entry.qualified_name) == scope
        {
            let owners = same_type_entity_ids(store, snapshot, stored, entry, caches)?;
            for id in &owners {
                let Some(part) = entry_by_id(snapshot, id) else {
                    return Ok(true);
                };
                if has_unmodeled_base(store, snapshot, part, caches)? {
                    // A qualified type such as Models.Address can use an outer
                    // namespace only if the direct base cannot hide Models.
                    let Some(head) = qualifier else {
                        return Ok(true);
                    };
                    let Some(base) = factories::direct_base(store, snapshot, &owners, caches)?
                    else {
                        return Ok(true);
                    };
                    let Some(base_type) = entry_by_id(snapshot, &base) else {
                        return Ok(true);
                    };
                    if base_type.is_partial
                        || has_unmodeled_base(store, snapshot, base_type, caches)?
                    {
                        return Ok(true);
                    }
                    for candidate in snapshot.lookup_candidates(head).unwrap_or_default() {
                        if containing_entity(store, &candidate.entity_id, caches)?.as_deref()
                            == Some(base.as_str())
                        {
                            return Ok(true);
                        }
                    }
                }
            }
            return Ok(false);
        }
    }
    Ok(false)
}

/// Selects a single C# callable candidate using explicit generic type-argument
/// arity (`Parse<int>`) and parameter arity (staying conservative whenever any
/// candidate uses optional or `params` parameters).
fn select_callable(
    arity: Option<usize>,
    explicit_type_arity: Option<u32>,
    mut candidates: Vec<&NameIndexEntry>,
) -> Option<&NameIndexEntry> {
    if candidates.is_empty() {
        return None;
    }
    if let Some(expected_type_arity) = explicit_type_arity {
        candidates.retain(|hit| hit.csharp_generic_arity == Some(expected_type_arity));
        if candidates.is_empty() {
            return None;
        }
    } else if arity == Some(0) {
        // Generic type parameters cannot be inferred from zero arguments.
        candidates.retain(|hit| {
            hit.declares_type || hit.csharp_generic_arity.is_none_or(|arity| arity == 0)
        });
        if candidates.is_empty() {
            return None;
        }
    }
    if let Some(count) = arity {
        candidates.retain(|hit| {
            if let Some((required, variadic)) = hit.csharp_variable_arity {
                count >= required as usize
                    && (variadic || hit.arity.is_none_or(|max| count <= max as usize))
            } else {
                hit.arity.is_none_or(|expected| expected as usize == count)
            }
        });
    }
    if let [only] = candidates.as_slice() {
        return Some(only);
    }
    None
}

/// Reads explicit generic type-argument count from a C# call's `rawText`
/// (`Parse<int>` → `Some(1)`, `worker?.Convert<int, string>` → `Some(2)`,
/// `Parse` → `None`).
fn call_type_arity(stored: &StoredPendingRef) -> Option<u32> {
    let raw = stored
        .reference
        .metadata
        .get("rawText")
        .and_then(Value::as_str)?
        .trim_end();
    if !raw.ends_with('>') {
        return None;
    }
    let mut depth = 0usize;
    let mut open = None;
    for (offset, ch) in raw.char_indices().rev() {
        match ch {
            '>' => depth += 1,
            '<' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open = Some(offset);
                    break;
                }
            }
            _ => {}
        }
    }
    count_angle_args(&raw[open?..])
}

/// Canonical enclosing scopes of a C# entity, innermost first. Strips the
/// entity's own member name before normalizing `.` in enclosing namespaces so
/// explicit interface members (`Acme.Models::Worker::IWorker.Run`) keep
/// `Acme::Models::Worker` as their immediate scope.
fn enclosing_scopes(qualified_name: &str) -> Vec<String> {
    let Some((parent, _)) = qualified_name.rsplit_once("::") else {
        return Vec::new();
    };
    let canonical = canonical_path(parent);
    let mut scopes = Vec::new();
    let mut current = canonical.as_ref();
    loop {
        scopes.push(current.to_owned());
        match current.rsplit_once("::") {
            Some((outer, _)) => current = outer,
            None => break,
        }
    }
    scopes
}

fn enclosing_type_ids(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    owner_id: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Vec<String>> {
    let mut types = Vec::new();
    let mut current = owner_id.to_owned();
    for _ in 0..32 {
        let Some(parent_id) = containing_entity(store, &current, caches)? else {
            break;
        };
        if let Some(entry) = entry_by_id(snapshot, &parent_id)
            && entry.declares_type
        {
            types.push(parent_id.clone());
        }
        current = parent_id;
    }
    Ok(types)
}

fn same_type_entity_ids(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    stored: &StoredPendingRef,
    enclosing_entry: &NameIndexEntry,
    caches: &mut RuleCaches,
) -> crate::EngineResult<HashSet<String>> {
    let mut ids = HashSet::new();
    ids.insert(enclosing_entry.entity_id.clone());
    if !enclosing_entry.is_partial {
        return Ok(ids);
    }
    let canonical = canonical_path(&enclosing_entry.qualified_name);
    let Some(tail) = canonical.rsplit("::").next() else {
        return Ok(ids);
    };
    let Some(raw) = compatible_candidates(snapshot, tail, &stored.language) else {
        return Ok(ids);
    };
    let caller_project = project_for_file(snapshot, enclosing_entry.file_id, caches);
    let identity = type_identity(store, snapshot, &enclosing_entry.entity_id, caches)?;
    for candidate in raw {
        if candidate.is_partial
            && type_identity(store, snapshot, &candidate.entity_id, caches)? == identity
            && (candidate.file_id == enclosing_entry.file_id
                || (!enclosing_entry.has_internal_linkage
                    && !candidate.has_internal_linkage
                    && same_project_for_partial(
                        &caller_project,
                        &project_for_file(snapshot, candidate.file_id, caches),
                    )))
        {
            ids.insert(candidate.entity_id.clone());
        }
    }
    Ok(ids)
}

fn is_type_candidate(hit: &NameIndexEntry) -> bool {
    hit.declares_type || hit.symbol_type == Some(SymbolType::Alias)
}

fn entry_by_id<'s>(
    snapshot: &'s ResolutionSnapshot,
    entity_id: &str,
) -> Option<&'s NameIndexEntry> {
    let record = snapshot.entity_record(entity_id)?;
    snapshot
        .lookup_candidates(&record.name)?
        .iter()
        .find(|entry| entry.entity_id == entity_id)
}

fn containing_entity(
    store: &IndexStore,
    entity_id: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<String>> {
    match caches.csharp.contains_parent.entry(entity_id.to_owned()) {
        Entry::Occupied(entry) => Ok(entry.get().clone()),
        Entry::Vacant(entry) => {
            let parent = store.containing_entity(entity_id)?;
            Ok(entry.insert(parent).clone())
        }
    }
}

fn project_for_file(
    snapshot: &ResolutionSnapshot,
    file_id: u32,
    caches: &mut RuleCaches,
) -> CSharpProject {
    let Some(path) = snapshot.file_path(file_id) else {
        return CSharpProject::None;
    };
    let directory = importing_dir(path);
    nearest_project(
        directory,
        caches.source_root.as_deref(),
        &mut caches.csharp.projects,
    )
}

fn nearest_project(
    directory: &str,
    root: Option<&Path>,
    cache: &mut HashMap<String, CSharpProject>,
) -> CSharpProject {
    let Some(root) = root else {
        return CSharpProject::None;
    };
    let mut current = directory;
    let mut visited = Vec::new();
    let found = loop {
        if let Some(found) = cache.get(current) {
            break found.clone();
        }
        visited.push(current.to_owned());
        if let Some(project) = directory_csproj(&root.join(current), current) {
            break project;
        }
        if current.is_empty() {
            break CSharpProject::None;
        }
        current = importing_dir(current);
    };
    for dir in visited {
        cache.insert(dir, found.clone());
    }
    found
}

fn directory_csproj(directory: &Path, rel_dir: &str) -> Option<CSharpProject> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return None;
    };
    let mut csproj_files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("csproj"))
            && path.is_file()
            && let Some(file_name) = path.file_name().and_then(|name| name.to_str())
        {
            csproj_files.push(file_name.to_owned());
        }
    }
    match csproj_files.len() {
        0 => None,
        1 => {
            let name = csproj_files.pop()?;
            let rel = projects::key(&Path::new(rel_dir).join(name));
            Some(CSharpProject::Single(rel))
        }
        _ => Some(CSharpProject::Ambiguous(rel_dir.to_owned())),
    }
}

/// Whether two different files may merge same-named `partial` declarations.
/// Multi-`.csproj` directories (`Ambiguous`) are kept conservatively separate.
fn same_project_for_partial(left: &CSharpProject, right: &CSharpProject) -> bool {
    match (left, right) {
        (CSharpProject::Single(a), CSharpProject::Single(b)) => a == b,
        (CSharpProject::None, CSharpProject::None) => true,
        _ => false,
    }
}

/// Whether a candidate belongs to the caller's own project for preferring
/// same-project types over sibling projects.
fn same_project_preference(caller: &CSharpProject, candidate: &CSharpProject) -> bool {
    caller == candidate
}

fn project_references<'a>(project: &str, caches: &'a mut RuleCaches) -> &'a BTreeSet<String> {
    caches
        .csharp
        .project_references
        .entry(project.to_owned())
        .or_insert_with(|| {
            caches
                .source_root
                .as_deref()
                .map_or_else(BTreeSet::new, |root| projects::references(root, project))
        })
}

fn project_is_visible(
    snapshot: &ResolutionSnapshot,
    caller_file: u32,
    candidate_file: u32,
    caches: &mut RuleCaches,
) -> bool {
    if caller_file == candidate_file {
        return true;
    }
    match (
        project_for_file(snapshot, caller_file, caches),
        project_for_file(snapshot, candidate_file, caches),
    ) {
        (CSharpProject::None, CSharpProject::None) => true,
        // Visibility runs from the project to its linked sources. A shared
        // file can be compiled by several projects, so do not pick a consumer
        // for the reverse lookup.
        (CSharpProject::Single(caller), CSharpProject::None) => {
            let (Some(from), Some(to)) = (
                snapshot.file_path(caller_file),
                snapshot.file_path(candidate_file),
            ) else {
                return false;
            };
            caches
                .csharp
                .linked_sources
                .get(&caller)
                .is_some_and(|items| items.matches(from, to))
        }
        (CSharpProject::Single(caller), CSharpProject::Single(candidate)) => {
            caller == candidate || project_references(&caller, caches).contains(&candidate)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::project_ownership_changed;

    #[test]
    fn csharp_project_identity_uses_index_path_separators() {
        let root = tempfile::tempdir().expect("project directory");
        std::fs::write(root.path().join("Lib.csproj"), "<Project />").expect("project");
        for directory in ["src/Lib", "src\\Lib"] {
            assert_eq!(
                super::directory_csproj(root.path(), directory),
                Some(super::CSharpProject::Single(
                    "src/Lib/Lib.csproj".to_owned()
                ))
            );
        }
    }

    #[test]
    fn csharp_layout_only_invalidates_changed_existing_owners() {
        let old = r#"{"app":"single:app/App.csproj","app/src":"single:app/App.csproj"}"#;
        let mut layout = serde_json::from_str(old).expect("old layout");
        assert!(!project_ownership_changed(old, &layout));
        layout.insert("app/new".into(), "single:app/App.csproj".into());
        layout.remove("app");
        assert!(!project_ownership_changed(old, &layout));
        layout.insert("app/src".into(), "single:app/src/Nested.csproj".into());
        assert!(project_ownership_changed(old, &layout));
    }
}

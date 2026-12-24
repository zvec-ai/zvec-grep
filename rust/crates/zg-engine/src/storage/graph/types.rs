use serde_json::Value;
use std::collections::BTreeMap;

use crate::domain::{EdgeProvenance, MemberAlias, PendingRef, SymbolType, Visibility};

/// Extensible evidence attached to edges and unresolved references.
pub(crate) type Metadata = BTreeMap<String, Value>;

pub(crate) use crate::domain::Direction;

/// A pending reference with its database identity and resolution evidence.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredPendingRef {
    pub id: i64,
    /// Matches zvec's `FileId`; the resolver retrieves file paths from zvec.
    pub file_id: u32,
    pub reference: PendingRef,
    /// Ambiguity candidates recorded by the resolver; cleared on invalidation
    /// because they describe the previous snapshot.
    pub candidates: Option<Vec<String>>,
    /// Language of the owning file (`rust`, `python`, ...), the resolver's
    /// cross-language gate.
    pub language: String,
    /// Last component of the referenced name, the name-index key.
    pub name_tail: String,
}

/// One workspace name-index hit for a symbol name.
// Each flag is one extracted fact a resolver rule reads on its own.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate extracted fact read by a different rule"
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NameIndexEntry {
    pub entity_id: String,
    pub file_id: u32,
    pub qualified_name: String,
    /// What the entity declares. Read through a qualified name's owner: a
    /// class scope holds members, while any other scope holds lexical
    /// bindings that shadow an import of the same name.
    pub symbol_type: Option<SymbolType>,
    pub is_exported: bool,
    pub arity: Option<u32>,
    /// Pure declaration without a body (C/C++ prototypes).
    pub is_declaration: bool,
    /// Java constructor signature, distinct from a method named after its class.
    /// Derived for the in-memory snapshot; no extra persisted field.
    pub is_constructor: bool,
    /// C# `partial` type declaration, distinct from unrelated same-named types
    /// in other files. Derived for the in-memory snapshot; no extra persisted
    /// field.
    pub is_partial: bool,
    pub is_csharp_struct: bool,
    /// C# generic type-parameter count (`class C` → `Some(0)`, `class C<T>` →
    /// `Some(1)`, `void Parse<T>()` → `Some(1)`). Derived for the in-memory
    /// snapshot; `None` for other languages.
    pub csharp_generic_arity: Option<u32>,
    /// Required parameter count and whether a trailing C# `params` accepts
    /// additional arguments. Absent for fixed-arity declarations.
    pub csharp_variable_arity: Option<(u32, bool)>,
    /// Minimum argument count when a Java method or constructor declares a
    /// trailing varargs (`spread_parameter`), accepting any count `>= min_arity`.
    /// Derived for the in-memory snapshot; `None` for fixed-arity declarations
    /// and other languages.
    pub java_varargs_min_arity: Option<u8>,
    /// Whether a Java declaration carries the `static` modifier. Derived for
    /// the in-memory snapshot; `false` for other languages and instance
    /// declarations.
    pub is_static: bool,
    /// Declared Java access modifier (`Public`, `Protected`, `Private`, or
    /// `Internal` for package-private). Derived for the in-memory snapshot;
    /// `None` for other languages or missing signatures.
    pub java_visibility: Option<Visibility>,
    /// The parameter list the declared signature states, whitespace and
    /// pointer/reference spacing normalized; `None` when the signature carries
    /// no parameter list. An equal count can describe a different C++ overload,
    /// so this is the evidence that pairs a declaration with its definition.
    pub parameters: Option<String>,
    /// The Java `package` the declaring file states, empty for the default
    /// package; `None` for other languages and for indexes written before the
    /// field existed. A Java name carries no package, so import binding reads
    /// the package from here rather than from the name.
    pub package: Option<String>,
    /// Whether the declaring C/C++ entity has internal linkage (unnamed
    /// namespace or file-scope `static`), so only its own translation unit can
    /// address it by name.
    pub has_internal_linkage: bool,
    /// Whether this entity introduces a type's name rather than carrying it
    /// over from the type it belongs to (`impl Target`, a Rust `impl` block).
    pub declares_type: bool,
    /// Name this entity is another spelling of, when its initializer is a bare
    /// name (`export const dispatch = send`). A call bound to this entity
    /// reaches the aliased one, so import binding follows the link instead of
    /// settling on the alias.
    pub alias_of: Option<String>,
    /// Properties this entity's object literal initializer binds
    /// (`{ run: right }`), a later property replacing an earlier one of its
    /// key. A member call on the entity reaches the value its key last named.
    pub object_members: Vec<MemberAlias>,
    /// Value a later property of the same key replaces this declaration with.
    pub overwritten_by: Option<String>,
}

/// Name-index record for one entity. Entities without a symbol name are
/// omitted; `name` shares the namespace with the pending-ref `name_tail`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EntityRecord {
    pub entity_id: String,
    pub name: String,
    pub qualified_name: String,
    pub is_exported: bool,
    pub arity: Option<u32>,
    pub is_declaration: bool,
}

/// One import statement of a file as the resolver sees it: the extracted
/// module specifier plus the statement text, which carries the `as` alias
/// bindings the specifier alone loses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImportReference {
    /// Module specifier from extraction (`./left`, `declare`, `left::work`).
    pub specifier: String,
    /// Import statement text as written in the source.
    pub raw_text: Option<String>,
}

/// A variable/parameter type binding declared by one entity
/// (`var x = new X()` binds `x` to `X` inside its function).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeclaredBinding {
    /// The bound name as the source spells it (the call's receiver).
    pub name: String,
    /// Declared receiver type (`X`).
    pub bound_type: String,
    /// One-based line of the declaring site; rebindings of the same name
    /// shadow earlier ones at later lines.
    pub line: u32,
    /// One-based last line the binding holds for, when a statement scopes it
    /// (`for (Widget w : ws)`). `None` keeps it until the body ends.
    pub until: Option<u32>,
    /// One-based column of the declaring site, so a declaration and a call on
    /// the same line are still ordered by position.
    pub column: u32,
    /// One-based `(line, column)` just past the block that scopes the binding,
    /// exclusive. `None` keeps it to the end of the owner.
    pub scope_end: Option<(usize, usize)>,
}

/// Page over pending references. Restart pagination after file mutations.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PendingRefPage {
    pub refs: Vec<StoredPendingRef>,
    pub next_cursor: Option<i64>,
}

/// A resolver's proposed edge. The caller must validate the target in zvec and
/// serialize the entire read, resolution and writeback cycle with workspace writes/deletions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Resolution {
    /// ID of the pending row in `edges`.
    pub ref_id: i64,
    pub target_id: String,
    /// Must be a cross-file provenance; `FileLocal` is rejected.
    pub provenance: EdgeProvenance,
}

/// Applied proposals and missing/already resolved references in an atomic batch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ResolutionStats {
    pub resolved: usize,
    pub stale: usize,
}

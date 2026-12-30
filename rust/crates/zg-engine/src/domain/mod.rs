//! Shared domain types for source content, indexing, and search.
//!
//! Re-exports source and extraction types from [`zg_code::domain`].
//! The full engine owns index identities, file state and bound graph records.

mod entity;
mod file;
mod graph;
mod index;
pub(crate) mod model;
pub(crate) mod resolution;
mod workspace;

// Content.
pub use zg_code::domain::Content;
pub use zg_code::domain::ContentKind;
pub use zg_code::domain::ImageContent;

// Indexed entities.
pub(crate) use entity::{
    Entity, EntityFragment, EntityId, FragmentId, ImageSummary, IndexedEntity, content_has_value,
};

// Glob rules.
pub use zg_code::domain::{GlobRule, validate_globs};

// Indexes.
pub(crate) use index::ContentIndex;
pub(crate) use index::IndexDescriptor;
pub(crate) use index::IndexLayout;
pub(crate) use index::IndexState;
pub use index::{CollectionKind, ImageIndexing};
pub use index::{FtsConfig, FtsConfigUpdate};

// Metadata.
pub use zg_code::domain::CodeMetadata;
pub use zg_code::domain::EntityMetadata;
pub(crate) use zg_code::domain::IndexField;
pub use zg_code::domain::Language;
pub use zg_code::domain::MarkdownMetadata;
pub use zg_code::domain::MemberAlias;
pub use zg_code::domain::SymbolType;
// Visibility has no consumers yet.
#[allow(unused_imports)]
pub use zg_code::domain::Visibility;

// Graph records and shared extraction vocabulary.
pub(crate) use graph::{FileEdge, FileGraphNode, FileGraphResult, PendingRef, PendingRefStatus};
pub use zg_code::domain::Direction;
pub(crate) use zg_code::domain::EdgeProvenance;
pub use zg_code::domain::GraphEdgeKind;
pub(crate) use zg_code::domain::PreprocessorDirective;
pub(crate) use zg_code::domain::PreprocessorKind;

// Models.
pub(crate) use model::EmbeddingMetric;
pub(crate) use model::EmbeddingModelInfo;

// Sources.
pub(crate) use file::{
    DirectoryId, DirectoryRecord, FileId, FileIndexStatus, FileRecord, FileSnapshot,
};
pub(crate) use zg_code::domain::ByteRange;
pub use zg_code::domain::FileCategory;
pub use zg_code::domain::FileFormat;
pub use zg_code::domain::PdfRect;
pub(crate) use zg_code::domain::Range;
pub(crate) use zg_code::domain::SourcePath;
pub(crate) use zg_code::domain::TextRange;
pub(crate) use zg_code::domain::{PdfBlock, PdfRange, PdfSourceMap, PdfSourcePart};
// Consumed by the cross-file reference resolver.
#[cfg(test)]
pub(crate) use zg_code::domain::PdfPageLocation;
pub(crate) use zg_code::domain::{formats_for_path, reference_compatible_with};

// Workspaces.
pub use workspace::ScanRules;
pub(crate) use workspace::SourceRoot;
pub(crate) use workspace::Workspace;
pub(crate) use workspace::WorkspaceLayout;

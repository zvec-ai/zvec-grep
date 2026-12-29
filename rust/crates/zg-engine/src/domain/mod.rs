//! Shared domain types for source content, indexing, and search.
//!
//! Content, entity, glob, graph, metadata and source types live in
//! [`zg_code::domain`]; this module re-exports them and adds the index, model,
//! resolution and workspace types owned by the full engine.

mod index;
pub(crate) mod model;
pub(crate) mod resolution;
mod workspace;

// Content.
pub use zg_code::domain::Content;
pub use zg_code::domain::ContentKind;
pub use zg_code::domain::ImageContent;
pub(crate) use zg_code::domain::ImageSummary;

// Entities.
pub(crate) use zg_code::domain::Entity;
/// Standalone images resolve through the file record. Only embedding inputs carry bytes.
pub(crate) type IndexedEntity = Entity<ImageSummary>;
pub(crate) use zg_code::domain::EntityFragment;
pub(crate) use zg_code::domain::EntityId;
pub(crate) use zg_code::domain::FragmentId;
pub(crate) use zg_code::domain::content_has_value;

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

// Shared graph contracts for extraction and persistence.
pub use zg_code::domain::Direction;
pub(crate) use zg_code::domain::EdgeProvenance;
pub(crate) use zg_code::domain::FileEdge;
pub(crate) use zg_code::domain::FileGraphNode;
pub(crate) use zg_code::domain::FileGraphResult;
pub use zg_code::domain::GraphEdgeKind;
pub(crate) use zg_code::domain::PendingRef;
pub(crate) use zg_code::domain::PendingRefStatus;
pub(crate) use zg_code::domain::PreprocessorDirective;
pub(crate) use zg_code::domain::PreprocessorKind;

// Models.
pub(crate) use model::EmbeddingMetric;
pub(crate) use model::EmbeddingModelInfo;

// Sources.
pub(crate) use zg_code::domain::ByteRange;
pub(crate) use zg_code::domain::DirectoryId;
pub(crate) use zg_code::domain::DirectoryRecord;
pub use zg_code::domain::FileCategory;
pub use zg_code::domain::FileFormat;
pub(crate) use zg_code::domain::FileId;
pub(crate) use zg_code::domain::FileIndexStatus;
pub(crate) use zg_code::domain::FileRecord;
pub(crate) use zg_code::domain::FileSnapshot;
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

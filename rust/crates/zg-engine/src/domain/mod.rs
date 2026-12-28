//! Shared domain types for source content, indexing, and search.
//!
//! Content, entity, glob, graph, metadata, model, index and source types live
//! in [`zg_code::domain`]; workspace metadata lives in
//! [`zg_store::workspace::domain`]. This module re-exports them for the
//! full engine.

pub(crate) mod model;
#[cfg(test)]
pub(crate) use zg_code::domain::resolution;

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

// Glob rules.
pub use zg_code::domain::GlobRule;

// Indexes.
pub use zg_code::domain::{CollectionKind, FtsConfig, FtsConfigUpdate, ImageIndexing};
pub(crate) use zg_code::domain::{IndexDescriptor, IndexState};
// IndexLayout moved with the store; kept for tests.
#[allow(unused_imports)]
pub(crate) use zg_code::domain::{ContentIndex, IndexLayout};

// Metadata.
pub use zg_code::domain::CodeMetadata;
pub use zg_code::domain::EntityMetadata;
// IndexField moved with the storage collections; kept for tests.
#[allow(unused_imports)]
pub(crate) use zg_code::domain::IndexField;
pub use zg_code::domain::Language;
pub use zg_code::domain::MarkdownMetadata;
// MemberAlias moved with resolution; kept for tests.
#[allow(unused_imports)]
pub use zg_code::domain::MemberAlias;
pub use zg_code::domain::SymbolType;
// Visibility has no consumers yet.
#[allow(unused_imports)]
pub use zg_code::domain::Visibility;

// Direction moved with the relationship pipeline; kept for tests.
#[allow(unused_imports)]
pub use zg_code::domain::Direction;
// Graph contracts moved with graph assembly into zg-store; kept for tests.
#[allow(unused_imports)]
pub(crate) use zg_code::domain::EdgeProvenance;
#[allow(unused_imports)]
pub(crate) use zg_code::domain::FileEdge;
#[allow(unused_imports)]
pub(crate) use zg_code::domain::FileGraphNode;
pub(crate) use zg_code::domain::FileGraphResult;
#[allow(unused_imports)]
pub use zg_code::domain::GraphEdgeKind;
#[allow(unused_imports)]
pub(crate) use zg_code::domain::PendingRef;
#[allow(unused_imports)]
pub(crate) use zg_code::domain::PendingRefStatus;

// Models.
pub(crate) use zg_code::domain::model::{EmbeddingMetric, EmbeddingModelInfo};

// Sources.
pub(crate) use zg_code::domain::ByteRange;
// Directory records moved with the storage collections; kept for tests.
#[allow(unused_imports)]
pub(crate) use zg_code::domain::DirectoryId;
#[allow(unused_imports)]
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
#[allow(unused_imports)]
pub(crate) use zg_code::domain::{PdfBlock, PdfRange, PdfSourceMap, PdfSourcePart};
// Consumed by the cross-file reference resolver.
pub(crate) use zg_code::domain::formats_for_path;
pub(crate) use zg_code::domain::is_text_document;

// Workspaces.
pub use zg_store::workspace::domain::ScanRules;
pub(crate) use zg_store::workspace::domain::{Workspace, WorkspaceLayout};

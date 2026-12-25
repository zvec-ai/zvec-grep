//! Shared domain types for source content, indexing, and search.

mod content;
mod entity;
mod glob;
mod graph;
mod index;
mod metadata;
pub(crate) mod model;
pub(crate) mod resolution;
mod source;
mod workspace;

// Content.
pub use content::Content;
pub use content::ContentKind;
pub use content::ImageContent;
pub(crate) use content::ImageSummary;

// Entities.
pub(crate) use entity::Entity;
/// Standalone images resolve through the file record. Only embedding inputs carry bytes.
pub(crate) type IndexedEntity = Entity<ImageSummary>;
pub(crate) use entity::EntityFragment;
pub(crate) use entity::EntityId;
pub(crate) use entity::EntitySourceMap;
pub(crate) use entity::FragmentId;
pub(crate) use entity::content_has_value;

// Glob rules.
pub use glob::GlobRule;

// Indexes.
pub(crate) use index::ContentIndex;
pub(crate) use index::IndexDescriptor;
pub(crate) use index::IndexLayout;
pub(crate) use index::IndexState;
pub use index::{CollectionKind, ImageIndexing};
pub use index::{FtsConfig, FtsConfigUpdate};

// Metadata.
pub use metadata::CodeMetadata;
pub use metadata::EntityMetadata;
pub(crate) use metadata::IndexField;
pub use metadata::Language;
pub use metadata::MarkdownMetadata;
pub use metadata::MemberAlias;
pub use metadata::SymbolType;
// Visibility has no consumers yet.
#[allow(unused_imports)]
pub use metadata::Visibility;
pub use metadata::{
    WordAttachedMedia, WordEntityHyperlink, WordLocationPart, WordMetadata, WordNoteCitation,
    WordTableCellMeta, WordTableMeta, WordUnitKind,
};

// Shared graph contracts for extraction and persistence.
pub use graph::Direction;
pub(crate) use graph::EdgeProvenance;
pub(crate) use graph::FileEdge;
pub(crate) use graph::FileGraphNode;
pub(crate) use graph::FileGraphResult;
pub use graph::GraphEdgeKind;
pub(crate) use graph::PendingRef;
pub(crate) use graph::PendingRefStatus;
pub(crate) use graph::PreprocessorDirective;
pub(crate) use graph::PreprocessorKind;

// Models.
pub(crate) use model::EmbeddingMetric;
pub(crate) use model::EmbeddingModelInfo;

// Sources.
pub(crate) use source::ByteRange;
pub(crate) use source::DEFAULT_WORD_MAX_FILE_SIZE_BYTES;
pub(crate) use source::DirectoryId;
pub(crate) use source::DirectoryRecord;
pub use source::FileCategory;
pub use source::FileFormat;
pub(crate) use source::FileId;
pub(crate) use source::FileIndexStatus;
pub(crate) use source::FileRecord;
pub(crate) use source::FileSnapshot;
pub use source::PdfRect;
pub(crate) use source::Range;
pub(crate) use source::SourcePath;
pub(crate) use source::TextRange;
pub use source::{
    FileDerivedStatus, LocalPageLocation, MediaEntityRef, MediaKind, MediaLocation,
    MediaOccurrence, MediaProjectionStatus, MediaRenderStatus, PageLocateAggregate,
    WordDocumentPaginationStatus, WordFieldOrigin, WordLocateOutcome, WordPageCompleteness,
    WordPageLocatorMethod, WordPageUnavailableReason,
};
pub(crate) use source::{PdfBlock, PdfRange, PdfSourceMap, PdfSourcePart};
pub(crate) use source::{
    WordRange, WordSourceMap, WordSourcePart, is_office_temp_lock_name,
    is_phase1_supported_docx_path, is_supported_word_source, requires_extracted_search_path,
};
// Consumed by the cross-file reference resolver.
pub(crate) use source::{formats_for_path, reference_compatible_with};

// Workspaces.
pub use workspace::ScanRules;
pub(crate) use workspace::SourceRoot;
pub(crate) use workspace::Workspace;
pub(crate) use workspace::WorkspaceLayout;

#[cfg(test)]
pub(crate) use source::PdfPageLocation;

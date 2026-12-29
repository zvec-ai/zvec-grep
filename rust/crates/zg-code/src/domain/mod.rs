//! Shared domain types for source content, indexing, and search.

mod content;
mod entity;
mod glob;
mod graph;
mod metadata;
mod source;

// Content.
pub use content::Content;
pub use content::ContentKind;
pub use content::ImageContent;
pub use content::ImageSummary;

// Entities.
pub use entity::Entity;
/// Standalone images resolve through the file record. Only embedding inputs carry bytes.
pub type IndexedEntity = Entity<ImageSummary>;
pub use entity::EntityFragment;
pub use entity::EntityId;
pub use entity::FragmentId;
pub use entity::content_has_value;

// Glob rules.
pub use glob::{GlobRule, validate_globs};

// Metadata.
pub use metadata::CodeMetadata;
pub use metadata::EntityMetadata;
pub use metadata::IndexField;
pub use metadata::Language;
pub use metadata::MarkdownMetadata;
pub use metadata::MemberAlias;
pub use metadata::SymbolType;
// Visibility has no consumers yet.
#[allow(unused_imports)]
pub use metadata::Visibility;

// Shared graph contracts for extraction and persistence.
pub use graph::Direction;
pub use graph::EdgeProvenance;
pub use graph::FileEdge;
pub use graph::FileGraphNode;
pub use graph::FileGraphResult;
pub use graph::GraphEdgeKind;
pub use graph::PendingRef;
pub use graph::PendingRefStatus;
pub use graph::PreprocessorDirective;
pub use graph::PreprocessorKind;

// Sources.
pub use source::ByteRange;
pub use source::DirectoryId;
pub use source::DirectoryRecord;
pub use source::FileCategory;
pub use source::FileFormat;
pub use source::FileId;
pub use source::FileIndexStatus;
pub use source::FileRecord;
pub use source::FileSnapshot;
pub use source::PdfRect;
pub use source::Range;
pub use source::SourcePath;
pub use source::TextRange;
pub use source::{PdfBlock, PdfPageLocation, PdfRange, PdfSourceMap, PdfSourcePart};
// Consumed by the cross-file reference resolver.
pub use source::{formats_for_path, reference_compatible_with};

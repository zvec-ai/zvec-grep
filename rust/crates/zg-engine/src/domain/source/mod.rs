//! Source files, directories, formats, and relative ranges.

mod capability;
mod directory;
mod file;
mod format;
mod media;
mod path;
mod pdf;
mod range;
mod word;

pub(crate) use capability::{
    DEFAULT_WORD_MAX_FILE_SIZE_BYTES, is_office_temp_lock_name, is_phase1_supported_docx_path,
    is_supported_word_source, requires_extracted_search_path,
};
pub(crate) use directory::DirectoryId;
pub(crate) use directory::DirectoryRecord;
pub(crate) use file::FileId;
pub(crate) use file::FileIndexStatus;
pub(crate) use file::FileRecord;
pub(crate) use file::FileSnapshot;
pub use format::FileCategory;
pub use format::FileFormat;
pub(crate) use format::formats_for_path;
pub(crate) use format::reference_compatible_with;
pub use media::{
    FileDerivedStatus, MediaEntityRef, MediaKind, MediaLocation, MediaOccurrence,
    MediaProjectionStatus, MediaRenderStatus,
};
pub(crate) use path::SourcePath;
pub use pdf::PdfRect;
pub(crate) use pdf::{PdfBlock, PdfRange, PdfSourceMap, PdfSourcePart};
pub(crate) use range::ByteRange;
pub(crate) use range::Range;
pub(crate) use range::TextRange;
pub use word::{
    LocalPageLocation, PageLocateAggregate, WordDocumentPaginationStatus, WordFieldOrigin,
    WordLocateOutcome, WordMediaKind, WordPageCompleteness, WordPageLocatorMethod,
    WordPageUnavailableReason,
};
pub(crate) use word::{WordRange, WordSourceMap, WordSourcePart};

#[cfg(test)]
pub(crate) use pdf::PdfPageLocation;

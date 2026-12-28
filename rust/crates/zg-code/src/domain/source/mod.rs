//! Source files, directories, formats, and relative ranges.

mod directory;
mod file;
mod format;
mod path;
mod pdf;
mod range;

pub use directory::DirectoryId;
pub use directory::DirectoryRecord;
pub use file::FileId;
pub use file::FileIndexStatus;
pub use file::FileRecord;
pub use file::FileSnapshot;
pub use format::FileCategory;
pub use format::FileFormat;
pub use format::formats_for_path;
pub use format::is_text_document;
pub use format::reference_compatible_with;
pub use path::SourcePath;
pub use pdf::PdfRect;
pub use pdf::{PdfBlock, PdfPageLocation, PdfRange, PdfSourceMap, PdfSourcePart};
pub use range::ByteRange;
pub use range::Range;
pub use range::TextRange;

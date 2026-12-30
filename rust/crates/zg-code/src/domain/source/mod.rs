//! Source files, directories, formats, and relative ranges.

mod format;
mod path;
mod pdf;
mod range;

pub use format::FileCategory;
pub use format::FileFormat;
pub use format::formats_for_path;
pub use format::reference_compatible_with;
pub use path::SourcePath;
pub use pdf::PdfRect;
pub use pdf::{PdfBlock, PdfPageLocation, PdfRange, PdfSourceMap, PdfSourcePart};
pub use range::ByteRange;
pub use range::Range;
pub use range::TextRange;

//! Unified source admission capability table (`SourceCapability`).
//!
//! Ensures scanner, watcher, extractor, `--rg`, and index format filters share a
//! single definition of Phase-1 Word (`.docx`) support and Office temp-file exclusion.

use std::ffi::OsStr;
use std::path::Path;

use super::FileFormat;

/// Exact Phase-1 `.docx` extension spellings shared with [`FileFormat::Word`] in the format
/// catalog and `pipelines::indexed_search::format_filter`.
///
/// Keeping admission and format-filter compilation on the same extension list guarantees
/// that every indexed `.docx` is also matched by `-t word` / `includedFormats: ["word"]`.
pub(crate) const PHASE1_DOCX_EXTENSIONS: &[&str] = &["docx", "DOCX", "Docx"];

/// Default maximum raw file size for Word `.docx` files (64 MiB override per v2.2 §2.2).
pub(crate) const DEFAULT_WORD_MAX_FILE_SIZE_BYTES: u64 = 64 * 1024 * 1024;

/// Returns `true` if `file_name` is a Microsoft Office temporary owner/lock file
/// (e.g. `~$report.docx`, `~$budget.xlsx`, `~$deck.pptx`).
#[must_use]
pub(crate) fn is_office_temp_lock_name(file_name: &OsStr) -> bool {
    let bytes = file_name.as_encoded_bytes();
    if !bytes.starts_with(b"~$") {
        return false;
    }
    Path::new(file_name)
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "docx" | "doc" | "docm" | "dotx" | "dotm" | "dot" | "pptx" | "ppt" | "xlsx" | "xls"
            )
        })
}

/// Returns `true` if `path` has a Phase-1 `.docx` extension (matching [`PHASE1_DOCX_EXTENSIONS`])
/// and is NOT an Office temporary lock file (`~$*.docx`).
#[must_use]
pub(crate) fn is_phase1_supported_docx_path(path: &Path) -> bool {
    let Some(file_name) = path.file_name() else {
        return false;
    };
    if is_office_temp_lock_name(file_name) {
        return false;
    }
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| PHASE1_DOCX_EXTENSIONS.contains(&ext))
}

/// Returns `true` if `path` + `formats` represents a supported Word document for Phase-1
/// extraction, indexing, and `--rg` search.
#[must_use]
pub(crate) fn is_supported_word_source(path: &Path, formats: &[FileFormat]) -> bool {
    formats.contains(&FileFormat::Word) && is_phase1_supported_docx_path(path)
}

/// Returns `true` if `path` + `formats` requires extracted search rather than raw byte grep
/// (currently PDF and Phase-1 Word `.docx`).
#[must_use]
pub(crate) fn requires_extracted_search_path(path: &Path, formats: &[FileFormat]) -> bool {
    formats.contains(&FileFormat::Pdf) || is_supported_word_source(path, formats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase1_docx_admission_matches_catalog_and_rejects_locks_and_legacy() {
        for ext in PHASE1_DOCX_EXTENSIONS {
            assert!(
                FileFormat::Word.extensions().contains(ext),
                "catalog must include {ext}"
            );
            let sample = format!("report.{ext}");
            assert!(is_phase1_supported_docx_path(Path::new(&sample)), "{sample}");
            let formats = FileFormat::from_file_name(OsStr::new(&sample));
            assert!(formats.contains(&FileFormat::Word), "{sample} -> {formats:?}");
            assert!(is_supported_word_source(Path::new(&sample), &formats));
        }
        for rejected in [
            "~$report.docx",
            "dir/~$REPORT.DOCX",
            "legacy.doc",
            "macro.docm",
            "template.dotx",
            "template.dotm",
            "old.dot",
            ".docx",
            "mixed.dOcX",
        ] {
            assert!(
                !is_phase1_supported_docx_path(Path::new(rejected)),
                "{rejected}"
            );
        }
    }
}

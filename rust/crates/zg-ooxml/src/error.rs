//! Error types for bounded OPC/OOXML and Word (`.docx`) extraction.

use thiserror::Error;

/// Structured errors returned by `zg-ooxml` container, XML, and DOCX readers.
#[derive(Debug, Error)]
pub enum OoxmlError {
    /// Input is an OLE2/CFB container holding `EncryptionInfo` and `EncryptedPackage`.
    #[error("encrypted OOXML document (password-protected)")]
    EncryptedOoxml,

    /// Input is a legacy OLE2/CFB compound document (e.g. `.doc`, `.xls`, `.ppt`), not OOXML.
    #[error("legacy OLE2/CFB compound document is not supported as OOXML")]
    LegacyCfb,

    /// Input archive is not a valid ZIP container or failed integrity validation.
    #[error("invalid ZIP archive: {0}")]
    InvalidZip(String),

    /// A ZIP entry path or OPC relationship URI attempted directory traversal or invalid naming.
    #[error("unsafe path in OOXML package ({context}): {path}")]
    UnsafePath { context: &'static str, path: String },

    /// A configured resource budget was exceeded.
    #[error("resource budget exceeded ({kind}): limit {limit}, observed {observed}")]
    BudgetExceeded {
        kind: &'static str,
        limit: u64,
        observed: u64,
    },

    /// Package is valid ZIP/OPC but does not contain a supported `WordprocessingML` main document.
    #[error("unsupported or mismatched OOXML content type: {0}")]
    UnsupportedContentType(String),

    /// Required OPC part is missing from the archive.
    #[error("missing required OOXML part: {0}")]
    MissingPart(String),

    /// Character encoding declaration or byte sequence is invalid or inconsistent.
    #[error("XML encoding error in '{part}': {detail}")]
    EncodingError { part: String, detail: String },

    /// Malformed XML, forbidden construct (e.g. DOCTYPE, illegal control char), or unsupported `MustUnderstand`.
    #[error("XML error in '{part}': {detail}")]
    XmlError { part: String, detail: String },

    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience result alias for `zg-ooxml`.
pub type Result<T> = std::result::Result<T, OoxmlError>;

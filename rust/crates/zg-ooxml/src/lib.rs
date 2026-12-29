//! `zg-ooxml`: Bounded read-only OPC/OOXML container, Word (`.docx`) IR extractor,
//! image normalization, and offline OMML formula PNG renderer for `zvec-grep`.
//!
//! Designed as an isolated workspace crate enforcing `#![forbid(unsafe_code)]`,
//! strict resource budgets, and retrieval-only semantics (zero visual-formatting bloat).

#![forbid(unsafe_code)]
#![allow(clippy::missing_errors_doc)]

pub mod docx;
pub mod encoding;
pub mod error;
pub mod formula;
pub mod limits;
pub mod media;
pub mod opc;
pub mod xml;

pub use docx::{
    CoreProperties, DocxParseOutput, MediaPlacement, WordBlock, WordDocument, WordFormulaBlock,
    WordHyperlink, WordMediaAnchor, WordNote, WordNoteRef, WordParagraph, parse_docx,
};
pub use error::{OoxmlError, Result};
pub use formula::{
    FORMULA_RENDERER_VERSION, FormulaRenderFailure, FormulaRendererPort, LatexRustFormulaRenderer,
    RenderedFormulaPng,
};
pub use limits::OoxmlLimits;
pub use media::{
    ImageSkipReason, NormalizedImage, normalize_embedded_image,
    normalize_embedded_image_with_options, render_preview_image,
};
pub use opc::{
    DocxMediaPreflight, OpcPackage, docx_may_contain_media, preflight_docx_media,
    preflight_docx_media_bytes, preflight_docx_media_with_limits, preflight_ooxml_limits,
};

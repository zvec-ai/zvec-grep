//! Offline OMML display-formula PNG rendering port (`FormulaRendererPort`).
//!
//! Implements v2.2 §5.5:
//! - Bundles an offline, deterministic pure-Rust renderer (`latex-rust` 2.1 + embedded STIX Two Math + `tiny-skia`).
//! - Uses exact rational TeX layout metrics for three-platform determinism.
//! - Rejects formulas flagged with unsupported OMML constructs, missing glyphs, or blank outputs
//!   (never emits garbled/missing-denominator fake formula PNGs; degrades locally per v2.2 §5.4).

use std::sync::OnceLock;

use latex_rust::{Color, Dim, MathFont, PngBackground, PngOptions, latex_to_png};

use crate::docx::WordFormulaBlock;
use crate::media::sha256_hex;

/// Version string stamped into `MediaOccurrence` and file-level derivation fingerprints.
pub const FORMULA_RENDERER_VERSION: &str = "latex-rust-2.1.1-stix2-v2";

/// Complexity and output bounds for deterministic offline formula rendering (D06).
pub const MAX_FORMULA_LATEX_BYTES: usize = 8_192;
pub const MAX_FORMULA_EQUATIONS: usize = 64;
pub const MAX_FORMULA_IMAGE_DIM: u32 = 8_192;

/// Rendered formula PNG artifact ready for content-addressed blob persistence.
#[derive(Debug, Clone)]
pub struct RenderedFormulaPng {
    pub blob_sha256: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub renderer_version: &'static str,
}

/// Reason a display formula could not be reliably rendered to PNG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormulaRenderFailure {
    UnsupportedOmmlConstruct(String),
    EmptyEquation,
    ComplexityExceeded(String),
    MissingGlyph(char),
    BlankOutput,
    RenderError(String),
    ExceedsMaxBytes { byte_len: usize, limit: usize },
}

/// Abstract port for offline OMML-to-PNG formula rendering (shared across DOCX / PPTX / XLSX).
pub trait FormulaRendererPort: Send + Sync {
    /// Stable renderer version for file-level derivation fingerprints.
    fn version(&self) -> &'static str;

    /// Render a display [`WordFormulaBlock`] into a validated PNG bounded by `max_bytes`.
    fn render_formula(
        &self,
        formula: &WordFormulaBlock,
        max_bytes: usize,
    ) -> std::result::Result<RenderedFormulaPng, FormulaRenderFailure>;
}

/// Default pure-Rust offline formula renderer backed by `latex-rust` + embedded STIX Two Math.
#[derive(Debug, Clone, Copy)]
pub struct LatexRustFormulaRenderer {
    /// Em size in typographic points (default 18 pt).
    pub font_size_pt: i64,
    /// Raster DPI (default 192 DPI for crisp multimodal embedding and human reading).
    pub dpi: i64,
}

impl Default for LatexRustFormulaRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl LatexRustFormulaRenderer {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            font_size_pt: 18,
            dpi: 192,
        }
    }
}

fn cached_math_font() -> std::result::Result<&'static MathFont, FormulaRenderFailure> {
    static FONT: OnceLock<std::result::Result<MathFont, String>> = OnceLock::new();
    let res = FONT.get_or_init(|| MathFont::stix_two_math().map_err(|e| format!("{e:?}")));
    match res {
        Ok(font) => Ok(font),
        Err(msg) => Err(FormulaRenderFailure::RenderError(format!(
            "failed to initialize embedded STIX Two Math font: {msg}"
        ))),
    }
}

impl FormulaRendererPort for LatexRustFormulaRenderer {
    fn version(&self) -> &'static str {
        FORMULA_RENDERER_VERSION
    }

    fn render_formula(
        &self,
        formula: &WordFormulaBlock,
        max_bytes: usize,
    ) -> std::result::Result<RenderedFormulaPng, FormulaRenderFailure> {
        // Quality gate per v2.2 §5.5: refuse to render incomplete/unsupported OMML structures.
        if formula.has_unsupported_construct {
            return Err(FormulaRenderFailure::UnsupportedOmmlConstruct(
                formula
                    .unsupported_reason
                    .clone()
                    .unwrap_or_else(|| "unsupported OMML construct".to_owned()),
            ));
        }
        if formula.latex_equations.is_empty() {
            return Err(FormulaRenderFailure::EmptyEquation);
        }
        if formula.latex_equations.len() > MAX_FORMULA_EQUATIONS {
            return Err(FormulaRenderFailure::ComplexityExceeded(format!(
                "equation count {} exceeds limit {MAX_FORMULA_EQUATIONS}",
                formula.latex_equations.len()
            )));
        }

        // Combine multi-equation `oMathPara` cleanly via aligned block if > 1 equation.
        let combined_latex = if formula.latex_equations.len() == 1 {
            formula.latex_equations[0].clone()
        } else {
            format!(
                "\\begin{{aligned}}{}\\end{{aligned}}",
                formula.latex_equations.join(" \\\\ ")
            )
        };
        if combined_latex.len() > MAX_FORMULA_LATEX_BYTES {
            return Err(FormulaRenderFailure::ComplexityExceeded(format!(
                "LaTeX length {} exceeds limit {MAX_FORMULA_LATEX_BYTES}",
                combined_latex.len()
            )));
        }

        render_latex_to_png(&combined_latex, self.font_size_pt, self.dpi, max_bytes)
    }
}

fn render_latex_to_png(
    latex: &str,
    font_size_pt: i64,
    dpi: i64,
    max_bytes: usize,
) -> std::result::Result<RenderedFormulaPng, FormulaRenderFailure> {
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return Err(FormulaRenderFailure::EmptyEquation);
    }

    let font = cached_math_font()?;
    verify_latex_glyph_coverage(trimmed, font)?;
    let opts = PngOptions {
        font_size_pt: Dim::from_i64(font_size_pt),
        dpi: Dim::from_i64(dpi),
        color: Color::rgb(0, 0, 0),
        background: PngBackground::White,
        display: true,
    };

    let png_bytes = latex_to_png(trimmed, font, &opts)
        .map_err(|err| FormulaRenderFailure::RenderError(format!("{err:?}")))?;

    if !png_bytes.starts_with(b"\x89PNG") {
        return Err(FormulaRenderFailure::RenderError(
            "renderer did not emit valid PNG header".to_owned(),
        ));
    }
    if png_bytes.len() > max_bytes {
        return Err(FormulaRenderFailure::ExceedsMaxBytes {
            byte_len: png_bytes.len(),
            limit: max_bytes,
        });
    }

    let decoded =
        image::ImageReader::with_format(std::io::Cursor::new(&png_bytes), image::ImageFormat::Png)
            .decode()
            .map_err(|err| {
                FormulaRenderFailure::RenderError(format!("invalid PNG output: {err}"))
            })?;
    let (width, height) = (decoded.width(), decoded.height());

    if width == 0 || height == 0 {
        return Err(FormulaRenderFailure::RenderError(
            "rendered PNG has zero dimensions".to_owned(),
        ));
    }
    if width > MAX_FORMULA_IMAGE_DIM || height > MAX_FORMULA_IMAGE_DIM {
        return Err(FormulaRenderFailure::ComplexityExceeded(format!(
            "rendered PNG dimensions {width}x{height} exceed {MAX_FORMULA_IMAGE_DIM}"
        )));
    }
    // Reject blank / all-white outputs (D06 quality gate).
    let rgb = decoded.to_rgb8();
    let has_ink = rgb.pixels().any(|p| p[0] < 248 || p[1] < 248 || p[2] < 248);
    if !has_ink {
        return Err(FormulaRenderFailure::BlankOutput);
    }

    Ok(RenderedFormulaPng {
        blob_sha256: sha256_hex(&png_bytes),
        mime: "image/png".to_owned(),
        width,
        height,
        bytes: png_bytes,
        renderer_version: FORMULA_RENDERER_VERSION,
    })
}

/// Verify that literal characters in `latex` (outside `\command` control sequences and TeX syntax)
/// actually exist in the embedded STIX Two Math font so missing glyphs (e.g. CJK prose inside an
/// equation) trigger local degradation rather than tofu/blank PNGs (D06).
fn verify_latex_glyph_coverage(
    latex: &str,
    font: &MathFont,
) -> std::result::Result<(), FormulaRenderFailure> {
    let mut chars = latex.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            // Skip TeX control sequence (`\alpha`, `\{`, `\\`, etc.).
            if let Some(&next) = chars.peek() {
                if next.is_ascii_alphabetic() {
                    while chars.peek().is_some_and(char::is_ascii_alphabetic) {
                        let _ = chars.next();
                    }
                } else {
                    let _ = chars.next();
                }
            }
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '{' | '}' | '^' | '_' | '&' | '[' | ']') {
            continue;
        }
        if font.glyph(ch).is_err() {
            return Err(FormulaRenderFailure::MissingGlyph(ch));
        }
    }
    Ok(())
}

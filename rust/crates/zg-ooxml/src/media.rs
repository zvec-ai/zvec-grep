//! Pure-Rust embedded image validation, format normalization, and bounded downscaling.
//!
//! Enforces v2.2 §5.1 image normalization policy:
//! - `PNG`, `JPEG`, `WebP`: validated; kept or downscaled to PNG/JPEG when exceeding `max_image_bytes`.
//! - `GIF` (first frame), `BMP`, `TIFF`: decoded via `image` and transcoded to `PNG`.
//! - `EMF`, `WMF`, `SVG` without raster fallback: explicitly skipped with local diagnostic (never fatal).
//! - Decorative spacer filter: skips obvious 1–4px spacer/divider images without dropping small icons.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader};
use sha2::{Digest, Sha256};

/// Maximum decoded pixel budget per image to guard against decompression bombs (64 megapixels).
pub const MAX_DECODED_PIXELS: u64 = 64_000_000;

/// Minimum dimension below which an image is treated as a 1–4px decorative spacer.
pub const MIN_MEANINGFUL_DIM: u32 = 4;

/// Normalized raster media payload ready for content-addressed blob persistence.
#[derive(Debug, Clone)]
pub struct NormalizedImage {
    /// Content-addressed lowercase hex SHA-256 of `bytes`.
    pub blob_sha256: String,
    /// MIME type (`image/png`, `image/jpeg`, `image/webp`).
    pub mime: String,
    /// Normalized pixel width.
    pub width: u32,
    /// Normalized pixel height.
    pub height: u32,
    /// Persisted normalized image bytes (bounded by `max_image_bytes`).
    pub bytes: Vec<u8>,
    /// True if the image was downscaled or transcoded from its DOCX stream.
    pub transformed: bool,
}

/// Reason an embedded image was skipped locally (never fails the owning document per v2.2 §5.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSkipReason {
    UnsupportedFormat(String),
    DecorativeSpacer { width: u32, height: u32 },
    PixelBudgetExceeded { width: u32, height: u32 },
    DecodeError(String),
    ExceedsMaxBytes { byte_len: usize, limit: usize },
}

/// Normalize raw embedded image bytes from an OOXML package part into a validated, bounded raster image.
/// Rejects `<= 4px` images as decorative spacers unless the caller passes `allow_tiny_semantic = true`
/// via [`normalize_embedded_image_with_options`] (D25).
pub fn normalize_embedded_image(
    raw_bytes: &[u8],
    part_path: &str,
    max_image_bytes: usize,
) -> std::result::Result<NormalizedImage, ImageSkipReason> {
    normalize_embedded_image_with_options(raw_bytes, part_path, max_image_bytes, false)
}

/// Normalize raw embedded image bytes with explicit control over tiny (`<= 4px`) images
/// that carry semantic metadata (alt text, title, or adjacent caption) (D25).
pub fn normalize_embedded_image_with_options(
    raw_bytes: &[u8],
    part_path: &str,
    max_image_bytes: usize,
    allow_tiny_semantic: bool,
) -> std::result::Result<NormalizedImage, ImageSkipReason> {
    let ext = part_path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    // Explicit Phase-1 skips for vector/metafile formats without raster companion.
    if matches!(ext.as_str(), "emf" | "wmf" | "svg" | "svgz") {
        return Err(ImageSkipReason::UnsupportedFormat(ext));
    }

    let reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|err| ImageSkipReason::DecodeError(err.to_string()))?;

    let format = reader.format().ok_or_else(|| {
        ImageSkipReason::UnsupportedFormat(if ext.is_empty() {
            "unknown".to_owned()
        } else {
            ext.clone()
        })
    })?;

    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::WebP
            | ImageFormat::Gif
            | ImageFormat::Bmp
            | ImageFormat::Tiff
    ) {
        return Err(ImageSkipReason::UnsupportedFormat(format!("{format:?}")));
    }

    let (width, height) = reader
        .into_dimensions()
        .map_err(|err| ImageSkipReason::DecodeError(err.to_string()))?;

    if width == 0 || height == 0 {
        return Err(ImageSkipReason::DecodeError(
            "image has zero dimensions".to_owned(),
        ));
    }
    if u64::from(width).saturating_mul(u64::from(height)) > MAX_DECODED_PIXELS {
        return Err(ImageSkipReason::PixelBudgetExceeded { width, height });
    }
    if !allow_tiny_semantic && width <= MIN_MEANINGFUL_DIM && height <= MIN_MEANINGFUL_DIM {
        // Both dimensions <= 4px (e.g. 1x1 / 2x2 / 4x4 spacer or tracking dot) without semantic metadata.
        return Err(ImageSkipReason::DecorativeSpacer { width, height });
    }

    // Fast path: already PNG/JPEG/WebP and within `max_image_bytes` -> verify decode once and persist directly.
    let direct_mime = match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    };

    let decoded = decode_checked(raw_bytes, format)?;

    // Narrow strip (`width <= 4` OR `height <= 4`, other side > 4) without semantic metadata (D25):
    // skip only when pixels show decorative uniformity (solid rule / transparent spacer / <= 2 flat tones),
    // preserving genuinely informative narrow legends or color-gradient bars!
    if !allow_tiny_semantic
        && (width <= MIN_MEANINGFUL_DIM || height <= MIN_MEANINGFUL_DIM)
        && is_decorative_narrow_strip(&decoded)
    {
        return Err(ImageSkipReason::DecorativeSpacer { width, height });
    }

    if let Some(mime) = direct_mime
        && raw_bytes.len() <= max_image_bytes {
            return Ok(NormalizedImage {
                blob_sha256: sha256_hex(raw_bytes),
                mime: mime.to_owned(),
                width,
                height,
                bytes: raw_bytes.to_vec(),
                transformed: false,
            });
        }

    // Transcode GIF (first frame) / BMP / TIFF to PNG, or iteratively downscale oversized PNG/JPEG/WebP.
    encode_bounded_png(decoded, max_image_bytes)
}

/// Produce a bounded preview rendition of an already-persisted image (e.g. for MCP `rendition="preview"`).
pub fn render_preview_image(
    persisted_bytes: &[u8],
    max_preview_bytes: usize,
    max_preview_dim: u32,
) -> std::result::Result<(Vec<u8>, u32, u32, bool), ImageSkipReason> {
    let reader = ImageReader::new(Cursor::new(persisted_bytes))
        .with_guessed_format()
        .map_err(|err| ImageSkipReason::DecodeError(err.to_string()))?;
    let format = reader
        .format()
        .ok_or_else(|| ImageSkipReason::UnsupportedFormat("unknown".to_owned()))?;
    let img = decode_checked(persisted_bytes, format)?;
    let (w, h) = img.dimensions();

    if persisted_bytes.len() <= max_preview_bytes && w <= max_preview_dim && h <= max_preview_dim {
        return Ok((persisted_bytes.to_vec(), w, h, false));
    }

    let resized = if w > max_preview_dim || h > max_preview_dim {
        img.resize(max_preview_dim, max_preview_dim, FilterType::Triangle)
    } else {
        img
    };
    let norm = encode_bounded_png(resized, max_preview_bytes)?;
    Ok((norm.bytes, norm.width, norm.height, true))
}

/// Inspect pixel variance on narrow (`width <= 4` or `height <= 4`) graphics without native alt/caption
/// to distinguish flat solid rules / transparent spacers from visually meaningful color legends or indicators (D25).
fn is_decorative_narrow_strip(img: &DynamicImage) -> bool {
    let rgba = img.to_rgba8();
    let mut visible_pixels = 0usize;
    let mut distinct_tones: Vec<[u8; 3]> = Vec::with_capacity(4);

    for px in rgba.pixels() {
        let [r, g, b, a] = px.0;
        // Treat nearly transparent pixels as blank background.
        if a < 16 {
            continue;
        }
        visible_pixels += 1;
        // Quantize to 4-bit per channel (16-step buckets) to absorb minor JPEG/anti-alias noise on flat rules.
        let tone = [r >> 4, g >> 4, b >> 4];
        if !distinct_tones.contains(&tone) {
            distinct_tones.push(tone);
            if distinct_tones.len() >= 3 {
                return false;
            }
        }
    }
    // Completely transparent or <= 2 quantized tones (e.g. solid horizontal rule / 2-tone border) -> decorative.
    visible_pixels == 0 || distinct_tones.len() <= 2
}

fn decode_checked(raw_bytes: &[u8], format: ImageFormat) -> std::result::Result<DynamicImage, ImageSkipReason> {
    let mut reader = ImageReader::with_format(Cursor::new(raw_bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|err| ImageSkipReason::DecodeError(err.to_string()))
}

fn encode_bounded_png(
    mut img: DynamicImage,
    max_bytes: usize,
) -> std::result::Result<NormalizedImage, ImageSkipReason> {
    for _ in 0..8 {
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png)
            .map_err(|err| ImageSkipReason::DecodeError(err.to_string()))?;
        let bytes = out.into_inner();
        let (w, h) = img.dimensions();
        if bytes.len() <= max_bytes {
            return Ok(NormalizedImage {
                blob_sha256: sha256_hex(&bytes),
                mime: "image/png".to_owned(),
                width: w,
                height: h,
                bytes,
                transformed: true,
            });
        }
        // Shrink dimensions by ~70% per step until within budget.
        let next_w = ((u64::from(w) * 7) / 10).max(16);
        let next_h = ((u64::from(h) * 7) / 10).max(16);
        if next_w == u64::from(w) && next_h == u64::from(h) {
            return Err(ImageSkipReason::ExceedsMaxBytes {
                byte_len: bytes.len(),
                limit: max_bytes,
            });
        }
        img = img.resize(
            u32::try_from(next_w).unwrap_or(16),
            u32::try_from(next_h).unwrap_or(16),
            FilterType::Triangle,
        );
    }
    Err(ImageSkipReason::ExceedsMaxBytes {
        byte_len: max_bytes.saturating_add(1),
        limit: max_bytes,
    })
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

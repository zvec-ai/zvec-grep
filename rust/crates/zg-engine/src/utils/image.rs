//! Bounded still image decoding shared by input validation and local inference.
use crate::{EngineError, domain::FileFormat};
use image::{
    ImageDecoder,
    codecs::{jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder},
    error::LimitErrorKind,
};
use std::io::Cursor;

pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ImageError {
    #[error("{0}")]
    TooLarge(&'static str),
    #[error(transparent)]
    Other(#[from] EngineError),
}

impl From<image::ImageError> for ImageError {
    fn from(error: image::ImageError) -> Self {
        if let image::ImageError::Limits(limit) = &error
            && matches!(limit.kind(), LimitErrorKind::DimensionError)
        {
            return Self::TooLarge("image exceeds the 16,384 pixel side limit");
        }
        Self::Other(EngineError::invalid_argument(format!(
            "invalid image: {error}"
        )))
    }
}

impl From<ImageError> for EngineError {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::TooLarge(message) => Self::invalid_argument(message),
            ImageError::Other(error) => error,
        }
    }
}

pub(crate) fn decode_image(
    data: &[u8],
    format: FileFormat,
) -> Result<image::DynamicImage, ImageError> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    // The generic ImageReader also links decoders enabled by other dependencies.
    let input = Cursor::new(data);
    let mut decoder: Box<dyn ImageDecoder + '_> = match format {
        FileFormat::Png => {
            let decoder = PngDecoder::with_limits(input, limits.clone())?;
            if decoder.is_apng()? {
                return Err(
                    EngineError::unsupported("animated PNG images are not supported").into(),
                );
            }
            Box::new(decoder)
        }
        FileFormat::Jpeg => Box::new(JpegDecoder::new(input)?),
        FileFormat::Webp => {
            let decoder = WebPDecoder::new(input)?;
            if decoder.has_animation() {
                return Err(
                    EngineError::unsupported("animated WebP images are not supported").into(),
                );
            }
            Box::new(decoder)
        }
        _ => {
            return Err(EngineError::unsupported("images must be PNG, JPEG or static WebP").into());
        }
    };
    decoder.set_limits(limits)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ImageError::TooLarge("image exceeds the 40 megapixel limit"));
    }
    // A recognizable header alone does not establish a usable image.
    Ok(image::DynamicImage::from_decoder(decoder)?)
}

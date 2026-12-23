//! Bounded still image decoding shared by input validation and local inference.
use crate::{EngineError, EngineResult, domain::FileFormat};
use image::{
    ImageDecoder,
    codecs::{jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder},
};
use std::io::Cursor;

pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;

pub(crate) fn decode_image(data: &[u8], format: FileFormat) -> EngineResult<image::DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    // The generic ImageReader also links decoders enabled by other dependencies.
    let input = Cursor::new(data);
    let mut decoder: Box<dyn ImageDecoder + '_> = match format {
        FileFormat::Png => {
            let decoder = PngDecoder::with_limits(input, limits.clone()).map_err(image_error)?;
            if decoder.is_apng().map_err(image_error)? {
                return Err(EngineError::unsupported(
                    "animated PNG images are not supported",
                ));
            }
            Box::new(decoder)
        }
        FileFormat::Jpeg => Box::new(JpegDecoder::new(input).map_err(image_error)?),
        FileFormat::Webp => {
            let decoder = WebPDecoder::new(input).map_err(image_error)?;
            if decoder.has_animation() {
                return Err(EngineError::unsupported(
                    "animated WebP images are not supported",
                ));
            }
            Box::new(decoder)
        }
        _ => {
            return Err(EngineError::unsupported(
                "images must be PNG, JPEG or static WebP",
            ));
        }
    };
    decoder.set_limits(limits).map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(EngineError::invalid_argument(
            "image exceeds the 40 megapixel limit",
        ));
    }
    // A recognizable header alone does not establish a usable image.
    image::DynamicImage::from_decoder(decoder).map_err(image_error)
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "Result::map_err adapter consumes the decoder error"
)]
fn image_error(error: image::ImageError) -> EngineError {
    EngineError::invalid_argument(format!("invalid image: {error}"))
}

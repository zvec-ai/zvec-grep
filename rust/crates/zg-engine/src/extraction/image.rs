use std::{fs::File, io::Read, path::Path};

use image::ImageFormat;

use crate::{
    EngineError, EngineResult,
    domain::{FileFormat, ImageContent},
    utils::image::{ImageError, decode_image, image_error},
};

pub(crate) const MAX_IMAGE_BYTES: u64 = crate::utils::image::MAX_IMAGE_BYTES as u64;

/// Keep CPU decoding off async workers. Each decoder can allocate up to 256 MiB,
/// so even concurrent searches share a small limit on in-flight decodes.
pub(crate) async fn run_image_task<T: Send + 'static>(
    signal: Option<tokio_util::sync::CancellationToken>,
    task: impl FnOnce() -> EngineResult<T> + Send + 'static,
) -> EngineResult<T> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let signal = signal.unwrap_or_default();
    let permit = tokio::select! {
        biased;
        () = signal.cancelled() => return Err(EngineError::cancelled("Image processing cancelled")),
        permit = SLOTS.acquire() => permit.expect("image semaphore is never closed"),
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Image processing cancelled"));
        }
        let result = task();
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Image processing cancelled"));
        }
        result
    })
    .await
    .map_err(|error| EngineError::internal(format!("Image processing failed: {error}")))?
}

pub(crate) fn image_file_size(path: &Path) -> EngineResult<u64> {
    check_image_file(std::fs::metadata(path))
}

fn check_image_file(metadata: std::io::Result<std::fs::Metadata>) -> EngineResult<u64> {
    let metadata = metadata.map_err(|error| EngineError::from_io("inspect query image", &error))?;
    if !metadata.is_file() {
        return Err(EngineError::invalid_argument(
            "query image must be a regular file",
        ));
    }
    check_encoded_size(metadata.len()).map_err(image_error)?;
    Ok(metadata.len())
}

pub(crate) fn open_image(path: &Path) -> EngineResult<File> {
    image_file_size(path)?;
    File::open(path).map_err(|error| EngineError::from_io("open query image", &error))
}

pub(crate) fn read_image(path: &Path) -> EngineResult<ImageContent> {
    validate_image(read_image_bytes(open_image(path)?)?, None).map_err(image_error)
}

pub(crate) fn read_image_bytes(file: File) -> EngineResult<Vec<u8>> {
    check_image_file(file.metadata())?;
    let mut data = Vec::new();
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| EngineError::from_io("read query image", &error))?;
    check_encoded_size(data.len() as u64).map_err(image_error)?;
    Ok(data)
}

pub(crate) fn detected_format(data: &[u8]) -> EngineResult<FileFormat> {
    match image::guess_format(data)
        .map_err(|error| EngineError::invalid_argument(format!("invalid image: {error}")))?
    {
        ImageFormat::Png => Ok(FileFormat::Png),
        ImageFormat::Jpeg => Ok(FileFormat::Jpeg),
        ImageFormat::WebP => Ok(FileFormat::Webp),
        _ => Err(EngineError::unsupported(
            "images must be PNG, JPEG or static WebP",
        )),
    }
}

/// Validate bounded encoded content while preserving the original bytes.
pub(crate) fn prepare_image(data: Vec<u8>, format: FileFormat) -> EngineResult<ImageContent> {
    validate_image(data, Some(format)).map_err(image_error)
}

pub(super) fn index_image(data: Vec<u8>) -> EngineResult<Option<ImageContent>> {
    if data.is_empty() {
        return Ok(None);
    }
    match validate_image(data, None) {
        Ok(image) => Ok(Some(image)),
        Err(ImageError::TooLarge(_)) => Ok(None),
        Err(ImageError::Other(error)) if error.code() == EngineError::UNSUPPORTED => Ok(None),
        Err(ImageError::Other(error)) => Err(error),
    }
}

fn check_encoded_size(size: u64) -> Result<(), ImageError> {
    if size > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge(
            "image exceeds the 10 MiB encoded input limit",
        ));
    }
    Ok(())
}

fn validate_image(data: Vec<u8>, declared: Option<FileFormat>) -> Result<ImageContent, ImageError> {
    check_encoded_size(data.len() as u64)?;
    let format = detected_format(&data)?;
    if declared.is_some_and(|expected| expected != format) {
        return Err(EngineError::invalid_argument(
            "image bytes do not match their declared format",
        )
        .into());
    }
    decode_image(&data, format)?;
    ImageContent::new(data, format).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use crate::domain::FileFormat;

    #[tokio::test]
    async fn image_processing_leaves_the_async_worker_and_honors_cancellation() {
        let worker = std::thread::current().id();
        let decoder = super::run_image_task(None, || Ok(std::thread::current().id()))
            .await
            .expect("decode");
        assert_ne!(worker, decoder);
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let error = super::run_image_task::<()>(Some(signal), || panic!("cancelled task ran"))
            .await
            .expect_err("cancelled");
        assert_eq!(error.code(), crate::EngineError::CANCELLED);
    }

    fn encoded(format: image::ImageFormat) -> Vec<u8> {
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([1, 2, 3]),
        ));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).expect("encode fixture");
        bytes.into_inner()
    }

    #[test]
    fn file_input_checks_the_file_type_and_reads_the_encoded_format() {
        let directory = tempfile::tempdir().expect("image fixture");
        let error = super::read_image(directory.path()).expect_err("directory");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        let path = directory.path().join("sample");
        let bytes = encoded(image::ImageFormat::Jpeg);
        std::fs::write(&path, &bytes).expect("write image");
        let image = super::read_image(&path).expect("read regular image");
        assert_eq!(image.format(), FileFormat::Jpeg);
        assert_eq!(image.data(), bytes);
    }

    #[tokio::test]
    async fn consent_keeps_the_user_selected_image_even_outside_the_workspace() {
        use crate::api::context::{ContextOptions, options::QueryImage};

        let root = tempfile::tempdir().expect("workspace");
        let inputs = tempfile::tempdir().expect("image fixture");
        let path = inputs.path().join("sample.png");
        let data = encoded(image::ImageFormat::Png);
        std::fs::write(&path, &data).expect("write image");
        let mut request = ContextOptions {
            root: Some(root.path().to_owned()),
            query_image: Some(QueryImage::Path { path: path.clone() }),
            ..ContextOptions::default()
        };
        request.snapshot_query_image().await.expect("snapshot");
        std::fs::remove_file(path).expect("remove while waiting");
        request
            .snapshot_query_image()
            .await
            .expect("reuse snapshot");
        assert_eq!(
            request.query_image,
            Some(QueryImage::Bytes {
                format: FileFormat::Png,
                data
            })
        );
    }

    #[test]
    fn validates_supported_formats_without_reencoding() {
        for (format, expected) in [
            (image::ImageFormat::Png, FileFormat::Png),
            (image::ImageFormat::Jpeg, FileFormat::Jpeg),
            (image::ImageFormat::WebP, FileFormat::Webp),
        ] {
            let bytes = encoded(format);
            let prepared = super::prepare_image(bytes.clone(), expected).expect("valid image");
            assert_eq!(prepared.data(), bytes);
            assert_eq!(prepared.format(), expected);
        }
    }

    #[test]
    fn rejects_a_wide_jpeg_even_when_it_is_below_the_pixel_limit() {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(16_385, 1)
            .write_to(&mut bytes, image::ImageFormat::Jpeg)
            .expect("encode wide JPEG");
        let error = super::prepare_image(bytes.into_inner(), FileFormat::Jpeg)
            .expect_err("JPEG exceeds the width limit");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
    }

    #[test]
    fn rejects_corrupt_mismatched_and_oversized_images() {
        let png = encoded(image::ImageFormat::Png);
        assert!(super::prepare_image(png.clone(), FileFormat::Jpeg).is_err());
        let truncated = png[..png.len() / 2].to_vec();
        assert!(super::prepare_image(truncated.clone(), FileFormat::Png).is_err());
        assert!(super::index_image(truncated).is_err());
        assert!(
            super::prepare_image(
                vec![0; usize::try_from(super::MAX_IMAGE_BYTES).expect("image limit") + 1],
                FileFormat::Png
            )
            .is_err()
        );
        assert!(super::prepare_image(b"GIF89a".to_vec(), FileFormat::Gif).is_err());
    }

    fn png_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = u32::try_from(data.len())
            .expect("length")
            .to_be_bytes()
            .to_vec();
        chunk.extend_from_slice(&kind);
        chunk.extend_from_slice(data);
        let mut crc = u32::MAX;
        for byte in &chunk[4..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        chunk.extend_from_slice(&(!crc).to_be_bytes());
        chunk
    }

    #[test]
    fn rejects_oversized_decoded_buffers_before_reading_pixels() {
        let png = encoded(image::ImageFormat::Png);
        // 40 MP is allowed, but a 16-bit RGBA buffer would take 320,000,000 bytes.
        let mut header = 8000u32.to_be_bytes().to_vec();
        header.extend(5000u32.to_be_bytes());
        header.extend([16, 6, 0, 0, 0]);
        let mut image = png[..8].to_vec();
        image.extend(png_chunk(*b"IHDR", &header));
        image.extend_from_slice(&png[33..]);
        let error =
            super::prepare_image(image.clone(), FileFormat::Png).expect_err("oversized query");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert!(error.message().contains("256 MiB"));
        assert!(
            super::index_image(image)
                .expect("oversized index input")
                .is_none()
        );
    }

    #[test]
    fn rejects_animation_and_excessive_dimensions_before_decoding_pixels() {
        let png = encoded(image::ImageFormat::Png);
        let mut animated = png[..33].to_vec();
        animated.extend(png_chunk(*b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]));
        let mut frame = vec![0; 26];
        frame[4..8].copy_from_slice(&8u32.to_be_bytes());
        frame[8..12].copy_from_slice(&8u32.to_be_bytes());
        frame[20..24].copy_from_slice(&[0, 1, 0, 10]);
        animated.extend(png_chunk(*b"fcTL", &frame));
        animated.extend_from_slice(&png[33..]);
        let error = super::prepare_image(animated, FileFormat::Png).expect_err("APNG");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
        let mut header = png[16..29].to_vec();
        header[..4].copy_from_slice(&10_000u32.to_be_bytes());
        header[4..8].copy_from_slice(&5_000u32.to_be_bytes());
        let mut enormous = png[..8].to_vec();
        enormous.extend(png_chunk(*b"IHDR", &header));
        enormous.extend_from_slice(&png[33..]);
        let error = super::prepare_image(enormous.clone(), FileFormat::Png)
            .expect_err("query exceeds the pixel limit");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert!(
            super::index_image(enormous)
                .expect("skip oversized PNG")
                .is_none()
        );
    }
}

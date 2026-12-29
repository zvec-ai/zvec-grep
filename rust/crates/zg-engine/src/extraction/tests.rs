use super::*;
use crate::EngineError;
use crate::domain::{Content, EntityMetadata, FileFormat};

pub(crate) fn extract_for_indexing(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, EngineError> {
    extractors::extract_text(source, options, true)
}

pub(crate) fn extract_without_graph(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, EngineError> {
    extractors::extract_text(source, options, false)
}

pub(super) fn test_source<'a>(
    formats: &'a [FileFormat],
    relative_path: &'a str,
    text: &'a str,
) -> TextSource<'a> {
    TextSource {
        relative_path: std::path::Path::new(relative_path),
        formats,
        text,
    }
}

pub(super) fn test_metadata(entity: &ExtractedEntity) -> Option<&EntityMetadata> {
    entity.metadata.as_ref()
}

pub(super) fn test_content(entity: &ExtractedEntity) -> Content {
    entity.content.clone()
}

#[test]
fn reports_supported_formats_for_file_preparation() {
    use FileFormat::*;
    for (formats, expected) in [
        (&[Rust][..], true),
        (&[Markdown], true),
        (&[Json, TypeScript], true),
        (&[Pdf], true),
        (&[Png], true),
        (&[Jpeg], true),
        (&[Webp], true),
        (&[Png, Markdown], true),
        (&[Svg], false),
        (&[Odg], false),
        (&[Gif], false),
        (&[Svg, Markdown], false),
        (&[Word], true),
        (&[Excel], false),
        (&[PowerPoint], false),
        (&[Unknown], false),
        (&[Binary], false),
        (&[], false),
    ] {
        assert_eq!(supports(formats), expected, "{formats:?}");
    }
}

#[test]
fn extracts_mixed_data_and_code_formats_as_data() {
    let source = test_source(
        &[FileFormat::Json, FileFormat::TypeScript],
        "tsconfig.json",
        "{\"compilerOptions\": {}}",
    );
    assert!(!extractors::is_code_source(source.formats));
    let fragments = extract(source, ChunkOptions::default()).expect("data extraction");
    assert_eq!(fragments.len(), 1);
    assert_eq!(
        test_content(&fragments[0]),
        Content::Text(source.text.to_owned())
    );
    assert!(test_metadata(&fragments[0]).is_none());
}

#[test]
fn rejects_invalid_format_sets_without_requiring_file_records() {
    for formats in [
        &[][..],
        &[FileFormat::Rust, FileFormat::Rust],
        &[FileFormat::Markdown, FileFormat::Unknown],
    ] {
        let source = test_source(formats, "fixture.txt", "source text");
        assert!(extract(source, ChunkOptions::default()).is_err());
    }
}

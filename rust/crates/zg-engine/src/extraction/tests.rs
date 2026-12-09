use super::*;
use crate::EngineError;
use crate::domain::{Content, EntityMetadata, FileFormat};

pub(crate) fn extract_for_indexing<'source>(
    source: impl Into<Source<'source>>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, EngineError> {
    extractors::extract_output(source, options, true)
}

pub(crate) fn extract_without_graph<'source>(
    source: impl Into<Source<'source>>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, EngineError> {
    extractors::extract_output(source, options, false)
}

pub(super) fn test_source(format: FileFormat, relative_path: &str, text: &str) -> TextSource {
    TextSource {
        relative_path: crate::domain::SourcePath::new(relative_path).expect("source path"),
        formats: vec![format],
        text: text.to_owned(),
    }
}

pub(super) fn test_metadata(entity: &ExtractedEntity) -> Option<&EntityMetadata> {
    entity.metadata.as_ref()
}

pub(super) fn test_content(entity: &ExtractedEntity) -> Content {
    entity.content.clone()
}

#[test]
fn routes_supported_sources_without_confusing_formats_and_reader_capabilities() {
    for (format, expected) in [
        (FileFormat::Rust, Some(SourceKind::Text)),
        (FileFormat::Markdown, Some(SourceKind::Text)),
        (FileFormat::Json, Some(SourceKind::Text)),
        (FileFormat::Png, Some(SourceKind::Image(FileFormat::Png))),
        (FileFormat::Svg, Some(SourceKind::Image(FileFormat::Svg))),
        (FileFormat::Pdf, Some(SourceKind::Pdf)),
        (FileFormat::Word, None),
        (FileFormat::Unknown, None),
        (FileFormat::Binary, None),
    ] {
        assert_eq!(source_kind(&[format]), expected);
    }
    let mut source = test_source(
        FileFormat::Json,
        "tsconfig.json",
        "{\"compilerOptions\": {}}",
    );
    source.formats.push(FileFormat::TypeScript);
    assert!(!extractors::is_code_source(&source.formats));
    let fragments = extract(&source, ChunkOptions::default()).expect("data extraction");
    assert_eq!(fragments.len(), 1);
    assert_eq!(test_content(&fragments[0]), Content::Text(source.text));
    assert!(test_metadata(&fragments[0]).is_none());
}

#[test]
fn rejects_invalid_format_sets_without_requiring_file_records() {
    let mut source = test_source(FileFormat::Text, "fixture.txt", "source text");
    for formats in [
        vec![],
        vec![FileFormat::Rust, FileFormat::Rust],
        vec![FileFormat::Markdown, FileFormat::Unknown],
    ] {
        source.formats = formats;
        assert!(extract(&source, ChunkOptions::default()).is_err());
    }
}

use std::sync::Arc;

use crate::{EngineError, EngineResult};

use super::{Content, EntityMetadata, FileId, PdfSourceMap, Range, WordFieldOrigin, WordSourceMap};

/// Document-format-specific provenance map stored once alongside an entity's text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EntitySourceMap {
    Pdf(Arc<PdfSourceMap>),
    Word(Arc<WordSourceMap>),
}

impl From<Arc<PdfSourceMap>> for EntitySourceMap {
    fn from(map: Arc<PdfSourceMap>) -> Self {
        Self::Pdf(map)
    }
}

impl From<Arc<WordSourceMap>> for EntitySourceMap {
    fn from(map: Arc<WordSourceMap>) -> Self {
        Self::Word(map)
    }
}

/// A logical search unit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Entity<I = super::ImageContent> {
    id: EntityId,
    file_id: FileId,
    /// Range within the original source.
    source_range: Range,
    content: Content<I>,
    /// Provenance belongs to the extracted text, not to its physical location.
    source_map: Option<EntitySourceMap>,
    metadata: Option<EntityMetadata>,
    fragments: Vec<EntityFragment>,
}

impl<I> Entity<I> {
    pub(crate) fn new(
        id: EntityId,
        file_id: FileId,
        source_range: Range,
        content: Content<I>,
        metadata: Option<EntityMetadata>,
        fragments: Vec<EntityFragment>,
    ) -> EngineResult<Self> {
        if !content_has_value(&content) || fragments.is_empty() {
            return Err(EngineError::invalid_argument(
                "entity requires content and at least one fragment",
            ));
        }
        if let Content::MediaRef(media) = &content {
            media.validate()?;
        }
        for fragment in &fragments {
            validate_fragment_range(&content, fragment.range.clone())?;
        }
        match &source_range {
            Range::Pdf(location) => location.validate()?,
            Range::Word(location) => location.validate()?,
            Range::Full | Range::Byte(_) | Range::Text(_) => {}
        }
        Ok(Self {
            id,
            file_id,
            source_range,
            content,
            source_map: None,
            metadata,
            fragments,
        })
    }

    pub(crate) fn with_source_map(
        mut self,
        map: Option<impl Into<EntitySourceMap>>,
    ) -> EngineResult<Self> {
        let map = map.map(Into::into);
        match &map {
            Some(EntitySourceMap::Pdf(pdf_map)) => {
                let Content::Text(text) = &self.content else {
                    return Err(EngineError::invalid_argument(
                        "PDF source maps require text content",
                    ));
                };
                pdf_map.validate(text)?;
                if self.source_range != Range::Pdf(pdf_map.locate(0..text.len())?.into()) {
                    return Err(EngineError::invalid_argument(
                        "PDF source map disagrees with entity location",
                    ));
                }
            }
            Some(EntitySourceMap::Word(word_map)) => {
                let Content::Text(text) = &self.content else {
                    return Err(EngineError::invalid_argument(
                        "Word source maps require text content",
                    ));
                };
                word_map.validate(text)?;
                let Range::Word(word_range) = &self.source_range else {
                    return Err(EngineError::invalid_argument(
                        "Word source map requires Range::Word",
                    ));
                };
                let expected = word_map.locate(0..text.len())?.into_aggregate();
                if word_range.pages != expected {
                    return Err(EngineError::invalid_argument(
                        "Word source map disagrees with entity location",
                    ));
                }
            }
            None => match (&self.source_range, &self.content) {
                (Range::Pdf(_), Content::Text(_) | Content::Code(_)) => {
                    return Err(EngineError::invalid_argument(
                        "PDF text requires a source map",
                    ));
                }
                (Range::Word(_), Content::Text(_) | Content::Code(_)) => {
                    return Err(EngineError::invalid_argument(
                        "Word text requires a source map",
                    ));
                }
                _ => {}
            },
        }
        self.source_map = map;
        Ok(self)
    }

    pub(crate) fn source_map(&self) -> Option<&Arc<PdfSourceMap>> {
        match self.source_map.as_ref() {
            Some(EntitySourceMap::Pdf(map)) => Some(map),
            _ => None,
        }
    }

    pub(crate) fn word_source_map(&self) -> Option<&Arc<WordSourceMap>> {
        match self.source_map.as_ref() {
            Some(EntitySourceMap::Word(map)) => Some(map),
            _ => None,
        }
    }

    pub(crate) fn entity_source_map(&self) -> Option<&EntitySourceMap> {
        self.source_map.as_ref()
    }

    /// Offsets in extracted document text, when present, otherwise source bytes.
    pub(crate) fn source_byte_offsets(&self) -> Option<(u64, u64)> {
        match self.source_map.as_ref() {
            Some(EntitySourceMap::Pdf(map)) => Some((
                u64::try_from(map.markdown_start).ok()?,
                u64::try_from(map.markdown_start.checked_add(map.text_len)?).ok()?,
            )),
            Some(EntitySourceMap::Word(map)) => Some((
                u64::try_from(map.document_start).ok()?,
                u64::try_from(map.document_start.checked_add(map.text_len)?).ok()?,
            )),
            None => self.source_range.byte_offsets(),
        }
    }

    pub(crate) fn id(&self) -> &EntityId {
        &self.id
    }

    pub(crate) fn file_id(&self) -> FileId {
        self.file_id
    }

    pub(crate) fn source_range(&self) -> Range {
        self.source_range.clone()
    }

    pub(crate) fn content(&self) -> &Content<I> {
        &self.content
    }

    pub(crate) fn metadata(&self) -> Option<&EntityMetadata> {
        self.metadata.as_ref()
    }

    pub(crate) fn fragments(&self) -> &[EntityFragment] {
        &self.fragments
    }

    pub(crate) fn set_fragments(&mut self, fragments: Vec<EntityFragment>) -> EngineResult<()> {
        if fragments.is_empty() {
            return Err(EngineError::invalid_argument(
                "entity requires at least one fragment",
            ));
        }
        for fragment in &fragments {
            validate_fragment_range(&self.content, fragment.range.clone())?;
        }
        self.fragments = fragments;
        Ok(())
    }
}

#[cfg(test)]
impl Entity {
    pub(crate) fn search_projection(&self) -> Entity<super::ImageSummary> {
        Entity {
            id: self.id.clone(),
            file_id: self.file_id,
            source_range: self.source_range.clone(),
            content: match &self.content {
                Content::Text(text) => Content::Text(text.clone()),
                Content::Code(code) => Content::Code(code.clone()),
                Content::Image(image) => Content::Image(image.into()),
                Content::MediaRef(media) => Content::MediaRef(media.clone()),
            },
            source_map: self.source_map.clone(),
            metadata: self.metadata.clone(),
            fragments: self.fragments.clone(),
        }
    }
}

/// A unit used by the underlying search engine during retrieval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EntityFragment {
    pub id: FragmentId,
    /// Range within the owning entity's content.
    pub range: Range,
    /// Optional semantic field origin (for Word table/caption/body/formula differentiation).
    pub field_origin: Option<WordFieldOrigin>,
    /// Optional retrieval-only vector prefix (e.g. Word logical table header row).
    pub vector_prefix: Option<String>,
    /// Persisted marker when the embedding model truncated this fragment's input (v2.2 §6.1).
    pub embedding_truncated: bool,
}

#[cfg(test)]
impl EntityFragment {
    pub(crate) const fn simple(id: FragmentId, range: Range) -> Self {
        Self {
            id,
            range,
            field_origin: None,
            vector_prefix: None,
            embedding_truncated: false,
        }
    }
}

/// Content and physical location identify an entity within its file.
/// Converted text also includes its document offset to distinguish repeated text.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct EntityId(String);

impl EntityId {
    pub(crate) fn new(
        file_id: FileId,
        content: &Content,
        source_range: &Range,
    ) -> EngineResult<Self> {
        let range = serde_json::to_vec(source_range).map_err(|error| {
            EngineError::internal(format!("serialize entity source range: {error}"))
        })?;
        let fingerprint = content.fingerprint();
        let hash = crate::utils::sha256_hex_parts([fingerprint.as_slice(), range.as_slice()]);
        Ok(Self(format!("{:08x}{}", file_id.get(), &hash[..24])))
    }

    pub(crate) fn new_with_source_map(
        file_id: FileId,
        content: &Content,
        source_range: &Range,
        source_map: Option<&PdfSourceMap>,
    ) -> EngineResult<Self> {
        let base = Self::new(file_id, content, source_range)?;
        let Some(map) = source_map else {
            return Ok(base);
        };
        // Repeated text can share a page/block rectangle. Its extracted-document
        // offset distinguishes those entities without putting offsets in PdfRange.
        let origin = u64::try_from(map.markdown_start)
            .map_err(|_| EngineError::invalid_argument("PDF text origin exceeds u64"))?
            .to_le_bytes();
        let hash = crate::utils::sha256_hex_parts([base.as_str().as_bytes(), origin.as_slice()]);
        Ok(Self(format!("{:08x}{}", file_id.get(), &hash[..24])))
    }

    pub(crate) fn new_with_entity_source_map(
        file_id: FileId,
        content: &Content,
        source_range: &Range,
        source_map: Option<&EntitySourceMap>,
    ) -> EngineResult<Self> {
        match source_map {
            None => Self::new(file_id, content, source_range),
            Some(EntitySourceMap::Pdf(pdf)) => {
                Self::new_with_source_map(file_id, content, source_range, Some(pdf))
            }
            Some(EntitySourceMap::Word(word)) => {
                // Repeated Word sections or media proxies can share identical page aggregates.
                // Including the extracted-document offset distinguishes them without storing
                // transient text offsets in WordRange.
                let base = Self::new(file_id, content, source_range)?;
                let origin = u64::try_from(word.document_start)
                    .map_err(|_| EngineError::invalid_argument("Word text origin exceeds u64"))?
                    .to_le_bytes();
                let hash =
                    crate::utils::sha256_hex_parts([base.as_str().as_bytes(), origin.as_slice()]);
                Ok(Self(format!("{:08x}{}", file_id.get(), &hash[..24])))
            }
        }
    }

    pub(crate) fn from_string(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// `entity_id + hex8(ordinal)`.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct FragmentId(String);

impl FragmentId {
    pub(crate) fn new(entity_id: &EntityId, ordinal: u32) -> Self {
        Self(format!("{}{:08x}", entity_id.as_str(), ordinal))
    }

    pub(crate) fn from_string(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

fn validate_fragment_range<I>(content: &Content<I>, range: Range) -> EngineResult<()> {
    match (range, content) {
        (Range::Full, _) => Ok(()),
        (Range::Byte(range), Content::Text(text) | Content::Code(text)) => {
            let start = usize::try_from(range.start_offset()).map_err(|_| {
                EngineError::invalid_argument("fragment start offset exceeds platform limits")
            })?;
            let end = usize::try_from(range.end_offset()).map_err(|_| {
                EngineError::invalid_argument("fragment end offset exceeds platform limits")
            })?;
            if crate::utils::slice_text(text, start, end)?.is_empty() {
                return Err(EngineError::invalid_argument(
                    "fragment byte range must not be empty",
                ));
            }
            Ok(())
        }
        _ => Err(EngineError::invalid_argument(
            "fragments use Full or entity-relative byte ranges for text and code; images require Full",
        )),
    }
}

/// Both image constructors already reject empty images.
pub(crate) fn content_has_value<I>(content: &Content<I>) -> bool {
    match content {
        Content::Text(text) | Content::Code(text) => !text.trim().is_empty(),
        Content::Image(_) => true,
        Content::MediaRef(media) => !media.blob_sha256.is_empty() && media.byte_size > 0,
    }
}

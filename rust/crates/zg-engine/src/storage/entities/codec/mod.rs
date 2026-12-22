//! Canonical entity payloads: content is stored once, with fragment selectors.
use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use super::super::record::{decode, encode, invalid_record};
use crate::{
    EngineError, EngineResult,
    domain::{
        ByteRange, Content, Entity, EntityFragment, EntityId, EntityMetadata, FileFormat, FileId,
        FragmentId, ImageSummary, PdfRange, PdfSourceMap, Range, TextRange,
    },
};

/// Image bytes live in a separate column so retrieval reads just this record.
pub(super) fn encode_entity(entity: &Entity) -> EngineResult<String> {
    encode(EntityRecord::from(entity), "entity")
}

pub(super) fn decode_entity<I>(
    json: &str,
    metadata: Option<&EntityMetadata>,
    image: impl FnOnce(ImageSummary) -> EngineResult<I>,
) -> EngineResult<Entity<I>> {
    let record: EntityRecord<'static> = decode(json, "entity")?;
    record
        .into_entity(metadata, image)
        .map_err(|error| invalid_record("entity", &error))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntityRecord<'a> {
    id: Cow<'a, str>,
    file_id: u32,
    source_range: RangeRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_map: Option<std::sync::Arc<PdfSourceMap>>,
    content: ContentRecord<'a>,
    fragments: Vec<FragmentRecord<'a>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FragmentRecord<'a> {
    id: Cow<'a, str>,
    range: RangeRecord,
}

impl<'a> From<&'a Entity> for EntityRecord<'a> {
    fn from(entity: &'a Entity) -> Self {
        Self {
            id: entity.id().as_str().into(),
            file_id: entity.file_id().get(),
            source_range: entity.source_range().into(),
            source_map: entity.source_map().cloned(),
            content: encode_content(entity.content()),
            fragments: entity
                .fragments()
                .iter()
                .map(|fragment| FragmentRecord {
                    id: fragment.id.as_str().into(),
                    range: fragment.range.clone().into(),
                })
                .collect(),
        }
    }
}

impl EntityRecord<'_> {
    fn into_entity<I>(
        self,
        metadata: Option<&EntityMetadata>,
        image: impl FnOnce(ImageSummary) -> EngineResult<I>,
    ) -> EngineResult<Entity<I>> {
        Entity::new(
            EntityId::from_string(self.id.into_owned()),
            FileId::new(self.file_id),
            self.source_range.try_into()?,
            match self.content {
                ContentRecord::Text(text) => Content::Text(text.into_owned()),
                ContentRecord::Code(code) => Content::Code(code.into_owned()),
                ContentRecord::Image { format, byte_len } => {
                    if byte_len == 0
                        || !format
                            .categories()
                            .contains(&crate::domain::FileCategory::Image)
                    {
                        return Err(EngineError::invalid_argument("invalid image metadata"));
                    }
                    Content::Image(image(ImageSummary { format, byte_len })?)
                }
            },
            metadata.cloned(),
            self.fragments
                .into_iter()
                .map(|fragment| {
                    Ok(EntityFragment {
                        id: FragmentId::from_string(fragment.id.into_owned()),
                        range: fragment.range.try_into()?,
                    })
                })
                .collect::<EngineResult<_>>()?,
        )?
        .with_source_map(self.source_map)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum ContentRecord<'a> {
    Text(Cow<'a, str>),
    Code(Cow<'a, str>),
    Image { format: FileFormat, byte_len: usize },
}

fn encode_content(content: &Content) -> ContentRecord<'_> {
    match content {
        Content::Text(text) => ContentRecord::Text(text.as_str().into()),
        Content::Code(text) => ContentRecord::Code(text.as_str().into()),
        Content::Image(image) => ContentRecord::Image {
            format: image.format(),
            byte_len: image.data().len(),
        },
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RangeRecord {
    Full,
    Pdf {
        location: std::sync::Arc<PdfRange>,
    },
    Text {
        start_line: usize,
        end_line: usize,
        start_byte_offset: usize,
        end_byte_offset: usize,
        start_byte_column: usize,
        end_byte_column: usize,
    },
    Byte {
        start_offset: u64,
        end_offset: u64,
    },
}

impl From<Range> for RangeRecord {
    fn from(range: Range) -> Self {
        match range {
            Range::Full => Self::Full,
            Range::Pdf(location) => Self::Pdf { location },
            Range::Text(range) => Self::Text {
                start_line: range.start_line(),
                end_line: range.end_line(),
                start_byte_offset: range.start_byte_offset(),
                end_byte_offset: range.end_byte_offset(),
                start_byte_column: range.start_byte_column(),
                end_byte_column: range.end_byte_column(),
            },
            Range::Byte(range) => Self::Byte {
                start_offset: range.start_offset(),
                end_offset: range.end_offset(),
            },
        }
    }
}

impl TryFrom<RangeRecord> for Range {
    type Error = EngineError;

    fn try_from(range: RangeRecord) -> EngineResult<Self> {
        Ok(match range {
            RangeRecord::Full => Self::Full,
            RangeRecord::Pdf { location } => {
                location.validate()?;
                Self::Pdf(location)
            }
            RangeRecord::Text {
                start_line,
                end_line,
                start_byte_offset,
                end_byte_offset,
                start_byte_column,
                end_byte_column,
            } => Self::Text(TextRange::from_coordinates(
                start_byte_offset,
                end_byte_offset,
                start_line,
                end_line,
                start_byte_column,
                end_byte_column,
            )?),
            RangeRecord::Byte {
                start_offset,
                end_offset,
            } => Self::Byte(ByteRange::new(start_offset, end_offset)?),
        })
    }
}

#[cfg(test)]
mod tests;

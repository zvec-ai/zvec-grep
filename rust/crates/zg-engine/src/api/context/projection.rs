//! Maps entity-local text selections into source coordinates for all retrieval paths.
use super::result::ContentRange;
use crate::{
    EngineError, EngineResult,
    domain::{Content, Entity, PageLocateAggregate, Range, WordPageCompleteness},
};

impl ContentRange {
    pub(crate) fn project_text(
        entity: &Entity,
        span: std::ops::Range<usize>,
    ) -> EngineResult<Self> {
        let (Content::Text(text) | Content::Code(text)) = entity.content() else {
            return Err(EngineError::invalid_argument(
                "source projection requires text",
            ));
        };
        let source = entity.source_range();
        // Validate UTF-8 boundaries even for sources whose coordinates are not lines.
        crate::utils::slice_text(text, span.start, span.end)?;
        match &source {
            Range::Pdf(_) => {
                let map = entity.source_map().ok_or_else(|| {
                    EngineError::invalid_argument("PDF text selection requires a source map")
                })?;
                let location = map.locate(span.clone())?;
                Ok(Self::Pdf {
                    pages: location.page_numbers(),
                    start_byte_offset: map.markdown_start + span.start,
                    end_byte_offset: map.markdown_start + span.end,
                })
            }
            Range::Word(_) => {
                let map = entity.word_source_map().ok_or_else(|| {
                    EngineError::invalid_argument("Word text selection requires a source map")
                })?;
                let agg = map.locate_in_text(text, span.clone())?.into_aggregate();
                Ok(Self::Word {
                    verified_pages: agg.verified_pages,
                    coarse_evidence_pages: agg.coarse_evidence_pages,
                    completeness: agg.completeness,
                    unavailable_reasons: agg.unavailable_reasons,
                    start_byte_offset: map.document_start + span.start,
                    end_byte_offset: map.document_start + span.end,
                })
            }
            Range::Full | Range::Text(_) => {
                let lines = crate::utils::line_byte_offsets(text);
                let local =
                    crate::utils::text_range_from_offsets(text, &lines, span.start, span.end)?;
                let source = match &source {
                    Range::Text(origin) => crate::utils::map_text_range(local, *origin)?,
                    _ => local,
                };
                Ok(source.into())
            }
            Range::Byte(_) => Err(EngineError::invalid_argument(
                "fragment content coordinates cannot be mapped to this entity source",
            )),
        }
    }

    /// Project a lexical/FTS match span while respecting semantic [`WordFieldOrigin`]
    /// so non-verbatim fields (`FormulaLinear`, `AltText`) never fabricate verbatim matched pages.
    pub(crate) fn project_match_text(
        entity: &Entity,
        span: std::ops::Range<usize>,
    ) -> EngineResult<Self> {
        if matches!(entity.source_range(), Range::Word(_)) {
            let (Content::Text(text) | Content::Code(text)) = entity.content() else {
                return Err(EngineError::invalid_argument(
                    "source projection requires text",
                ));
            };
            crate::utils::slice_text(text, span.start, span.end)?;
            let map = entity.word_source_map().ok_or_else(|| {
                EngineError::invalid_argument("Word text selection requires a source map")
            })?;
            let agg = map
                .locate_for_match_in_text(text, span.clone())?
                .into_aggregate();
            return Ok(Self::Word {
                verified_pages: agg.verified_pages,
                coarse_evidence_pages: agg.coarse_evidence_pages,
                completeness: agg.completeness,
                unavailable_reasons: agg.unavailable_reasons,
                start_byte_offset: map.document_start + span.start,
                end_byte_offset: map.document_start + span.end,
            });
        }
        Self::project_text(entity, span)
    }

    /// Bounding offsets describe the selected span; page membership is the union
    /// of actual selections, excluding unmatched pages between separate hits.
    pub(crate) fn project_selections(
        entity: &Entity,
        spans: impl IntoIterator<Item = std::ops::Range<usize>>,
    ) -> EngineResult<Self> {
        let (Content::Text(text) | Content::Code(text)) = entity.content() else {
            return Err(EngineError::invalid_argument(
                "source projection requires text",
            ));
        };
        let mut start = text.len();
        let mut end = 0;
        let mut pages = std::collections::BTreeSet::new();
        let mut word_agg: Option<PageLocateAggregate> = None;
        for span in spans {
            start = start.min(span.start);
            end = end.max(span.end);
            match Self::project_match_text(entity, span)? {
                Self::Pdf {
                    pages: selected, ..
                } => {
                    pages.extend(selected);
                }
                Self::Word {
                    verified_pages,
                    coarse_evidence_pages,
                    completeness,
                    unavailable_reasons,
                    ..
                } => {
                    let agg = PageLocateAggregate {
                        verified_pages,
                        coarse_evidence_pages,
                        completeness,
                        unavailable_reasons,
                    };
                    match word_agg.as_mut() {
                        Some(existing) => existing.merge(&agg),
                        None => word_agg = Some(agg),
                    }
                }
                _ => {}
            }
        }
        let mut range = Self::project_match_text(entity, start..end)?;
        if let Self::Pdf {
            pages: selected, ..
        } = &mut range
        {
            *selected = pages.into_iter().collect();
        }
        if let (
            Self::Word {
                verified_pages,
                coarse_evidence_pages,
                completeness,
                unavailable_reasons,
                ..
            },
            Some(agg),
        ) = (&mut range, word_agg)
        {
            *verified_pages = agg.verified_pages;
            *coarse_evidence_pages = agg.coarse_evidence_pages;
            *completeness = agg.completeness;
            *unavailable_reasons = agg.unavailable_reasons;
        } else if let Self::Word {
            verified_pages,
            coarse_evidence_pages,
            completeness,
            unavailable_reasons,
            ..
        } = &mut range
            && start >= end
        {
            verified_pages.clear();
            coarse_evidence_pages.clear();
            *completeness = WordPageCompleteness::Unavailable;
            *unavailable_reasons = vec![crate::domain::WordPageUnavailableReason::NoTextEvidence];
        }
        Ok(range)
    }
}

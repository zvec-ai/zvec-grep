//! Page scoring text from already loaded windows. No whole-file reads.

use std::collections::{BTreeMap, BTreeSet};

use super::pipeline::SearchHit;
use crate::{
    EngineError, EngineResult,
    domain::{Content, FileId},
};

pub(super) fn collect<'a>(
    hits: impl Iterator<Item = &'a SearchHit>,
    pages: &BTreeSet<(FileId, u32)>,
) -> EngineResult<BTreeMap<(FileId, u32), String>> {
    let mut parts: BTreeMap<_, Vec<_>> = pages.iter().map(|&key| (key, Vec::new())).collect();
    for hit in hits {
        let entity = &hit.entity;
        let (Some(map), Content::Text(text)) = (entity.source_map(), entity.content()) else {
            continue;
        };
        for part in &map.parts {
            if let Some(page) = parts.get_mut(&(entity.file_id(), part.block.page)) {
                // Entity construction validates the UTF-8 boundaries and origin.
                page.push((
                    map.markdown_start + part.range.start,
                    &text[part.range.clone()],
                ));
            }
        }
    }
    parts
        .into_iter()
        .map(|(key, ranges)| Ok((key, merge(ranges)?)))
        .collect()
}

fn merge(mut ranges: Vec<(usize, &str)>) -> EngineResult<String> {
    ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut text = String::new();
    let mut end = 0_usize;
    for (start, part) in ranges {
        // Compress gaps without joining words. Sorted starts ensure any overlap
        // lies in the last contiguous span, whose byte offsets remain exact.
        if start > end && !text.is_empty() {
            text.push(' ');
        }
        let back = end.saturating_sub(start);
        let offset = text.len() - back;
        let suffix = text
            .get(offset..offset + back.min(part.len()))
            .and_then(|shared| part.strip_prefix(shared))
            .ok_or_else(|| EngineError::storage_failure("conflicting PDF window overlap"))?;
        text.push_str(suffix);
        end = end.max(start + part.len());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::merge;

    #[test]
    fn each_source_byte_counts_once_even_with_nested_and_out_of_order_windows() {
        let parts = vec![
            (12, "猫cd"),
            (10, "ab猫"),
            (12, "猫"),
            (30, "ab"),
            (32, "猫"),
        ];
        assert_eq!(merge(parts).expect("consistent windows"), "ab猫cd ab猫");
        assert_eq!(merge(Vec::new()).expect("empty page"), "");
    }

    #[test]
    fn conflicting_overlap_is_not_new_evidence() {
        assert!(merge(vec![(0, "ab猫"), (2, "鱼")]).is_err());
    }
}

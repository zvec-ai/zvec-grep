//! Bound each candidate while it is available, then share the budget in result order.
use crate::{
    api::definitions::{DefinitionMatch, DefinitionPreview, DefinitionSource},
    domain::Content,
};

const SHORT_LINES: usize = 24;
const SHORT_BYTES: usize = 3 * 1024;
const FULL_BYTES: usize = 16 * 1024;

pub(super) fn capture<I>(
    mode: DefinitionPreview,
    declaration: bool,
    content: &Content<I>,
) -> Option<DefinitionSource> {
    let (Content::Code(text) | Content::Text(text)) = content else {
        return None;
    };
    let clipped = match mode {
        DefinitionPreview::None => return None,
        DefinitionPreview::Short if declaration => return None,
        DefinitionPreview::Short => clip(text, 1),
        DefinitionPreview::Full => (text.len() > FULL_BYTES).then_some(DefinitionSource::Omitted),
    };
    Some(clipped.unwrap_or_else(|| DefinitionSource::Complete(text.clone())))
}

fn clip(text: &str, count: usize) -> Option<DefinitionSource> {
    let mut end = 0;
    for line in text.split_inclusive('\n').take(SHORT_LINES / count) {
        if end + line.len() > SHORT_BYTES / count {
            break;
        }
        end += line.len();
    }
    if end == text.len() {
        None
    } else if end == 0 {
        Some(DefinitionSource::Omitted)
    } else {
        Some(DefinitionSource::Truncated(text[..end].to_owned()))
    }
}

pub(super) fn apply_budget(matches: &mut [DefinitionMatch], mode: DefinitionPreview) {
    match mode {
        DefinitionPreview::None => {}
        DefinitionPreview::Short => {
            // Declarations always sort after definitions.
            let [first, second, rest @ ..] = matches else {
                return;
            };
            if second.declaration {
                return;
            }
            for item in [first, second] {
                if let Some(DefinitionSource::Complete(text) | DefinitionSource::Truncated(text)) =
                    &item.source
                    && let Some(clipped) = clip(text, 2)
                {
                    item.source = Some(clipped);
                }
            }
            for item in rest {
                item.source = None;
            }
        }
        DefinitionPreview::Full => {
            let mut remaining = FULL_BYTES;
            for item in matches {
                if let Some(DefinitionSource::Complete(text)) = &item.source {
                    if text.len() <= remaining {
                        remaining -= text.len();
                    } else {
                        item.source = Some(DefinitionSource::Omitted);
                    }
                }
            }
        }
    }
}

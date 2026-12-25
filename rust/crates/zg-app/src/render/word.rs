//! Word coordinates for CLI previews and page evidence shared with MCP.

use std::io::{self, Write};

use zg_engine::api::context::result::{
    ContentRange, ContextItem, EntityMetadata, WordLocationPart, WordMetadata, WordUnitKind,
};

use crate::theme::{StatusTheme, clean};

use super::format_page_numbers_compact;

/// A section may start with its own heading and a blank paragraph separator.
pub(super) fn repeated_heading_lines(item: &ContextItem) -> usize {
    let Some(EntityMetadata::Word(word)) = &item.metadata else {
        return 0;
    };
    if word.unit_kind != WordUnitKind::Section || !matches!(item.range, ContentRange::Word { .. }) {
        return 0;
    }
    let Some(heading) = word
        .heading
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        return 0;
    };
    let mut lines = item.content.lines();
    if lines.next().map(str::trim) != Some(heading) {
        return 0;
    }
    1 + usize::from(lines.next().is_some_and(|line| line.trim().is_empty()))
}

pub(super) enum PageLabel {
    Verified(String),
    Approximate(String),
}

pub(super) fn page_label(word: Option<&WordMetadata>, range: &ContentRange) -> Option<PageLabel> {
    if let ContentRange::Word {
        verified_pages,
        coarse_evidence_pages,
        ..
    } = range
    {
        if !verified_pages.is_empty() {
            return Some(PageLabel::Verified(format_page_numbers_compact(
                verified_pages,
            )));
        }
        if !coarse_evidence_pages.is_empty() {
            return Some(PageLabel::Approximate(format_page_numbers_compact(
                coarse_evidence_pages,
            )));
        }
    }
    word?
        .approx_page
        .map(|page| PageLabel::Approximate(page.to_string()))
}

fn span((first, last): (u32, u32)) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

fn write_part(writer: &mut impl Write, word: &WordMetadata) -> io::Result<()> {
    let part = word.location_part;
    if part == WordLocationPart::Footnote && word.unit_kind == WordUnitKind::Endnote {
        write!(writer, "endnote")?;
    } else {
        write!(writer, "{}", part.as_str())?;
    }
    match part {
        WordLocationPart::Body => {
            if let Some(paragraphs) = word.body_para_range {
                write!(writer, " paragraphs={}", span(paragraphs))?;
            }
        }
        WordLocationPart::Table => {
            if let Some(index) = word.body_table_index {
                write!(writer, " index={index}")?;
            }
            if let Some(rows) = word.table_row_range {
                write!(writer, " rows={}", span(rows))?;
            }
        }
        WordLocationPart::Comment => {
            if let Some(author) = word
                .author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                write!(writer, " author={author:?}")?;
            }
        }
        WordLocationPart::Footnote => {
            if let Some(id) = word.note_id {
                write!(writer, " id={id}")?;
            }
        }
        WordLocationPart::Header | WordLocationPart::Footer | WordLocationPart::Textbox => {}
    }
    Ok(())
}

pub(crate) fn write_fields(
    writer: &mut impl Write,
    item: &ContextItem,
    range: &ContentRange,
    theme: StatusTheme,
) -> io::Result<()> {
    let word = match &item.metadata {
        Some(EntityMetadata::Word(word)) => Some(word),
        _ => None,
    };
    if let Some(section) = word.and_then(WordMetadata::section_path) {
        writeln!(
            writer,
            "  {} {}",
            theme.metadata_label("section:"),
            clean(&section).replace(['\u{2028}', '\u{2029}'], " ")
        )?;
    }
    write!(writer, "  {} ", theme.metadata_label("location:"))?;
    if let Some(word) = word {
        write_part(writer, word)?;
    } else {
        write!(writer, "body")?;
    }
    match page_label(word, range) {
        Some(PageLabel::Verified(pages)) => write!(writer, " page={pages}")?,
        Some(PageLabel::Approximate(pages)) => write!(writer, " page_approx={pages}")?,
        None => {}
    }
    writeln!(writer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_table_without_a_body_ordinal_does_not_expose_its_internal_id() {
        let word = WordMetadata {
            location_part: WordLocationPart::Table,
            table_id: Some(0),
            table_row_range: Some((1, 2)),
            ..WordMetadata::default()
        };
        let mut output = Vec::new();
        write_part(&mut output, &word).expect("table location");
        assert_eq!(output, b"table rows=1-2");
        assert_eq!(word.location_index().as_deref(), Some("r1-2"));
    }
}

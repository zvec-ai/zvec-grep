//! Footnote (`word/footnotes.xml`) and endnote (`word/endnotes.xml`) extraction.
//!
//! Filters cited notes by `w:type` (skipping `separator`, `continuationSeparator`,
//! and `continuationNotice`). Never filters by `id <= 0` so valid `type="normal"` footnotes
//! with `id="0"` or negative IDs are preserved with their own per-part `.rels` resolution.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use quick_xml::events::Event;

use crate::docx::body::{StoryContext, parse_story_blocks_with_mc};
use crate::docx::{WordBlock, WordNote};
use crate::error::Result;
use crate::opc::rels::PartRelationships;
use crate::xml::{
    McAction, McSnapshot, OoxmlNs, XmlBudget, XmlContext, attr_val, new_ns_reader,
    next_resolved_event, read_attrs,
};

struct ActiveNote {
    id: i64,
    start_depth: usize,
    inner_start_byte: usize,
    active_xmlns: HashMap<String, String>,
    mc_snapshot: McSnapshot,
}

/// Collect references after revision resolution, before note media can be registered.
pub(super) fn collect_citations(blocks: &[WordBlock], cited: &mut HashSet<(bool, i64)>) {
    for block in blocks {
        match block {
            WordBlock::Paragraph(p) => {
                cited.extend(p.footnote_refs.iter().map(|r| (false, r.id)));
                cited.extend(p.endnote_refs.iter().map(|r| (true, r.id)));
            }
            WordBlock::TextBox { blocks, .. } => collect_citations(blocks, cited),
            WordBlock::Table(table) => {
                for cell in table.rows.iter().flat_map(|row| &row.cells) {
                    collect_citations(&cell.blocks, cited);
                }
            }
            WordBlock::Formula(_) => {}
        }
    }
}

/// Parse `word/footnotes.xml` or `word/endnotes.xml` using its own part-level relationships.
pub fn parse_notes_part(
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    is_endnote: bool,
    cited: &HashSet<(bool, i64), impl std::hash::BuildHasher>,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
) -> Result<Vec<WordNote>> {
    let target_tag = if is_endnote { "endnote" } else { "footnote" };
    let mut reader = new_ns_reader(xml);
    let mut ctx = XmlContext::default();
    let mut notes = Vec::new();

    // Locate each normal `<w:footnote>` / `<w:endnote>` byte span and snapshot active xmlns + MC
    // right on `Event::Start` (BEFORE `Event::End` pops local `xmlns:*` declarations on the note
    // element — closes D13/D24!).
    let mut cur_note: Option<ActiveNote> = None;

    loop {
        let pos_before = usize::try_from(reader.buffer_position()).unwrap_or(0);
        let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
        let pos_after = usize::try_from(reader.buffer_position()).unwrap_or(0);

        match ev {
            Event::Start(ref e) => {
                let action = ctx.on_element(&reader, e, false, part, budget)?;
                if action != McAction::Process || cur_note.is_some() {
                    continue;
                }
                if ns != OoxmlNs::Word {
                    continue;
                }
                let local_name = e.local_name();
                let local = local_name.as_ref();
                if local == target_tag {
                    let attrs = read_attrs(&reader, e, part, budget)?;
                    let note_type = attr_val(&attrs, OoxmlNs::Word, "type", true);
                    let is_separator = note_type.is_some_and(|t| {
                        matches!(
                            t,
                            "separator" | "continuationSeparator" | "continuationNotice"
                        )
                    });
                    if !is_separator
                        && let Some(id) = attr_val(&attrs, OoxmlNs::Word, "id", true)
                            .and_then(|s| s.trim().parse::<i64>().ok())
                        && cited.contains(&(is_endnote, id))
                    {
                        cur_note = Some(ActiveNote {
                            id,
                            start_depth: ctx.depth(),
                            inner_start_byte: pos_after,
                            active_xmlns: ctx.active_xmlns(),
                            mc_snapshot: ctx.mc_snapshot(),
                        });
                    }
                }
            }
            Event::Empty(ref e) => {
                let _ = ctx.on_element(&reader, e, true, part, budget)?;
            }
            Event::End(_) => {
                let ending_depth = ctx.depth();
                let _ = ctx.on_end();
                if cur_note
                    .as_ref()
                    .is_some_and(|n| ending_depth == n.start_depth)
                    && let Some(note) = cur_note.take()
                    && pos_before >= note.inner_start_byte
                    && pos_before <= xml.len()
                {
                    let inner = &xml[note.inner_start_byte..pos_before];
                    let wrapped = wrap_with_active_xmlns(inner, &note.active_xmlns);
                    let blocks = parse_story_blocks_with_mc(
                        &wrapped,
                        part,
                        part_rels,
                        budget,
                        story_ctx,
                        false,
                        true,
                        note.mc_snapshot,
                    )?;
                    if !blocks.is_empty() {
                        notes.push(WordNote {
                            id: note.id,
                            is_endnote,
                            blocks,
                        });
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(notes)
}

fn wrap_with_active_xmlns(inner: &str, active_xmlns: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = active_xmlns.keys().collect();
    keys.sort();
    let mut decls = String::new();
    for k in keys {
        if let Some(uri) = active_xmlns.get(k) {
            let escaped = escape_xml_attr(uri);
            if k.is_empty() {
                let _ = write!(decls, " xmlns=\"{escaped}\"");
            } else {
                let _ = write!(decls, " xmlns:{k}=\"{escaped}\"");
            }
        }
    }
    format!("<zgNoteWrap{decls}>{inner}</zgNoteWrap>")
}

fn escape_xml_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

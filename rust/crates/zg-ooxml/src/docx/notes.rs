//! Footnote (`word/footnotes.xml`) and endnote (`word/endnotes.xml`) extraction.
//!
//! Filters notes strictly by `w:type` (skipping ONLY `separator`, `continuationSeparator`,
//! and `continuationNotice`). Never filters by `id <= 0` so valid `type="normal"` footnotes
//! with `id="0"` or negative IDs are preserved with their own per-part `.rels` resolution.

use std::fmt::Write as _;

use quick_xml::events::Event;

use crate::docx::WordNote;
use crate::docx::body::{StoryContext, parse_story_blocks};
use crate::error::Result;
use crate::opc::rels::PartRelationships;
use crate::xml::{
    McAction, OoxmlNs, XmlBudget, XmlContext, attr_val, new_ns_reader, next_resolved_event,
    read_attrs,
};

/// Parse `word/footnotes.xml` or `word/endnotes.xml` using its own part-level relationships.
pub fn parse_notes_part(
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    is_endnote: bool,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
) -> Result<Vec<WordNote>> {
    let target_tag = if is_endnote { "endnote" } else { "footnote" };
    let mut reader = new_ns_reader(xml);
    let mut ctx = XmlContext::default();
    let mut notes = Vec::new();

    // Locate each normal `<w:footnote>` / `<w:endnote>` byte span and delegate its inner XML to `parse_story_blocks`.
    let mut cur_note: Option<(i64, usize, usize)> = None; // (id, start_depth, inner_start_byte)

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
                        {
                            cur_note = Some((id, ctx.depth(), pos_after));
                        }
                }
            }
            Event::Empty(ref e) => {
                let _ = ctx.on_element(&reader, e, true, part, budget)?;
            }
            Event::End(_) => {
                let ending_depth = ctx.depth();
                let _ = ctx.on_end();
                if let Some((id, note_depth, inner_start)) = cur_note
                    && ending_depth == note_depth {
                        cur_note = None;
                        if pos_before >= inner_start && pos_before <= xml.len() {
                            let inner = &xml[inner_start..pos_before];
                            let wrapped = wrap_with_active_xmlns(inner, &ctx.active_xmlns());
                            let blocks = parse_story_blocks(
                                &wrapped,
                                part,
                                part_rels,
                                budget,
                                story_ctx,
                                false,
                                true,
                            )?;
                            if !blocks.is_empty() {
                                notes.push(WordNote {
                                    id,
                                    is_endnote,
                                    blocks,
                                });
                            }
                        }
                    }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(notes)
}

fn wrap_with_active_xmlns(
    inner: &str,
    active_xmlns: &std::collections::HashMap<String, String>,
) -> String {
    let mut keys: Vec<&String> = active_xmlns.keys().collect();
    keys.sort();
    let mut decls = String::new();
    for k in keys {
        if let Some(uri) = active_xmlns.get(k) {
            if k.is_empty() {
                let _ = write!(decls, " xmlns=\"{uri}\"");
            } else {
                let _ = write!(decls, " xmlns:{k}=\"{uri}\"");
            }
        }
    }
    format!("<zgNoteWrap{decls}>{inner}</zgNoteWrap>")
}

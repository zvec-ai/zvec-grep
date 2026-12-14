//! Single canonical block-ID traversal for Word documents (D27).
//!
//! Both pagination alignment (`paginator.rs`) and canonical document assembly (`word/mod.rs`)
//! consume block identities assigned by [`collect_canonical_leaves`], guaranteeing that
//! paragraphs, non-merged table cells, nested tables, textboxes, display formulas, footnotes,
//! and endnotes NEVER drift in block-ID assignment.

use zg_ooxml::{WordBlock, WordDocument, WordFormulaBlock, WordParagraph};

/// Kind of canonical leaf node encountered during deterministic document traversal.
#[derive(Clone, Copy, Debug)]
pub(super) enum CanonicalLeafKind<'a> {
    Paragraph(&'a WordParagraph),
    Formula(&'a WordFormulaBlock),
}

/// One deterministically numbered leaf in a [`WordDocument`].
#[derive(Clone, Copy, Debug)]
pub(super) struct CanonicalLeaf<'a> {
    pub block_id: u32,
    pub is_floating: bool,
    pub is_main_flow: bool,
    pub kind: CanonicalLeafKind<'a>,
}

/// Perform the single canonical depth-first walk of a [`WordDocument`]:
/// main `blocks`, then `footnotes`, then `endnotes`, skipping merged continuation table cells.
pub(super) fn collect_canonical_leaves(doc: &WordDocument) -> Vec<CanonicalLeaf<'_>> {
    fn visit<'a>(
        blocks: &'a [WordBlock],
        is_floating: bool,
        is_main_flow: bool,
        next_block_id: &mut u32,
        out: &mut Vec<CanonicalLeaf<'a>>,
    ) {
        for block in blocks {
            match block {
                WordBlock::Paragraph(p) => {
                    let block_id = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    out.push(CanonicalLeaf {
                        block_id,
                        is_floating,
                        is_main_flow,
                        kind: CanonicalLeafKind::Paragraph(p),
                    });
                }
                WordBlock::Table(t) => {
                    for row in &t.rows {
                        for cell in &row.cells {
                            if cell.merged_master.is_none() {
                                visit(
                                    &cell.blocks,
                                    is_floating,
                                    is_main_flow,
                                    next_block_id,
                                    out,
                                );
                            }
                        }
                    }
                }
                WordBlock::Formula(f) => {
                    let block_id = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    out.push(CanonicalLeaf {
                        block_id,
                        is_floating: false,
                        is_main_flow,
                        kind: CanonicalLeafKind::Formula(f),
                    });
                }
                WordBlock::TextBox {
                    blocks: inner,
                    is_floating: tbx_floating,
                } => {
                    visit(
                        inner,
                        is_floating || *tbx_floating,
                        false,
                        next_block_id,
                        out,
                    );
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut next_block_id = 1u32;
    visit(&doc.blocks, false, true, &mut next_block_id, &mut out);
    for note in doc.footnotes.iter().chain(doc.endnotes.iter()) {
        visit(&note.blocks, false, false, &mut next_block_id, &mut out);
    }
    out
}

/// Lockstep cursor over [`collect_canonical_leaves`] consumed during canonical text assembly
/// so `word/mod.rs` and `paginator.rs` are guaranteed to observe identical block IDs (D27).
pub(super) struct CanonicalBlockCursor<'a> {
    leaves: Vec<CanonicalLeaf<'a>>,
    cursor: usize,
}

impl<'a> CanonicalBlockCursor<'a> {
    pub(super) fn new(doc: &'a WordDocument) -> Self {
        Self {
            leaves: collect_canonical_leaves(doc),
            cursor: 0,
        }
    }

    pub(super) fn next_paragraph_id(&mut self, expected: &WordParagraph) -> u32 {
        let leaf = self
            .leaves
            .get(self.cursor)
            .expect("canonical block cursor exhausted on paragraph");
        self.cursor += 1;
        debug_assert!(
            matches!(leaf.kind, CanonicalLeafKind::Paragraph(p) if p.text == expected.text),
            "canonical Word traversal drift detected at block_id {}",
            leaf.block_id
        );
        leaf.block_id
    }

    pub(super) fn next_formula_id(&mut self, expected: &WordFormulaBlock) -> u32 {
        let leaf = self
            .leaves
            .get(self.cursor)
            .expect("canonical block cursor exhausted on formula");
        self.cursor += 1;
        debug_assert!(
            matches!(leaf.kind, CanonicalLeafKind::Formula(f) if f.occurrence_id == expected.occurrence_id),
            "canonical Word traversal drift detected at block_id {}",
            leaf.block_id
        );
        leaf.block_id
    }
}

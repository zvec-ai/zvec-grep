//! Structured Word table model and logical grid resolver.
//!
//! Preserves:
//! - Contiguous-from-row-0 logical `<w:tblHeader/>` header rows
//! - `<w:gridBefore>`, `<w:gridAfter>`, `<w:gridSpan>`, `<w:vMerge>` (`restart` / `continue`)
//! - Resolved `(row_index, col_index, row_span, col_span)` and merge-master coordinates
//! - Multi-paragraph cells and nested child tables linked to their parent cell
//! - Cumulative cell-count budget (`max_table_cells`)

use serde::{Deserialize, Serialize};

use crate::docx::WordBlock;
use crate::error::{OoxmlError, Result};

/// Vertical merge marker parsed from `<w:tcPr>/<w:vMerge>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VMerge {
    Restart,
    Continue,
}

/// Raw parsed table cell prior to logical grid coordinate resolution.
#[derive(Debug, Clone)]
pub struct RawTableCell {
    pub grid_span: u32,
    pub v_merge: Option<VMerge>,
    pub blocks: Vec<WordBlock>,
}

/// Raw parsed table row prior to logical grid coordinate resolution.
#[derive(Debug, Clone)]
pub struct RawTableRow {
    pub is_header: bool,
    pub is_deleted: bool,
    pub grid_before: u32,
    pub grid_after: u32,
    pub cells: Vec<RawTableCell>,
}

/// Resolved structured table cell with exact logical grid coordinates and spans.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordTableCell {
    /// Zero-based logical row index within this table.
    pub row_index: u32,
    /// Zero-based logical column index (accounting for `gridBefore` and preceding `gridSpan`).
    pub col_index: u32,
    /// Number of logical rows spanned by this cell (`>= 1` on merge master, `0` on `vMerge` continuation).
    pub row_span: u32,
    /// Number of logical columns spanned by this cell (`gridSpan`, `>= 1`).
    pub col_span: u32,
    /// If this cell is a vertical-merge continuation, points to `(master_row, master_col)`.
    pub merged_master: Option<(u32, u32)>,
    /// Ordered paragraphs and nested tables inside this cell.
    pub blocks: Vec<WordBlock>,
}

/// Resolved table row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordTableRow {
    /// Zero-based row index (after excluding `<w:trPr>/<w:del/>` deleted rows).
    pub row_index: u32,
    /// True ONLY for rows belonging to the contiguous `<w:tblHeader/>` block starting at row 0.
    pub is_logical_header: bool,
    /// Leading skipped grid columns (`<w:gridBefore>`).
    pub grid_before: u32,
    /// Trailing skipped grid columns (`<w:gridAfter>`).
    pub grid_after: u32,
    /// Resolved cells in this row.
    pub cells: Vec<WordTableCell>,
}

/// Persisted structured Word table IR (`WordTable`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordTable {
    /// Deterministic table ID within the document (0-based in traversal order).
    pub table_id: u32,
    /// One-based ordinal among direct `<w:tbl>` children of `word/document.xml <w:body>`,
    /// aligned with `python-docx` (`doc.tables[body_table_index - 1]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_table_index: Option<u32>,
    /// One-based cached page at the start of this table, populated only when the document
    /// contains `<w:lastRenderedPageBreak/>` markers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_page: Option<u32>,
    /// Total logical column count (`max(tblGrid, row widths)`).
    pub col_count: u32,
    /// Number of leading contiguous logical header rows (`tblHeader` starting at row 0).
    pub logical_header_rows: u32,
    /// Optional parent `(table_id, row_index, col_index)` when nested inside another table cell.
    pub parent_cell: Option<(u32, u32, u32)>,
    /// Effective table rows (deleted rows excluded).
    pub rows: Vec<WordTableRow>,
}

/// Resolve raw rows into a fully coordinated [`WordTable`], enforcing `max_logical_cols`
/// BEFORE resizing column merge state so pathological `gridBefore`/`gridSpan` cannot allocate
/// unbounded vectors (D07).
#[allow(clippy::too_many_lines)]
pub fn finalize_table(
    table_id: u32,
    declared_grid_cols: u32,
    parent_cell: Option<(u32, u32, u32)>,
    raw_rows: Vec<RawTableRow>,
    max_table_cells: usize,
) -> Result<WordTable> {
    // 1. Drop `<w:trPr>/<w:del/>` rows.
    let active_rows: Vec<RawTableRow> = raw_rows.into_iter().filter(|r| !r.is_deleted).collect();

    // 2. Contiguous-from-row-0 logical `<w:tblHeader/>` rule (ECMA-376 §17.4.49).
    let mut header_contiguous = true;
    let mut logical_header_rows = 0u32;
    let mut col_count = declared_grid_cols;
    let mut rows: Vec<WordTableRow> = Vec::with_capacity(active_rows.len());

    // Track active vertical-merge master per logical column: `col -> (master_row_idx, master_cell_vec_idx)`.
    let mut active_vmerge: Vec<Option<(usize, usize)>> = Vec::new();

    for (r_idx, raw_row) in active_rows.into_iter().enumerate() {
        let is_logical_header = if header_contiguous && raw_row.is_header {
            logical_header_rows = logical_header_rows.saturating_add(1);
            true
        } else {
            header_contiguous = false;
            false
        };

        let mut col_cursor = raw_row.grid_before;
        if usize::try_from(col_cursor).unwrap_or(usize::MAX) > max_table_cells {
            return Err(OoxmlError::BudgetExceeded {
                kind: "table_cells",
                limit: max_table_cells as u64,
                observed: u64::from(col_cursor),
            });
        }
        let mut resolved_cells: Vec<WordTableCell> = Vec::with_capacity(raw_row.cells.len());

        // Clear vMerge slots skipped by `gridBefore`.
        for c in 0..usize::try_from(raw_row.grid_before).unwrap_or(0) {
            if c < active_vmerge.len() {
                active_vmerge[c] = None;
            }
        }

        for raw_cell in raw_row.cells {
            let span = raw_cell.grid_span.max(1);
            let col_start = col_cursor;
            let col_end = col_cursor.saturating_add(span);
            let col_end_usize = usize::try_from(col_end).unwrap_or(usize::MAX);
            if col_end_usize > max_table_cells {
                return Err(OoxmlError::BudgetExceeded {
                    kind: "table_cells",
                    limit: max_table_cells as u64,
                    observed: u64::from(col_end),
                });
            }
            if active_vmerge.len() < col_end_usize {
                active_vmerge.resize(col_end_usize, None);
            }

            let cell_vec_idx = resolved_cells.len();
            let col_start_usize = usize::try_from(col_start).unwrap_or(0);

            let (row_span, merged_master) = match raw_cell.v_merge {
                Some(VMerge::Continue) => {
                    if let Some((m_row, m_cell_idx)) = active_vmerge[col_start_usize] {
                        if let Some(master_cell) = rows
                            .get_mut(m_row)
                            .and_then(|r| r.cells.get_mut(m_cell_idx))
                        {
                            master_cell.row_span = master_cell.row_span.saturating_add(1);
                            (0, Some((master_cell.row_index, master_cell.col_index)))
                        } else {
                            (1, None)
                        }
                    } else {
                        // Orphan continuation without preceding restart: treat as standalone row_span=1.
                        (1, None)
                    }
                }
                Some(VMerge::Restart) => {
                    for slot in &mut active_vmerge[col_start_usize..col_end_usize] {
                        *slot = Some((r_idx, cell_vec_idx));
                    }
                    (1, None)
                }
                None => {
                    for slot in &mut active_vmerge[col_start_usize..col_end_usize] {
                        *slot = None;
                    }
                    (1, None)
                }
            };

            let mut blocks = raw_cell.blocks;
            let row_u32 = u32::try_from(r_idx).unwrap_or(u32::MAX);
            // Annotate any direct nested tables with this parent cell's exact resolved coordinates.
            for blk in &mut blocks {
                if let WordBlock::Table(nested) = blk {
                    nested.parent_cell = Some((table_id, row_u32, col_start));
                }
            }

            resolved_cells.push(WordTableCell {
                row_index: row_u32,
                col_index: col_start,
                row_span,
                col_span: span,
                merged_master,
                blocks,
            });
            col_cursor = col_end;
        }

        let row_total_cols = col_cursor.saturating_add(raw_row.grid_after);
        col_count = col_count.max(row_total_cols);

        // Clear trailing vMerge slots beyond this row's cells.
        let cursor_usize = usize::try_from(col_cursor).unwrap_or(0);
        for slot in active_vmerge.iter_mut().skip(cursor_usize) {
            *slot = None;
        }

        rows.push(WordTableRow {
            row_index: u32::try_from(r_idx).unwrap_or(u32::MAX),
            is_logical_header,
            grid_before: raw_row.grid_before,
            grid_after: raw_row.grid_after,
            cells: resolved_cells,
        });
    }

    Ok(WordTable {
        table_id,
        body_table_index: None,
        cached_page: None,
        col_count,
        logical_header_rows,
        parent_cell,
        rows,
    })
}

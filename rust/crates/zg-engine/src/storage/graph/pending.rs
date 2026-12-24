use super::{
    Error, PendingRefPage, Resolution, ResolutionStats, Result, SqliteGraphStorage,
    StoredPendingRef, decode_enum, decode_metadata, nonempty,
};
use crate::domain::{EdgeProvenance, GraphEdgeKind, PendingRef, PendingRefStatus};
use rusqlite::{Row, TransactionBehavior, params, params_from_iter};

/// Maximum references per page, excluding the one-row pagination lookahead.
pub(super) const MAX_PENDING_PAGE_SIZE: usize = 1024;

const SELECT_REF: &str = "SELECT id, file_id, source, reference_name, receiver_name, kind, arity, line, col, metadata, candidates, language, name_tail FROM edges";

impl SqliteGraphStorage {
    /// Fetch current pending rows for writeback validation, without scanning the queue.
    pub(crate) fn get_pending_refs(&self, ids: &[i64]) -> Result<Vec<StoredPendingRef>> {
        let mut refs = Vec::new();
        for batch in ids.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let mut statement = self.connection.prepare(&format!(
                "{SELECT_REF} WHERE status = 'pending' AND id IN ({placeholders})"
            ))?;
            refs.extend(
                statement
                    .query_map(params_from_iter(batch), ref_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        Ok(refs)
    }

    /// Lists only pending refs using keyset pagination; no snapshot spans pages.
    /// Restart with cursor 0 after file mutations.
    /// Keep Declares rows in the page even though the resolver defers them:
    /// filtering them here changes writeback boundaries, and receiver rules
    /// can observe inheritance resolved by earlier pages. Removing them needs
    /// a resolver whose dependency reads no longer depend on those boundaries.
    /// Limit must be positive and at most [`MAX_PENDING_PAGE_SIZE`].
    /// # Errors
    /// Rejects invalid limits/cursors and malformed stored rows or SQLite errors.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn list_pending_refs(&self, limit: usize, cursor: i64) -> Result<PendingRefPage> {
        if !(1..=MAX_PENDING_PAGE_SIZE).contains(&limit) || cursor < 0 {
            return Err(Error::InvalidInput(
                "pending query requires limit 1..1024 and nonnegative cursor",
            ));
        }
        let mut statement = self.connection.prepare(&format!(
            "{SELECT_REF} WHERE status = 'pending' AND id > ? ORDER BY id LIMIT ?"
        ))?;
        let mut refs: Vec<_> = statement
            .query_map(params![cursor, limit + 1], ref_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let more = refs.len() > limit;
        refs.truncate(limit);
        let next_cursor = if more {
            refs.last().map(|reference| reference.id)
        } else {
            None
        };
        Ok(PendingRefPage { refs, next_cursor })
    }

    /// Lists pending refs of one edge kind using keyset pagination over
    /// `edges_pending_kind_id`, letting phased resolution settle imports and
    /// inheritance without scanning pending calls.
    ///
    /// # Errors
    /// Rejects invalid limits/cursors and malformed stored rows or SQLite errors.
    pub(crate) fn list_pending_refs_by_kind(
        &self,
        kind: GraphEdgeKind,
        limit: usize,
        cursor: i64,
    ) -> Result<PendingRefPage> {
        if !(1..=MAX_PENDING_PAGE_SIZE).contains(&limit) || cursor < 0 {
            return Err(Error::InvalidInput(
                "pending query requires limit 1..1024 and nonnegative cursor",
            ));
        }
        let mut statement = self.connection.prepare(&format!(
            "{SELECT_REF} WHERE status = 'pending' AND kind = ?1 AND id > ?2 ORDER BY id LIMIT ?3"
        ))?;
        let mut refs: Vec<_> = statement
            .query_map(params![kind.as_str(), cursor, limit + 1], ref_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let more = refs.len() > limit;
        refs.truncate(limit);
        let next_cursor = if more {
            refs.last().map(|reference| reference.id)
        } else {
            None
        };
        Ok(PendingRefPage { refs, next_cursor })
    }

    /// Lists remaining pending refs outside the dependency phases (`imports`,
    /// `extends`, `implements`) using keyset pagination over `edges_pending_id`.
    ///
    /// # Errors
    /// Rejects invalid limits/cursors and malformed stored rows or SQLite errors.
    pub(crate) fn list_pending_refs_excluding_dependency_kinds(
        &self,
        limit: usize,
        cursor: i64,
    ) -> Result<PendingRefPage> {
        if !(1..=MAX_PENDING_PAGE_SIZE).contains(&limit) || cursor < 0 {
            return Err(Error::InvalidInput(
                "pending query requires limit 1..1024 and nonnegative cursor",
            ));
        }
        let mut statement = self.connection.prepare(&format!(
            "{SELECT_REF} WHERE status = 'pending' AND kind NOT IN ('imports', 'extends', 'implements') AND id > ?1 ORDER BY id LIMIT ?2"
        ))?;
        let mut refs: Vec<_> = statement
            .query_map(params![cursor, limit + 1], ref_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let more = refs.len() > limit;
        refs.truncate(limit);
        let next_cursor = if more {
            refs.last().map(|reference| reference.id)
        } else {
            None
        };
        Ok(PendingRefPage { refs, next_cursor })
    }

    /// Atomically applies proposals for existing pending refs, skipping missing
    /// or already resolved refs. The caller must serialize the entire read,
    /// resolution and writeback cycle with workspace writes/deletions.
    /// Validate targets in zvec before writeback. Row IDs alone cannot detect
    /// outdated proposals for references that were resolved and then invalidated.
    /// # Errors
    /// Rejects invalid proposals and SQLite failures; the entire batch rolls back.
    pub(crate) fn apply_resolutions(
        &mut self,
        resolutions: &[Resolution],
    ) -> Result<ResolutionStats> {
        for resolution in resolutions {
            nonempty(&resolution.target_id)?;
            if resolution.ref_id < 1 || resolution.provenance == EdgeProvenance::FileLocal {
                return Err(Error::InvalidInput(
                    "resolution requires a positive ref ID and cross-file provenance",
                ));
            }
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stats = ResolutionStats::default();
        {
            let mut update = tx.prepare(
                "UPDATE edges SET target = ?, provenance = ?, status = 'resolved'
                 WHERE id = ? AND status = 'pending'",
            )?;
            for resolution in resolutions {
                let changed = update.execute(params![
                    resolution.target_id,
                    resolution.provenance.as_str(),
                    resolution.ref_id,
                ])?;
                if changed == 0 {
                    stats.stale += 1;
                } else {
                    stats.resolved += 1;
                }
            }
        }
        tx.commit()?;
        Ok(stats)
    }

    /// Atomically records ambiguity candidates for still-pending refs. The
    /// candidates are evidence for later sweeps: a name that stays ambiguous
    /// keeps the rows that explain why, and invalidation clears them.
    ///
    /// # Errors
    /// Rejects invalid proposals and SQLite failures; the entire batch rolls back.
    pub(crate) fn record_candidates(&mut self, entries: &[(i64, &[String])]) -> Result<usize> {
        if entries.iter().any(|(ref_id, _)| *ref_id < 1) {
            return Err(Error::InvalidInput(
                "candidate records require a positive ref ID",
            ));
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut recorded = 0;
        {
            let mut update =
                tx.prepare("UPDATE edges SET candidates = ? WHERE id = ? AND status = 'pending'")?;
            for (ref_id, candidates) in entries {
                let payload = serde_json::to_string(candidates)?;
                recorded += update.execute(params![payload, ref_id])?;
            }
        }
        tx.commit()?;
        Ok(recorded)
    }

    /// Atomically terminates pending references whose specifier cannot
    /// address any workspace module. Failed rows drop out of the queue until
    /// the owning file is rewritten or a later pass requeues them because the
    /// evidence behind them changed; they carry no target, so endpoint
    /// invalidation alone never revives them. The same caller serialization as
    /// `apply_resolutions` applies.
    ///
    /// # Errors
    /// Rejects invalid proposals and SQLite failures; the entire batch rolls back.
    pub(crate) fn apply_failures(&mut self, ref_ids: &[i64]) -> Result<usize> {
        if ref_ids.iter().any(|ref_id| *ref_id < 1) {
            return Err(Error::InvalidInput("failures require a positive ref ID"));
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut failed = 0;
        {
            let mut update = tx.prepare(
                "UPDATE edges SET status = 'failed', candidates = NULL
                 WHERE id = ? AND status = 'pending'",
            )?;
            for ref_id in ref_ids {
                failed += update.execute(params![ref_id])?;
            }
        }
        tx.commit()?;
        Ok(failed)
    }
}

fn ref_from_row(row: &Row<'_>) -> rusqlite::Result<StoredPendingRef> {
    Ok(StoredPendingRef {
        id: row.get(0)?,
        file_id: row.get(1)?,
        reference: PendingRef {
            owner_id: row.get(2)?,
            ref_name: row.get(3)?,
            receiver_name: row.get(4)?,
            ref_kind: decode_enum(row.get(5)?)?,
            arity: row.get(6)?,
            line: row.get(7)?,
            column: row.get(8)?,
            status: PendingRefStatus::Pending,
            metadata: decode_metadata(&row.get::<_, String>(9)?)?,
        },
        candidates: row
            .get::<_, Option<String>>(10)?
            .map(|value| {
                serde_json::from_str(&value).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        language: row.get(11)?,
        name_tail: row.get(12)?,
    })
}

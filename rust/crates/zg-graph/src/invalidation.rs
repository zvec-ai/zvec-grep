use std::collections::{HashMap, HashSet};

use rusqlite::{Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::{Result, SqliteGraphStorage};
use zg_code::domain::{FileGraphResult, GraphEdgeKind};

/// `zg_stale_names.kind` of one symbol name the pass wrote.
const STALE_NAME: i64 = 0;
/// `zg_stale_names.kind` of one structural change. `name` distinguishes the
/// kinds: the table already carried this `kind` when inheritance evidence was
/// added, and a wider `CHECK` would not reach an existing database.
const STALE_STRUCTURE: i64 = 1;
/// A file entered or left the indexed set, which can reorder the module paths
/// an import specifier reads.
const STRUCTURE_PATHS: &str = "";
/// A file joined or left an inheritance chain, which changes the member a
/// receiver call resolves to without changing any name it spells.
const STRUCTURE_HIERARCHY: &str = "hierarchy";

/// Resolver-state key recording that a full resolution sweep finished after
/// the most recent graph mutation or requeue.
pub(super) const SWEEP_COMPLETE_KEY: &str = "sweep_complete";
const SWEEP_WATERMARK_VERSION: u32 = 1;

#[derive(Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
struct SweepWatermark {
    v: u32,
    max_edge_id: i64,
    pending_count: i64,
    max_pending_id: i64,
    files_digest: String,
}

fn current_sweep_watermark(
    connection: &rusqlite::Connection,
    files_digest: &str,
) -> rusqlite::Result<SweepWatermark> {
    let max_edge_id: i64 =
        connection.query_row("SELECT COALESCE(MAX(id), 0) FROM edges", [], |row| {
            row.get(0)
        })?;
    let (pending_count, max_pending_id): (i64, i64) = connection.query_row(
        "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM edges WHERE status = 'pending'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(SweepWatermark {
        v: SWEEP_WATERMARK_VERSION,
        max_edge_id,
        pending_count,
        max_pending_id,
        files_digest: files_digest.to_owned(),
    })
}

/// Name budget for one pass's requeue. A larger recorded set falls back to the
/// blanket requeue, which needs no name list and is the cheaper of the two
/// then.
const MAX_STALE_NAMES: usize = 4096;

impl SqliteGraphStorage {
    /// Records one file write's effect on the workspace-wide sets resolution
    /// reads, inside the caller's transaction.
    ///
    /// Endpoint invalidation in `write_file_graph` only revisits rows whose old
    /// target belonged to the replaced file. Resolution is also a function of
    /// two workspace-wide sets: the module paths an import specifier can name
    /// (`path_variants`), and the entities sharing a name with a reference.
    /// Both change without touching any existing endpoint: a file that starts or
    /// stops being indexed changes the first — a new file, a failed file that
    /// later succeeds, a file whose indexing broke — and one that introduces a
    /// shared name changes the second. The evidence is written with the graph
    /// rows themselves, so a pass that never reaches its sweep still leaves it
    /// for the next one.
    ///
    /// `hierarchy_changed` covers a third input that names cannot express: the
    /// extends/implements chain a receiver call resolves through. Swapping one
    /// file's base class leaves every member call bound through that chain
    /// pointing at the old declaration, and neither the call nor its obsolete
    /// target spells any name the write recorded.
    pub(super) fn record_stale_evidence<'a>(
        tx: &Transaction<'_>,
        paths_changed: bool,
        hierarchy_changed: bool,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut insert =
            tx.prepare("INSERT OR IGNORE INTO zg_stale_names (kind, name) VALUES (?1, ?2)")?;
        if paths_changed {
            insert.execute((STALE_STRUCTURE, STRUCTURE_PATHS))?;
        }
        if hierarchy_changed {
            insert.execute((STALE_STRUCTURE, STRUCTURE_HIERARCHY))?;
        }
        for name in names {
            insert.execute((STALE_NAME, name))?;
        }
        Ok(())
    }

    /// Returns references whose evidence the recorded writes changed to the
    /// pending queue, and consumes the record.
    ///
    /// The resolution sweep only reads `pending` rows, so a resolved reference
    /// never sees a changed candidate set or module path again unless a pass
    /// explicitly requeues it. A path change marks a pass that changed which
    /// paths are indexed, which can reorder the preferred `path_variants` entry
    /// of every import; import-scoped calls follow it because they bind through
    /// the file's resolved imports. The recorded names hold every symbol this
    /// pass wrote, because a second entity of the same name can break a former
    /// unique match. A hierarchy change reaches a third set: member calls whose
    /// declaring scope was chosen by walking extends/implements, which no name
    /// in this pass spells. `overflow` replaces an oversized name set with a
    /// blanket requeue of the same evidence.
    ///
    /// `failed` rows requeue too where a changed set can make their specifier
    /// resolvable. Rows with a NULL `reference_name` are `file_local` edges
    /// resolved during the walk, which never consult these sets and stay
    /// untouched.
    ///
    /// The caller must serialize this pass with file writes, exactly like the
    /// resolution writeback.
    ///
    /// # Errors
    /// Rejects SQLite failures. Consuming the record happens in the same
    /// transaction as the requeue, so a failed attempt keeps the evidence for
    /// the next pass instead of losing the retry intent.
    pub fn requeue_stale_resolutions(&mut self) -> Result<usize> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let recorded: i64 = tx.query_row(
            "SELECT count(*) FROM zg_stale_names WHERE kind = ?1",
            [STALE_NAME],
            |row| row.get(0),
        )?;
        let paths_changed = structure_recorded(&tx, STRUCTURE_PATHS)?;
        let hierarchy_changed = structure_recorded(&tx, STRUCTURE_HIERARCHY)?;
        if recorded == 0 && !paths_changed && !hierarchy_changed {
            return Ok(0);
        }
        let overflow = usize::try_from(recorded).unwrap_or(usize::MAX) > MAX_STALE_NAMES;
        let mut requeued = 0;
        if paths_changed || overflow {
            let predicate = if overflow {
                ""
            } else {
                " AND (kind = 'imports' OR provenance IN ('import_bound', 'import_scoped'))"
            };
            requeued += tx.execute(
                &format!(
                    "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                     WHERE status IN ('resolved', 'failed') AND reference_name IS NOT NULL{predicate}"
                ),
                [],
            )?;
        }
        if hierarchy_changed && !overflow {
            // `bind_nearest_member` stamps every hierarchy-bound member call
            // `file_scoped`. Kotlin also reads the hierarchy for implicit
            // receivers, so its unqualified calls must rejoin the sweep.
            requeued += tx.execute(
                "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                 WHERE status = 'resolved' AND provenance = 'file_scoped'
                   AND (receiver_name IS NOT NULL OR (language = 'kotlin' AND kind = 'calls'))",
                [],
            )?;
        }
        if recorded > 0 && !overflow {
            // Two statements rather than one `OR`, so the name probe seeks the
            // partial index on `name_tail`. SQLite answers an `OR` with a scan
            // of a single index, and the receiver arm has no index to merge.
            // The receiver arm is the rare one: it requeues rows whose entity
            // name only appears as the receiver of a member reference.
            requeued += tx.execute(
                "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                 WHERE status IN ('resolved', 'failed') AND reference_name IS NOT NULL
                   AND name_tail IN (SELECT name FROM zg_stale_names WHERE kind = ?1)",
                [STALE_NAME],
            )?;
            requeued += tx.execute(
                "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                 WHERE status IN ('resolved', 'failed') AND reference_name IS NOT NULL
                   AND receiver_name IN (SELECT name FROM zg_stale_names WHERE kind = ?1)",
                [STALE_NAME],
            )?;
            requeued += requeue_csharp_declared_type_dependents(&tx)?;
            requeued += requeue_kotlin_dependents(&tx)?;
        }
        // Any non-empty stale evidence means at least one graph write occurred
        // (possibly by an older binary that does not clear `sweep_complete`).
        // Always invalidate the completion marker inside the same transaction.
        tx.execute(
            "DELETE FROM zg_resolver_state WHERE key = ?1",
            [SWEEP_COMPLETE_KEY],
        )?;
        tx.execute("DELETE FROM zg_stale_names", [])?;
        tx.commit()?;
        Ok(requeued)
    }

    /// Discards accumulated stale-evidence rows without requeuing edges.
    ///
    /// Used after a full build or rebuild whose edges are already freshly
    /// queued as `pending`, so the first subsequent incremental pass does not
    /// replay the rebuild's entire symbol set as stale.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn clear_stale_resolutions(&mut self) -> Result<()> {
        self.connection.execute("DELETE FROM zg_stale_names", [])?;
        Ok(())
    }

    /// Probe the partial `edges_name_tail` index. A fresh build has only
    /// pending references and file-local edges, so there is nothing to requeue.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn has_completed_references(&self) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM edges
             WHERE reference_name IS NOT NULL AND status IN ('resolved', 'failed'))",
            [],
            |row| row.get(0),
        )?)
    }

    /// Returns whether a complete resolution sweep succeeded for the current
    /// graph edge and canonical file-store watermark (guarding against older
    /// binaries that mutate files or edges without clearing `sweep_complete`).
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn has_completed_sweep_with_files_digest(&self, files_digest: &str) -> Result<bool> {
        let Some(raw) = self.resolver_state(SWEEP_COMPLETE_KEY)? else {
            return Ok(false);
        };
        let Ok(stored) = serde_json::from_str::<SweepWatermark>(&raw) else {
            return Ok(false);
        };
        if stored.v != SWEEP_WATERMARK_VERSION {
            return Ok(false);
        }
        Ok(stored == current_sweep_watermark(&self.connection, files_digest)?)
    }

    /// Returns whether a complete resolution sweep succeeded.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    #[cfg(test)]
    pub fn has_completed_sweep(&self) -> Result<bool> {
        self.has_completed_sweep_with_files_digest("")
    }

    /// Records that a full resolution sweep finished for the current graph
    /// and canonical file-store state, optionally updating or clearing one
    /// companion resolver-state entry (such as external config dependencies)
    /// in the same transaction.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn mark_sweep_complete_with_state(
        &mut self,
        files_digest: &str,
        companion: Option<(&str, Option<&str>)>,
    ) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let watermark = serde_json::to_string(&current_sweep_watermark(&tx, files_digest)?)?;
        tx.execute(
            "INSERT INTO zg_resolver_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SWEEP_COMPLETE_KEY, watermark],
        )?;
        if let Some((key, value)) = companion {
            if let Some(value) = value {
                tx.execute(
                    "INSERT INTO zg_resolver_state (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )?;
            } else {
                tx.execute("DELETE FROM zg_resolver_state WHERE key = ?1", [key])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Records that a full resolution sweep finished for the current graph
    /// state. Any subsequent graph write or requeue clears this marker in the
    /// same transaction.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    #[cfg(test)]
    pub fn mark_sweep_complete(&mut self) -> Result<()> {
        self.mark_sweep_complete_with_state("", None)
    }

    /// Removes the sweep-completion marker so an interrupted sweep always
    /// resumes on the next pass.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn clear_sweep_complete(&mut self) -> Result<()> {
        self.delete_resolver_state(SWEEP_COMPLETE_KEY)
    }

    /// Atomically updates a language layout fingerprint, invalidates
    /// `sweep_complete` (even if all references are already pending), and
    /// optionally requeues previously resolved/failed references for `language`.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn update_language_layout_state(
        &mut self,
        language: &str,
        key: &str,
        value: &str,
        requeue_language: bool,
    ) -> Result<usize> {
        let languages: &[&str] = if requeue_language { &[language] } else { &[] };
        self.requeue_languages_and_update_state(languages, key, Some(value))
    }

    /// Atomically requeues every resolved or failed reference belonging to any
    /// language in `languages`, invalidates `sweep_complete`, and updates or
    /// removes one resolver-state key in the same transaction.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn requeue_languages_and_update_state(
        &mut self,
        languages: &[&str],
        key: &str,
        value: Option<&str>,
    ) -> Result<usize> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut requeued = 0;
        for language in languages {
            requeued += requeue_language_resolutions_tx(&tx, language)?;
        }
        match value {
            Some(value) => {
                tx.execute(
                    "DELETE FROM zg_resolver_state WHERE key = ?1",
                    [SWEEP_COMPLETE_KEY],
                )?;
                tx.execute(
                    "INSERT INTO zg_resolver_state (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )?;
            }
            None => {
                tx.execute(
                    "DELETE FROM zg_resolver_state WHERE key IN (?1, ?2)",
                    [SWEEP_COMPLETE_KEY, key],
                )?;
            }
        }
        tx.commit()?;
        Ok(requeued)
    }

    /// Persists one resolver-owned state value (such as the C# `.csproj`
    /// project layout fingerprint) across incremental passes.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn set_resolver_state(&mut self, key: &str, value: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO zg_resolver_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Removes one resolver-owned state value.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub fn delete_resolver_state(&mut self, key: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM zg_resolver_state WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Requeues every resolved or failed reference belonging to `language`.
    /// Used when an out-of-band build boundary (such as adding or removing a
    /// `.csproj` file) invalidates previously resolved C# edges.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn requeue_language_resolutions(&mut self, language: &str) -> Result<usize> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let requeued = requeue_language_resolutions_tx(&tx, language)?;
        tx.execute(
            "DELETE FROM zg_resolver_state WHERE key = ?1",
            [SWEEP_COMPLETE_KEY],
        )?;
        tx.commit()?;
        Ok(requeued)
    }
}

fn requeue_language_resolutions_tx(tx: &Transaction<'_>, language: &str) -> Result<usize> {
    Ok(tx.execute(
        "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
         WHERE language = ?1 AND status IN ('resolved', 'failed') AND reference_name IS NOT NULL",
        [language],
    )?)
}

/// Requeues resolved/failed C# member calls and aliased constructions whose
/// receiver's declared type, enclosing scope or `using` alias target matches a
/// stale symbol name. Without this, adding a nearer type of the same name that does *not*
/// declare the called method leaves the older edge pointing at the shadowed
/// outer type because neither `name_tail` nor `receiver_name` spells the type.
fn requeue_csharp_declared_type_dependents(tx: &Transaction<'_>) -> Result<usize> {
    Ok(tx.execute(
        "WITH stale(name) AS (SELECT substr(name,8) FROM zg_stale_names WHERE kind=?1 AND name GLOB 'csharp:*'),
              direct(file_id) AS (SELECT file_id FROM zg_csharp_dependencies WHERE declared=0 AND name IN stale),
              members(name) AS (SELECT name FROM zg_csharp_dependencies WHERE declared=2 AND file_id IN direct)
         UPDATE edges SET status='pending', target=NULL, provenance=NULL, candidates=NULL
         WHERE file_id IN (SELECT file_id FROM direct UNION SELECT file_id FROM zg_csharp_dependencies WHERE declared=0 AND name IN members)
           AND language='csharp' AND kind='calls' AND status IN ('resolved','failed')
           AND reference_name IS NOT NULL",
        [STALE_STRUCTURE],
    )?)
}

pub(super) fn replace_csharp_dependencies(
    tx: &Transaction<'_>,
    file_id: u32,
    language: &str,
    graph: &FileGraphResult,
) -> Result<()> {
    let record_types = "INSERT OR IGNORE INTO zg_stale_names(kind,name)
        SELECT ?1,'csharp:' || name FROM zg_csharp_dependencies WHERE file_id=?2 AND declared=1";
    tx.execute(record_types, params![STALE_STRUCTURE, file_id])?;
    tx.execute(
        "INSERT OR IGNORE INTO zg_stale_names(kind,name) SELECT ?1,name
         FROM zg_csharp_dependencies WHERE file_id=?2 AND declared=1",
        params![STALE_NAME, file_id],
    )?;
    tx.execute(
        "DELETE FROM zg_csharp_dependencies WHERE file_id=?1",
        [file_id],
    )?;
    if language != "csharp" {
        return Ok(());
    }
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO zg_csharp_dependencies(file_id,name,declared) VALUES (?1,?2,?3)",
    )?;
    for node in &graph.nodes {
        let Some(name) = &node.name else { continue };
        insert.execute(params![file_id, name, true])?;
        if node.kind == zg_code::domain::SymbolType::Module {
            // `namespace N.Q` occupies both name segments; callers can depend
            // on either prefix without spelling the full declaration name.
            for segment in name.split('.').filter(|segment| !segment.is_empty()) {
                insert.execute(params![file_id, segment, true])?;
            }
        }
        if node.kind == zg_code::domain::SymbolType::Value {
            insert.execute(params![file_id, name, 2])?;
        }
    }
    tx.execute(record_types, params![STALE_STRUCTURE, file_id])?;
    let owners: HashMap<_, _> = graph
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node.qualified_name.as_str()))
        .collect();
    let mut names = HashSet::new();
    for reference in &graph.pending_refs {
        // Partial declarations can change inherited/name lookup without touching
        // the call or its old target. Record the lexical owners as dependencies.
        if reference.ref_kind == GraphEdgeKind::Calls
            && let Some((scope, _)) = owners
                .get(reference.owner_id.as_str())
                .and_then(|owner| owner.rsplit_once("::"))
        {
            names.extend(scope.split([':', '.']).filter(|name| !name.is_empty()));
        }
        let path = match reference.ref_kind {
            GraphEdgeKind::Declares => reference.metadata.get("type").and_then(Value::as_str),
            GraphEdgeKind::Imports => reference.ref_name.split_once('=').map(|(_, target)| target),
            GraphEdgeKind::Calls => reference.receiver_name.as_deref(),
            _ => None,
        };
        if let Some(path) = path {
            let identifiers = path.split(|ch: char| !ch.is_alphanumeric() && ch != '_');
            names.extend(identifiers.filter(|name| {
                !name.is_empty() && !name.starts_with(|ch: char| ch.is_ascii_digit())
            }));
        }
    }
    for name in names {
        insert.execute(params![file_id, name, false])?;
    }
    Ok(())
}

// A base or property can rebind through an import several files away from
// the caller. UNION visits each dependent file once, even for cyclic imports.
fn requeue_kotlin_dependents(tx: &Transaction<'_>) -> Result<usize> {
    Ok(tx.execute(
        "WITH RECURSIVE affected(file_id) AS (
             SELECT file_id FROM zg_kotlin_dependencies
             WHERE declared=0 AND name IN (SELECT name FROM zg_stale_names WHERE kind=?1)
             UNION
             SELECT dependent.file_id FROM affected
             JOIN zg_kotlin_dependencies AS symbol ON symbol.file_id=affected.file_id AND symbol.declared=1
             JOIN zg_kotlin_dependencies AS dependent ON dependent.name=symbol.name AND dependent.declared=0
         )
         UPDATE edges SET status='pending', target=NULL, provenance=NULL, candidates=NULL
         WHERE file_id IN affected AND language='kotlin' AND status IN ('resolved','failed')
           AND kind IN ('calls','extends','implements') AND reference_name IS NOT NULL",
        [STALE_NAME],
    )?)
}

/// A property's type, base or import alias can change without touching a
/// call or its target. Retain the names needed to invalidate those lookups,
/// including the names a rename or deletion removes from the new graph.
pub(super) fn replace_kotlin_dependencies(
    tx: &Transaction<'_>,
    file_id: u32,
    language: &str,
    graph: &FileGraphResult,
) -> Result<()> {
    // A deletion carries no language. File IDs otherwise keep their path.
    if !matches!(language, "kotlin" | "unknown") {
        return Ok(());
    }
    tx.execute(
        "INSERT OR IGNORE INTO zg_stale_names(kind,name) SELECT ?1,name
         FROM zg_kotlin_dependencies WHERE file_id=?2 AND declared=1",
        params![STALE_NAME, file_id],
    )?;
    tx.execute(
        "DELETE FROM zg_kotlin_dependencies WHERE file_id=?1",
        [file_id],
    )?;
    if language != "kotlin" {
        return Ok(());
    }
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO zg_kotlin_dependencies(file_id,name,declared) VALUES (?1,?2,?3)",
    )?;
    for node in &graph.nodes {
        if let Some(name) = &node.name
            && matches!(
                node.kind,
                zg_code::domain::SymbolType::Value
                    | zg_code::domain::SymbolType::Class
                    | zg_code::domain::SymbolType::Enum
                    | zg_code::domain::SymbolType::Interface
            )
        {
            insert.execute(params![file_id, name, true])?;
        }
    }
    let mut names = HashSet::new();
    for reference in &graph.pending_refs {
        let path = match reference.ref_kind {
            GraphEdgeKind::Declares => reference.metadata.get("type").and_then(Value::as_str),
            GraphEdgeKind::Imports | GraphEdgeKind::Extends | GraphEdgeKind::Implements => {
                Some(reference.ref_name.as_str())
            }
            GraphEdgeKind::Calls => reference.receiver_name.as_deref(),
            GraphEdgeKind::Contains => None,
        };
        if let Some(path) = path {
            names.extend(
                path.trim_end_matches("()")
                    .split(['.', '='])
                    .filter(|name| !matches!(*name, "" | "?" | "*" | "this" | "super")),
            );
        }
    }
    for name in names {
        insert.execute(params![file_id, name, false])?;
    }
    Ok(())
}

/// Whether one structural change is recorded.
fn structure_recorded(tx: &Transaction<'_>, name: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM zg_stale_names WHERE kind = ?1 AND name = ?2)",
        (STALE_STRUCTURE, name),
        |row| row.get(0),
    )?)
}

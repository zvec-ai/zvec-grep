use std::collections::{HashMap, HashSet};

use rusqlite::{Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::{Result, SqliteGraphStorage, decode_metadata};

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
    pub(crate) fn requeue_stale_resolutions(&mut self) -> Result<usize> {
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
            // `file_scoped`; a row without a receiver never read the chain, so
            // it stays bound and out of this sweep.
            requeued += tx.execute(
                "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                 WHERE status = 'resolved' AND provenance = 'file_scoped' AND receiver_name IS NOT NULL",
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
        }
        tx.execute("DELETE FROM zg_stale_names", [])?;
        tx.commit()?;
        Ok(requeued)
    }

    /// Persists one resolver-owned state value (such as the C# `.csproj`
    /// project layout fingerprint) across incremental passes.
    ///
    /// # Errors
    /// Propagates SQLite errors.
    pub(crate) fn set_resolver_state(&mut self, key: &str, value: &str) -> Result<()> {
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
    pub(crate) fn delete_resolver_state(&mut self, key: &str) -> Result<()> {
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
    pub(crate) fn requeue_language_resolutions(&mut self, language: &str) -> Result<usize> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let requeued = tx.execute(
            "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
             WHERE language = ?1 AND status IN ('resolved', 'failed') AND reference_name IS NOT NULL",
            [language],
        )?;
        tx.commit()?;
        Ok(requeued)
    }
}

/// Requeues resolved/failed C# member calls and aliased constructions whose
/// receiver's declared type (or `using` alias target) matches a stale symbol
/// name. Without this, adding a nearer type of the same name that does *not*
/// declare the called method leaves the older edge pointing at the shadowed
/// outer type because neither `name_tail` nor `receiver_name` spells the type.
fn requeue_csharp_declared_type_dependents(tx: &Transaction<'_>) -> Result<usize> {
    let has_csharp_refs: bool = tx.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM edges
            WHERE language = 'csharp' AND status IN ('resolved', 'failed')
              AND reference_name IS NOT NULL
        )",
        [],
        |row| row.get(0),
    )?;
    if !has_csharp_refs {
        return Ok(0);
    }
    let stale_names: HashSet<String> = {
        let mut stmt = tx.prepare("SELECT name FROM zg_stale_names WHERE kind = ?1")?;
        let rows = stmt.query_map([STALE_NAME], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<HashSet<_>>>()?
    };
    if stale_names.is_empty() {
        return Ok(0);
    }
    // Collect `using Alias = Target;` directives per file whose target tail is
    // stale so both typed variables (`Alias x; x.M()`) and `new Alias()` requeue.
    let mut stale_aliases: HashMap<i64, HashSet<String>> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT file_id, reference_name FROM edges
             WHERE language = 'csharp' AND kind = 'imports' AND reference_name IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (file_id, spec) = row?;
            let binding = spec.rsplit_once('|').map_or(spec.as_str(), |(_, rhs)| rhs);
            let Some((alias, target)) = binding.split_once('=') else {
                continue;
            };
            if stale_names.contains(csharp_type_tail(target)) {
                stale_aliases
                    .entry(file_id)
                    .or_default()
                    .insert(alias.to_owned());
            }
        }
    }
    // Match declared bindings whose bound type tail is stale (directly or via
    // a file-local `using` alias).
    let mut stale_receivers: HashSet<(i64, String)> = HashSet::new();
    {
        let mut stmt = tx.prepare(
            "SELECT file_id, reference_name, metadata FROM edges
             WHERE language = 'csharp' AND kind = 'declares' AND reference_name IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (file_id, var_name, raw_meta) = row?;
            let Ok(metadata) = decode_metadata(&raw_meta) else {
                continue;
            };
            let Some(bound_type) = metadata.get("type").and_then(Value::as_str) else {
                continue;
            };
            let tail = csharp_type_tail(bound_type);
            let head = csharp_type_head(bound_type);
            let is_stale = stale_names.contains(tail)
                || stale_aliases
                    .get(&file_id)
                    .is_some_and(|aliases| aliases.contains(head) || aliases.contains(tail));
            if is_stale {
                stale_receivers.insert((file_id, var_name));
            }
        }
    }
    let mut requeued = 0;
    if !stale_receivers.is_empty() {
        let mut update = tx.prepare(
            "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
             WHERE file_id = ?1 AND language = 'csharp' AND status IN ('resolved', 'failed')
               AND reference_name IS NOT NULL AND receiver_name = ?2",
        )?;
        for (file_id, receiver) in &stale_receivers {
            requeued += update.execute(params![file_id, receiver])?;
        }
    }
    if !stale_aliases.is_empty() {
        let mut update = tx.prepare(
            "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
             WHERE file_id = ?1 AND language = 'csharp' AND status IN ('resolved', 'failed')
               AND reference_name IS NOT NULL AND name_tail = ?2",
        )?;
        for (file_id, aliases) in &stale_aliases {
            for alias in aliases {
                requeued += update.execute(params![file_id, alias])?;
            }
        }
    }
    Ok(requeued)
}

fn csharp_type_tail(ty: &str) -> &str {
    let trimmed = ty.trim().trim_start_matches("::");
    let tail = trimmed.rsplit("::").next().unwrap_or(trimmed);
    let tail = tail.split_once('`').map_or(tail, |(name, _)| name);
    tail.split_once('<').map_or(tail, |(name, _)| name)
}

fn csharp_type_head(ty: &str) -> &str {
    let trimmed = ty.trim().trim_start_matches("::");
    let head = trimmed.split("::").next().unwrap_or(trimmed);
    let head = head.split_once('`').map_or(head, |(name, _)| name);
    head.split_once('<').map_or(head, |(name, _)| name)
}

/// Whether one structural change is recorded.
fn structure_recorded(tx: &Transaction<'_>, name: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM zg_stale_names WHERE kind = ?1 AND name = ?2)",
        (STALE_STRUCTURE, name),
        |row| row.get(0),
    )?)
}

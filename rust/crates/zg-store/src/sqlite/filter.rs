//! Structured search filters translated into the SQLite query dialect.

use zg_code::{
    EngineError, EngineResult,
    domain::{EntityId, FileId},
};

use crate::types::{DirectoryResolver, StoragePathFilter, StorageSearchFilter};

/// Builds the filter's SQL conditions, joined by `AND`. An unsatisfiable
/// filter yields a false constant so callers can append it unconditionally.
///
/// # Errors
/// Returns invalid filters and directory resolution failures.
pub(super) fn build_where(
    filter: Option<&StorageSearchFilter>,
    resolve_directory: DirectoryResolver<'_>,
) -> EngineResult<Option<String>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    if empty_filter(filter) {
        return Ok(Some(constant(false)));
    }
    let mut clauses = Vec::new();
    if let Some(path) = &filter.path
        && !matches!(path, StoragePathFilter::All)
    {
        clauses.push(path_where(resolve_directory, path, false)?);
    }
    if let Some(ids) = &filter.file_ids {
        clauses.push(file_id_where(ids));
    }
    if let Some(ids) = &filter.entity_ids {
        clauses.push(text_in_where("entity_id", ids.iter().map(EntityId::as_str)));
    }
    if let Some(names) = &filter.symbol_names {
        clauses.push(text_in_where(
            "symbol_name",
            names.iter().map(String::as_str),
        ));
    }
    if let Some(types) = &filter.symbol_types {
        clauses.push(text_in_where(
            "symbol_type",
            types.iter().map(|kind| kind.as_str()),
        ));
    }
    Ok((!clauses.is_empty()).then(|| clauses.join(" AND ")))
}

fn empty_filter(filter: &StorageSearchFilter) -> bool {
    filter.file_ids.as_ref().is_some_and(Vec::is_empty)
        || filter.entity_ids.as_ref().is_some_and(Vec::is_empty)
        || filter.symbol_names.as_ref().is_some_and(Vec::is_empty)
        || filter.symbol_types.as_ref().is_some_and(Vec::is_empty)
}

/// Push negation to field operators; execution support and errors belong to SQLite.
fn path_where(
    resolve_directory: DirectoryResolver<'_>,
    filter: &StoragePathFilter,
    negated: bool,
) -> EngineResult<String> {
    Ok(match filter {
        StoragePathFilter::All => constant(!negated),
        StoragePathFilter::None => constant(negated),
        StoragePathFilter::Directory(path) => {
            let Some(id) = resolve_directory(path)? else {
                return Ok(constant(negated));
            };
            format!(
                "{}({id} IN (SELECT value FROM json_each(ancestor_directory_ids)))",
                if negated { "NOT " } else { "" }
            )
        }
        StoragePathFilter::FileNameExact(name) => {
            if name.contains('\0') {
                return Err(EngineError::invalid_argument(
                    "this file name requires path matching",
                ));
            }
            format!(
                "file_name {} {}",
                if negated { "<>" } else { "=" },
                quote(name)
            )
        }
        StoragePathFilter::FileNamePrefix(prefix) => format!(
            "file_name {}LIKE {} ESCAPE '\\'",
            if negated { "NOT " } else { "" },
            quote(&format!("{}%", like_literal(prefix)))
        ),
        StoragePathFilter::FileNameSuffix(suffix) => format!(
            "file_name {}LIKE {} ESCAPE '\\'",
            if negated { "NOT " } else { "" },
            quote(&format!("%{}", like_literal(suffix)))
        ),
        StoragePathFilter::And(filters) => {
            boolean_where(resolve_directory, filters, !negated, negated)?
        }
        StoragePathFilter::Or(filters) => {
            boolean_where(resolve_directory, filters, negated, negated)?
        }
        StoragePathFilter::Not(filter) => path_where(resolve_directory, filter, !negated)?,
    })
}

fn boolean_where(
    resolve_directory: DirectoryResolver<'_>,
    filters: &[StoragePathFilter],
    conjunction: bool,
    negated: bool,
) -> EngineResult<String> {
    if filters.is_empty() {
        return Ok(constant(conjunction));
    }
    let operator = if conjunction { " AND " } else { " OR " };
    Ok(format!(
        "({})",
        filters
            .iter()
            .map(|filter| path_where(resolve_directory, filter, negated))
            .collect::<EngineResult<Vec<_>>>()?
            .join(operator)
    ))
}

fn file_id_where(ids: &[FileId]) -> String {
    if ids.is_empty() {
        return constant(false);
    }
    format!(
        "file_id IN ({})",
        ids.iter()
            .map(|id| id.get().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn text_in_where<'a>(field: &str, values: impl Iterator<Item = &'a str>) -> String {
    let values = values.collect::<Vec<_>>();
    if values.is_empty() {
        return constant(false);
    }
    format!(
        "{field} IN ({})",
        values
            .iter()
            .map(|value| quote(value))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// SQL string literals quote apostrophes by doubling. A NUL cannot travel in a
/// literal, so callers reject it before reaching this point.
pub(super) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Escapes SQL LIKE wildcards so a value matches literally under `ESCAPE '\'`.
pub(super) fn like_literal(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn constant(value: bool) -> String {
    if value { "1" } else { "0" }.to_owned()
}

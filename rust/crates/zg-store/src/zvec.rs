//! Shared zvec initialization and collection operations.
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write,
    path::Path,
    sync::OnceLock,
};
use zvec_rust::{
    Collection, CollectionOptions, CollectionSchema, DataType, Doc, FieldSchema, IndexParams,
    SearchQuery,
};

use crate::utils::directory_exists;
use zg_code::{
    EngineError, EngineResult,
    domain::{DirectoryId, FileRecord},
};

pub const WRITE_BATCH: usize = 1024;
pub const WAL_RECOVERY_REQUIRED: &str = "ZG.ENGINE.WAL_RECOVERY_REQUIRED";
static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();

/// # Errors
/// Returns storage access or encoding failures.
pub fn initialize() -> EngineResult<()> {
    match INITIALIZED.get_or_init(|| zvec_rust::initialize(None).map_err(|error| error.to_string()))
    {
        Ok(()) => Ok(()),
        Err(message) => Err(EngineError::storage_failure(format!(
            "cannot initialize zvec: {message}"
        ))),
    }
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn fts_params(fts: &zg_code::domain::FtsConfig) -> EngineResult<IndexParams> {
    fts.validate()?;
    let filters: Vec<_> = fts.filters.iter().map(String::as_str).collect();
    let extra = serde_json::to_string(&fts.extra_params)
        .map_err(|error| EngineError::internal(error.to_string()))?;
    IndexParams::fts(Some(&fts.tokenizer), Some(&filters), Some(&extra)).map_err(|error| {
        EngineError::invalid_argument(format!("invalid FTS configuration: {error}"))
    })
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn validate_fts(fts: &zg_code::domain::FtsConfig) -> EngineResult<()> {
    if fts.tokenizer == "jieba" {
        if let Some(dir) = fts
            .extra_params
            .get("jieba_dict_dir")
            .and_then(serde_json::Value::as_str)
        {
            require_absolute_dictionary_path("jieba_dict_dir", dir)?;
        }
        if let Some(paths) = fts
            .extra_params
            .get("user_dict_path")
            .and_then(serde_json::Value::as_str)
        {
            // cppjieba accepts either delimiter between user dictionary files.
            for path in paths.split(['|', ';']) {
                require_absolute_dictionary_path("user_dict_path", path)?;
            }
        }
    }
    initialize()?;
    super::fts_validation::validate_text_index(&fts_params(fts)?).map_err(|error| {
        EngineError::invalid_argument(format!("invalid FTS configuration: {error}"))
    })
}

fn require_absolute_dictionary_path(parameter: &str, path: &str) -> EngineResult<()> {
    if !path.is_empty() && !Path::new(path).is_absolute() {
        return Err(EngineError::invalid_argument(format!(
            "Jieba parameter '{parameter}' requires an absolute path, got '{path}'"
        )));
    }
    Ok(())
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn open_collection(
    path: &Path,
    schema: &CollectionSchema,
    read_only: bool,
) -> EngineResult<Collection> {
    let exists = directory_exists(path)?;
    let text = native_path(path)?;
    let mut options = native(CollectionOptions::new(), "configure collection")?;
    native(
        options.set_read_only(read_only),
        "set collection access mode",
    )?;
    if exists {
        let result = Collection::open(text, Some(&options));
        if let Err(error) = &result
            && read_only
            && error.code == zvec_rust::ErrorCode::FailedPrecondition
            && error
                .message
                .starts_with("Collection requires WAL recovery;")
        {
            return Err(EngineError::new(
                WAL_RECOVERY_REQUIRED,
                format!("zvec open collection {}: {error}", path.display()),
            ));
        }
        native(result, &format!("open collection {}", path.display()))
    } else if read_only {
        Err(EngineError::not_found(format!(
            "index collection does not exist: {}",
            path.display()
        )))
    } else {
        native(
            Collection::create_and_open(text, schema, Some(&options)),
            &format!("create collection {}", path.display()),
        )
    }
}

/// The caller holds the exclusive storage lock and has closed every reader.
/// Open existing collections only: recovery must never create replacement data.
/// # Errors
/// Returns storage access or encoding failures.
pub fn recover_collection(path: &Path) -> EngineResult<()> {
    if !directory_exists(path)? {
        return Err(corrupt(format!(
            "index collection {} is missing",
            path.display()
        )));
    }
    let collection = native(
        Collection::open(native_path(path)?, None),
        &format!("recover collection {}", path.display()),
    )?;
    let flushed = native(collection.flush(), "flush recovered collection");
    let closed = native(collection.try_close(), "close recovered collection");
    flushed.and(closed)
}

fn native_path(path: &Path) -> EngineResult<&str> {
    // zvec rejects the `?` in Windows verbatim prefixes. Simplify only when
    // the regular path identifies the same location; retain internal paths.
    #[cfg(windows)]
    let path = dunce::simplified(path);
    path.to_str().ok_or_else(|| {
        EngineError::invalid_argument(format!(
            "zvec storage path must be UTF-8: {}",
            path.display()
        ))
    })
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn scalar(
    schema: &mut CollectionSchema,
    name: &str,
    data_type: DataType,
    nullable: bool,
    indexed: bool,
) -> EngineResult<()> {
    let mut field = native(
        FieldSchema::new(name, data_type, nullable, 0),
        "define scalar field",
    )?;
    if indexed {
        native(
            field.set_index_params(&native(
                IndexParams::invert(true, false),
                "define scalar index",
            )?),
            "attach scalar index",
        )?;
    }
    native(schema.add_field(&field), "add scalar field")
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn wildcard_string(
    schema: &mut CollectionSchema,
    name: &str,
    nullable: bool,
) -> EngineResult<()> {
    let mut field = native(
        FieldSchema::new(name, DataType::String, nullable, 0),
        "define indexed path string",
    )?;
    native(
        field.set_index_params(&native(
            IndexParams::invert(false, true),
            "define path string index",
        )?),
        "attach path string index",
    )?;
    native(schema.add_field(&field), "add indexed path string")
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn fetch_map(collection: &Collection, keys: &[String]) -> EngineResult<HashMap<String, Doc>> {
    let mut result = HashMap::with_capacity(keys.len());
    for batch in keys.chunks(WRITE_BATCH) {
        let refs = batch.iter().map(String::as_str).collect::<Vec<_>>();
        for doc in native(
            collection.fetch_with_options(&refs, None, false),
            "fetch stored records",
        )? {
            result.insert(doc_key(&doc)?.to_owned(), doc);
        }
    }
    Ok(result)
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn write_docs(collection: &Collection, docs: &[Doc], operation: &str) -> EngineResult<()> {
    for batch in docs.chunks(WRITE_BATCH) {
        let refs = batch.iter().collect::<Vec<_>>();
        let result = native(collection.upsert(&refs), operation)?;
        if result.results.len() != batch.len()
            || result.error_count != 0
            || result.success_count != u64::try_from(batch.len()).unwrap_or(u64::MAX)
            || result.results.iter().any(|status| !status.success)
        {
            let detail = result
                .results
                .iter()
                .find(|status| !status.success)
                .map_or_else(
                    || "incomplete write result".to_owned(),
                    |status| format!("{}: {}", status.code, status.message),
                );
            return Err(EngineError::storage_failure(format!(
                "{operation}: {detail}"
            )));
        }
    }
    Ok(())
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn u32_field(doc: &Doc, name: &str) -> EngineResult<u32> {
    native(doc.get_u32(name), "read numeric field")?.ok_or_else(|| corrupt("missing numeric field"))
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn doc_key(doc: &Doc) -> EngineResult<&str> {
    doc.get_pk()
        .ok_or_else(|| corrupt("stored record has no primary key"))
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn string_field(doc: &Doc, field: &str) -> EngineResult<String> {
    native(doc.get_string(field), "read stored field")?
        .ok_or_else(|| corrupt(format!("stored field {field} is missing")))
}

pub use crate::utils::corrupt;
#[track_caller]
/// # Errors
/// Returns storage access or encoding failures.
pub fn native<T>(result: zvec_rust::Result<T>, operation: &str) -> EngineResult<T> {
    result.map_err(|error| EngineError::storage_failure(format!("zvec {operation}: {error}")))
}

/// Read every distinct entity ID matching a scalar filter without a result cap.
/// Full batches split into open ranges around an already-collected pivot. This
/// also progresses when one entity has enough fragment rows to fill a batch.
/// # Errors
/// Returns storage access or encoding failures.
/// # Panics
/// Panics when internal invariants are violated.
pub fn collect_entity_ids(
    collection: &Collection,
    filter: &str,
    validate: impl Fn(&Doc) -> EngineResult<()>,
) -> EngineResult<Vec<String>> {
    const BATCH_SIZE: usize = 1024;
    let mut ids = BTreeSet::new();
    let mut ranges: Vec<(Option<String>, Option<String>)> = vec![(None, None)];
    while let Some((lower, upper)) = ranges.pop() {
        let mut filter = filter.to_owned();
        if let Some(lower) = &lower {
            let _ = write!(filter, " AND entity_id > {}", quote(lower));
        }
        if let Some(upper) = &upper {
            let _ = write!(filter, " AND entity_id < {}", quote(upper));
        }
        let mut query = native(
            SearchQuery::scalar(i32::try_from(BATCH_SIZE).expect("batch size fits i32")),
            "create entity ID query",
        )?;
        native(query.set_filter(&filter), "filter entity IDs")?;
        native(
            query.set_output_fields(&["file_id", "entity_id"]),
            "project entity IDs",
        )?;
        native(query.set_include_vector(false), "omit entity vectors")?;
        let docs = native(collection.query(&query), "query entity IDs")?;
        let full = docs.len() == BATCH_SIZE;
        let mut batch = BTreeSet::new();
        for doc in docs {
            validate(&doc)?;
            let id = string_field(&doc, "entity_id")?;
            if lower.as_ref().is_some_and(|bound| id <= *bound)
                || upper.as_ref().is_some_and(|bound| id >= *bound)
            {
                return Err(corrupt(
                    "entity query returned an ID outside its requested range",
                ));
            }
            batch.insert(id);
        }
        if full {
            let pivot = batch
                .iter()
                .nth(batch.len() / 2)
                .expect("full batch")
                .clone();
            ranges.push((Some(pivot.clone()), upper));
            ranges.push((lower, Some(pivot)));
        }
        ids.extend(batch);
    }
    Ok(ids.into_iter().collect())
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn file_membership_schema(schema: &mut CollectionSchema) -> EngineResult<()> {
    scalar(
        schema,
        "ancestor_directory_ids",
        DataType::ArrayUint32,
        false,
        true,
    )?;
    wildcard_string(schema, "file_name", false)
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn file_membership_doc(
    doc: &mut Doc,
    file: &FileRecord,
    directories: &[DirectoryId],
) -> EngineResult<()> {
    native(
        doc.add_array_u32(
            "ancestor_directory_ids",
            &directories.iter().map(|id| id.get()).collect::<Vec<_>>(),
        ),
        "encode ancestor directories",
    )?;
    // Non-Unicode names have no STRING representation. The source-path cache disables name
    // pushdown in this workspace; exact native paths remain in FileRecord.
    let name = file
        .relative_path()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    native(doc.add_string("file_name", name), "encode file name")?;
    Ok(())
}

#[must_use]
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "\\'"))
}

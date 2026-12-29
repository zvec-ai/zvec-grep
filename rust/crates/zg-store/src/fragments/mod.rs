//! Text and code share BM25 and FP16 vectors. The image collection stores only vector projections.

use std::{
    any::Any,
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
};

use zvec_rust::{
    Collection, CollectionSchema, DataType, Doc, FieldSchema, Fts, IndexParams, MetricType,
    SearchQuery, f16,
};

use super::{
    path::{file_membership_doc, file_membership_schema},
    types::{
        DirectoryResolver, IndexedFragment, StoragePathFilter, StorageSearchFilter,
        StorageSearchHit, StorageSearchPath,
    },
    zvec::{
        WRITE_BATCH, collect_entity_ids, corrupt, doc_key, fetch_map, native, open_collection,
        quote, scalar, string_field, u32_field, write_docs,
    },
};
use zg_code::{
    EngineError, EngineResult,
    domain::{
        CodeMetadata, CollectionKind, ContentIndex, DirectoryId, Entity, EntityFragment, EntityId,
        EntityMetadata, FileId, FileRecord, FragmentId, FtsConfig, IndexField, IndexLayout,
        model::EmbeddingMetric,
    },
    utils::{replace_nul_with_space, sha256_hex_parts},
};

const MAX_TOP_K: usize = 100_000;

/// Backend-neutral operations on the search projection tables. The concrete
/// implementation owns the storage engine; callers hold it as a trait object
/// through the store state. Search filters arrive in their structured form
/// together with a directory resolver so each backend applies them through its
/// own query dialect.
pub trait FragmentsTable: Send + Sync {
    /// Exposes the concrete table for tests and maintenance commands.
    fn as_any(&self) -> &dyn Any;

    /// Replace one file's search projections: encode the replacement, delete
    /// the previous rows, then write. Encoding happens before any stored row
    /// is removed, so a failure leaves the previous rows intact.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn replace_file_rows(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        directories: &[DirectoryId],
    ) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn validate_ownership(&self, entries: &[IndexedFragment], file_id: FileId) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn delete_file(&self, file_id: FileId) -> EngineResult<()>;

    /// Count live search projections without loading text or embedding vectors.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn count(&self) -> EngineResult<u64>;

    /// Read only the identities of live projections for a diagnostic's watched files.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn projected_fragments(&self, keys: &[&str]) -> EngineResult<HashSet<String>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn flush(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn needs_optimize(&self) -> EngineResult<bool>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn optimize(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>>;

    /// Collect matching text entities, independent of fragment count.
    /// The existing hashed symbol-name projection preserves exact case and literals.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn find_symbol_entity_ids(
        &self,
        name: &str,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<EntityId>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn search_vector(
        &self,
        kind: CollectionKind,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn filtered_kinds(
        &self,
        kinds: &[CollectionKind],
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<BTreeSet<CollectionKind>>;
}

pub struct Fragments {
    indexes: BTreeMap<CollectionKind, Collection>,
}

impl Fragments {
    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn open(
        layout: IndexLayout<'_>,
        routes: &[ContentIndex],
        fts: &FtsConfig,
        read_only: bool,
    ) -> EngineResult<Self> {
        let mut indexes = BTreeMap::new();
        for route in routes {
            let embedding = &route.embedding;
            let dimension = u32::try_from(embedding.dimension())
                .ok()
                .filter(|value| (1..=20_000).contains(value))
                .ok_or_else(|| {
                    EngineError::invalid_argument(
                        "storage embedding dimension must be between 1 and 20,000",
                    )
                })?;
            let metric = match embedding.metric() {
                EmbeddingMetric::Cosine => MetricType::Cosine,
                EmbeddingMetric::DotProduct => MetricType::Ip,
                EmbeddingMetric::Euclidean => MetricType::L2,
            };
            let collection = open_collection(
                &layout.content_dir(route.kind),
                &fragments_schema(route.kind, dimension, metric, fts)?,
                read_only,
            )?;
            if indexes.insert(route.kind, collection).is_some() {
                return Err(EngineError::invalid_argument("duplicate collection kind"));
            }
        }
        Ok(Self { indexes })
    }

    /// Encode the entire replacement before any stored rows are changed.
    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn prepare(
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        directories: &[DirectoryId],
    ) -> EngineResult<BTreeMap<CollectionKind, Vec<Doc>>> {
        let owners = entities
            .iter()
            .map(|entity| {
                let fields = entity
                    .metadata()
                    .map(|metadata| {
                        let value = serde_json::to_value(metadata)
                            .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
                        encode_metadata_fields(&value)
                    })
                    .transpose()?
                    .unwrap_or_default();
                Ok((entity.id(), (entity, fields)))
            })
            .collect::<EngineResult<HashMap<_, _>>>()?;
        let fragments = entities
            .iter()
            .flat_map(Entity::fragments)
            .map(|fragment| (&fragment.id, fragment))
            .collect::<HashMap<_, _>>();
        let mut projections: BTreeMap<CollectionKind, Vec<Doc>> = BTreeMap::new();
        for entry in entries {
            let (owner, fields) = owners.get(&entry.entity_id).ok_or_else(|| {
                EngineError::invalid_argument("search projection references a missing entity")
            })?;
            let fragment = fragments.get(&entry.fragment_id).ok_or_else(|| {
                EngineError::invalid_argument("search projection references a missing fragment")
            })?;
            let mut doc = fragment_doc(owner, fragment, file, directories, fields)?;
            let kind = CollectionKind::from(owner.content().kind());
            if kind == CollectionKind::Text {
                native(
                    doc.add_string("text", &replace_nul_with_space(&entry.fts_text)),
                    "encode searchable text",
                )?;
            }
            native(
                doc.add_vector_f16("embedding", &encode_embedding(&entry.vector)),
                "encode embedding vector",
            )?;
            projections.entry(kind).or_default().push(doc);
        }
        Ok(projections)
    }

    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn write(&self, projections: &BTreeMap<CollectionKind, Vec<Doc>>) -> EngineResult<()> {
        for (&kind, docs) in projections {
            write_docs(self.index(kind)?, docs, "write collection fragments")?;
        }
        Ok(())
    }

    fn index(&self, kind: CollectionKind) -> EngineResult<&Collection> {
        self.indexes.get(&kind).ok_or_else(|| {
            EngineError::invalid_argument(format!("missing {} collection", kind.as_str()))
        })
    }

    /// Exposes the underlying collection for tests and maintenance commands.
    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn collection(&self, kind: CollectionKind) -> EngineResult<&Collection> {
        self.index(kind)
    }
}

impl FragmentsTable for Fragments {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn replace_file_rows(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        directories: &[DirectoryId],
    ) -> EngineResult<()> {
        // Encode the replacement before any stored row is removed.
        let docs = Self::prepare(file, entities, entries, directories)?;
        self.delete_file(file.id())?;
        self.write(&docs)
    }

    fn validate_ownership(&self, entries: &[IndexedFragment], file_id: FileId) -> EngineResult<()> {
        let keys = entries
            .iter()
            .map(|entry| entry.fragment_id.as_str().to_owned())
            .collect::<Vec<_>>();
        for index in self.indexes.values() {
            reject_foreign_ids(index, &keys, file_id)?;
        }
        Ok(())
    }

    fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        let filter = format!("file_id = {}", file_id.get());
        for index in self.indexes.values() {
            native(index.delete_by_filter(&filter), "delete source fragments")?;
        }
        Ok(())
    }

    fn count(&self) -> EngineResult<u64> {
        let mut count = 0_u64;
        for index in self.indexes.values() {
            let iterator = native(
                index.iter_with_options(Some(&["document_id"]), false),
                "iterate fragment identities",
            )?;
            for doc in iterator {
                native(doc, "read fragment identity")?;
                count = count
                    .checked_add(1)
                    .ok_or_else(|| EngineError::storage_failure("fragment count exceeds u64"))?;
            }
        }
        Ok(count)
    }

    fn projected_fragments(&self, keys: &[&str]) -> EngineResult<HashSet<String>> {
        let mut projected = HashSet::new();
        for index in self.indexes.values() {
            for batch in keys.chunks(WRITE_BATCH) {
                for doc in native(
                    index.fetch_with_options(batch, Some(&["document_id"]), false),
                    "fetch diagnostic fragment identities",
                )? {
                    projected.insert(string_field(&doc, "document_id")?);
                }
            }
        }
        Ok(projected)
    }

    fn flush(&self) -> EngineResult<()> {
        for index in self.indexes.values() {
            native(index.flush(), "flush fragment collection")?;
        }
        Ok(())
    }

    fn needs_optimize(&self) -> EngineResult<bool> {
        for index in self.indexes.values() {
            let stats = native(index.stats(), "inspect fragment indexes")?;
            if stats.indexes.iter().any(|stat| stat.completeness < 1.0) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn optimize(&self) -> EngineResult<()> {
        for index in self.indexes.values() {
            native(index.optimize(), "optimize fragment collection")?;
        }
        Ok(())
    }

    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filter = build_filter(filter, resolve_directory)?;
        let mut fts = native(Fts::new(), "create full-text request")?;
        native(
            fts.set_match_string(&replace_nul_with_space(query)),
            "set full-text query",
        )?;
        let mut request = native(
            SearchQuery::fts("text", &fts, top_k(limit)?),
            "create full-text query",
        )?;
        configure_query(
            &mut request,
            filter.as_deref(),
            &["document_id", "entity_id", "file_id"],
        )?;
        let mut hits = native(
            self.index(CollectionKind::Text)?.query(&request),
            "search full-text index",
        )?
        .into_iter()
        .map(|doc| decode_search_hit(&doc, CollectionKind::Text, StorageSearchPath::Fts))
        .collect::<EngineResult<Vec<_>>>()?;
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.document_id.cmp(&b.document_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    fn find_symbol_entity_ids(
        &self,
        name: &str,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<EntityId>> {
        let path_filter = build_filter(filter, resolve_directory)?;
        let mut expression = metadata_in_filter(CodeMetadata::SYMBOL_NAME, std::iter::once(name));
        if let Some(path_filter) = path_filter {
            expression.push_str(" AND (");
            expression.push_str(&path_filter);
            expression.push(')');
        }
        let ids = collect_entity_ids(self.index(CollectionKind::Text)?, &expression, |_| Ok(()))?;
        Ok(ids.into_iter().map(EntityId::from_string).collect())
    }

    fn search_vector(
        &self,
        kind: CollectionKind,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        let index = self.index(kind)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filter = build_filter(filter, resolve_directory)?;
        let mut request = native(
            embedding_query(vector, top_k(limit)?),
            "create vector query",
        )?;
        configure_query(
            &mut request,
            filter.as_deref(),
            &["document_id", "entity_id", "file_id"],
        )?;
        native(index.query(&request), "search vector index")?
            .into_iter()
            .map(|doc| decode_search_hit(&doc, kind, StorageSearchPath::Vector))
            .collect()
    }

    fn filtered_kinds(
        &self,
        kinds: &[CollectionKind],
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<BTreeSet<CollectionKind>> {
        let filter = build_filter(filter, resolve_directory)?;
        let filter = filter.as_deref();
        let mut populated = BTreeSet::new();
        for &kind in kinds {
            let collection = self.index(kind)?;
            let has_match = if let Some(filter) = filter {
                let mut query = native(SearchQuery::scalar(1), "create collection coverage query")?;
                configure_query(&mut query, Some(filter), &["file_id"])?;
                !native(
                    collection.query(&query),
                    "check filtered collection coverage",
                )?
                .is_empty()
            } else {
                let mut iter = native(
                    collection.iter_with_options(Some(&["file_id"]), false),
                    "check collection coverage",
                )?;
                native(iter.next().transpose(), "read collection coverage")?.is_some()
            };
            if has_match {
                populated.insert(kind);
            }
        }
        Ok(populated)
    }
}

fn primary_key(namespace: &str, value: &str) -> String {
    sha256_hex_parts([namespace.as_bytes(), b"\0", value.as_bytes()])
}

fn identity_schema(name: &str) -> EngineResult<CollectionSchema> {
    let mut schema = native(CollectionSchema::new(name), "create collection schema")?;
    scalar(&mut schema, "file_id", DataType::Uint32, false, true)?;
    scalar(&mut schema, "entity_id", DataType::String, false, true)?;
    scalar(&mut schema, "document_id", DataType::String, false, false)?;
    Ok(schema)
}

fn retrieval_schema(name: &str) -> EngineResult<CollectionSchema> {
    let mut schema = identity_schema(name)?;
    file_membership_schema(&mut schema)?;
    for field in EntityMetadata::index_schema() {
        match field {
            IndexField::String(name) => {
                scalar(&mut schema, name, DataType::String, true, true)?;
            }
        }
    }
    Ok(schema)
}

fn fragments_schema(
    kind: CollectionKind,
    dimension: u32,
    metric: MetricType,
    fts: &FtsConfig,
) -> EngineResult<CollectionSchema> {
    let mut schema = retrieval_schema(kind.as_str())?;
    if kind == CollectionKind::Text {
        let mut text = native(
            FieldSchema::new("text", DataType::String, false, 0),
            "define full-text field",
        )?;
        native(
            text.set_index_params(&super::zvec::fts_params(fts)?),
            "attach full-text index",
        )?;
        native(schema.add_field(&text), "add full-text field")?;
    }
    let mut vector = native(
        FieldSchema::new("embedding", DataType::VectorFp16, false, dimension),
        "define vector field",
    )?;
    native(
        vector.set_index_params(&native(
            IndexParams::hnsw(metric, 50, 500),
            "define vector index",
        )?),
        "attach vector index",
    )?;
    native(schema.add_field(&vector), "add vector field")?;
    Ok(schema)
}

fn identity_doc(entity: &Entity, fragment: &EntityFragment) -> EngineResult<Doc> {
    let mut doc = native(Doc::new(), "create fragment record")?;
    doc.set_pk(fragment.id.as_str());
    native(
        doc.add_u32("file_id", entity.file_id().get()),
        "encode source identity",
    )?;
    native(
        doc.add_string("entity_id", entity.id().as_str()),
        "encode entity identity",
    )?;
    native(
        doc.add_string("document_id", fragment.id.as_str()),
        "encode document identity",
    )?;
    Ok(doc)
}

fn fragment_doc(
    entity: &Entity,
    fragment: &EntityFragment,
    file: &FileRecord,
    directories: &[DirectoryId],
    fields: &[(IndexField, String)],
) -> EngineResult<Doc> {
    let mut doc = identity_doc(entity, fragment)?;
    file_membership_doc(&mut doc, file, directories)?;
    for (field, value) in fields {
        native(
            doc.add_string(field.name(), value),
            "encode metadata index field",
        )?;
    }
    Ok(doc)
}

fn decode_search_hit(
    doc: &Doc,
    collection: CollectionKind,
    path: StorageSearchPath,
) -> EngineResult<StorageSearchHit> {
    let document_id = FragmentId::from_string(string_field(doc, "document_id")?);
    let entity_id = EntityId::from_string(string_field(doc, "entity_id")?);
    if doc_key(doc)? != document_id.as_str() {
        return Err(corrupt(
            "search document identity differs from its primary key",
        ));
    }
    Ok(StorageSearchHit {
        collection,
        document_id: document_id.as_str().to_owned(),
        entity_id,
        file_id: FileId::new(u32_field(doc, "file_id")?),
        path,
        score: f64::from(doc.get_score()),
    })
}

fn configure_query(
    query: &mut SearchQuery,
    filter: Option<&str>,
    fields: &[&str],
) -> EngineResult<()> {
    native(
        query.set_include_vector(false),
        "omit vectors from search output",
    )?;
    native(
        query.set_output_fields(fields),
        "select search output fields",
    )?;
    if let Some(filter) = filter {
        native(query.set_filter(filter), "set search filter")?;
    }
    Ok(())
}

/// # Errors
/// Returns storage access or encoding failures.
fn build_filter(
    filter: Option<&StorageSearchFilter>,
    resolve_directory: DirectoryResolver<'_>,
) -> EngineResult<Option<String>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    if empty_filter(Some(filter)) {
        return Ok(Some(constant_filter(false)));
    }
    let mut clauses = Vec::new();
    if let Some(path) = &filter.path
        && !matches!(path, StoragePathFilter::All)
    {
        clauses.push(path_filter(resolve_directory, path, false)?);
    }
    if let Some(ids) = &filter.file_ids {
        clauses.push(file_id_filter(ids));
    }
    if let Some(ids) = &filter.entity_ids {
        clauses.push(in_filter("entity_id", ids.iter().map(EntityId::as_str)));
    }
    if let Some(names) = &filter.symbol_names {
        clauses.push(metadata_in_filter(
            CodeMetadata::SYMBOL_NAME,
            names.iter().map(String::as_str),
        ));
    }
    if let Some(types) = &filter.symbol_types {
        clauses.push(metadata_in_filter(
            CodeMetadata::SYMBOL_TYPE,
            types.iter().map(|kind| kind.as_str()),
        ));
    }
    Ok((!clauses.is_empty()).then(|| clauses.join(" AND ")))
}

fn encode_metadata_fields(metadata: &serde_json::Value) -> EngineResult<Vec<(IndexField, String)>> {
    let mut fields = Vec::new();
    for field in EntityMetadata::index_schema() {
        let Some(value) = metadata.get(field.name()).filter(|value| !value.is_null()) else {
            continue;
        };
        match field {
            IndexField::String(name) => {
                let value = value.as_str().ok_or_else(|| {
                    corrupt(format!("metadata index field {name:?} must be a string"))
                })?;
                fields.push((field, encode_metadata_value(field, value).into_owned()));
            }
        }
    }
    Ok(fields)
}

fn encode_metadata_value(field: IndexField, value: &str) -> Cow<'_, str> {
    if field == CodeMetadata::SYMBOL_NAME {
        Cow::Owned(primary_key("symbol", value))
    } else {
        Cow::Borrowed(value)
    }
}

fn metadata_in_filter<'a>(field: IndexField, values: impl Iterator<Item = &'a str>) -> String {
    in_filter(
        field.name(),
        values.map(|value| encode_metadata_value(field, value)),
    )
}

fn in_filter(field: &str, values: impl Iterator<Item = impl AsRef<str>>) -> String {
    format!(
        "{field} IN ({})",
        values
            .map(|value| quote(value.as_ref()))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Push negation to field operators; execution support and errors belong to zvec.
fn path_filter(
    resolve_directory: DirectoryResolver<'_>,
    filter: &StoragePathFilter,
    negated: bool,
) -> EngineResult<String> {
    Ok(match filter {
        StoragePathFilter::All => constant_filter(!negated),
        StoragePathFilter::None => constant_filter(negated),
        StoragePathFilter::Directory(path) => {
            let Some(id) = resolve_directory(path)? else {
                return Ok(constant_filter(negated));
            };
            format!(
                "ancestor_directory_ids {}CONTAIN_ANY ({id})",
                if negated { "NOT " } else { "" }
            )
        }
        StoragePathFilter::FileNameExact(name) => {
            if name.contains(['\\', '\0']) {
                return Err(EngineError::invalid_argument(
                    "this file name requires path matching",
                ));
            }
            format!(
                "file_name {} {}",
                if negated { "!=" } else { "=" },
                quote(name)
            )
        }
        StoragePathFilter::FileNamePrefix(prefix) => format!(
            "file_name {}LIKE {}",
            if negated { "NOT " } else { "" },
            quote(&format!("{}%", like_literal(prefix)))
        ),
        StoragePathFilter::FileNameSuffix(suffix) => format!(
            "file_name {}LIKE {}",
            if negated { "NOT " } else { "" },
            quote(&format!("%{}", like_literal(suffix)))
        ),
        StoragePathFilter::And(filters) => {
            boolean_filter(resolve_directory, filters, !negated, negated)?
        }
        StoragePathFilter::Or(filters) => {
            boolean_filter(resolve_directory, filters, negated, negated)?
        }
        StoragePathFilter::Not(filter) => path_filter(resolve_directory, filter, !negated)?,
    })
}

fn file_id_filter(ids: &[FileId]) -> String {
    if ids.is_empty() {
        return constant_filter(false);
    }
    format!(
        "file_id IN ({})",
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn constant_filter(value: bool) -> String {
    // Every stored document has a file ID, including ID zero.
    format!("file_id IS {}NULL", if value { "NOT " } else { "" })
}

fn boolean_filter(
    resolve_directory: DirectoryResolver<'_>,
    filters: &[StoragePathFilter],
    conjunction: bool,
    negated: bool,
) -> EngineResult<String> {
    if filters.is_empty() {
        return Ok(constant_filter(conjunction));
    }
    let operator = if conjunction { " AND " } else { " OR " };
    Ok(format!(
        "({})",
        filters
            .iter()
            .map(|filter| path_filter(resolve_directory, filter, negated))
            .collect::<EngineResult<Vec<_>>>()?
            .join(operator)
    ))
}

fn like_literal(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[must_use]
pub fn empty_filter(filter: Option<&StorageSearchFilter>) -> bool {
    filter.is_some_and(|filter| {
        filter.file_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.entity_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.symbol_names.as_ref().is_some_and(Vec::is_empty)
            || filter.symbol_types.as_ref().is_some_and(Vec::is_empty)
    })
}

// The engine uses f32 embeddings. Stored and query vectors use IEEE binary16.
fn encode_embedding(vector: &[f32]) -> Vec<f16> {
    vector.iter().copied().map(f16::from_f32).collect()
}

fn embedding_query(vector: &[f32], topk: i32) -> zvec_rust::Result<SearchQuery> {
    if vector.is_empty() {
        return Err(zvec_rust::Error {
            code: zvec_rust::ErrorCode::InvalidArgument,
            message: "embedding query vector is empty".into(),
        });
    }
    SearchQuery::new_f16("embedding", &encode_embedding(vector), topk)
}

fn top_k(limit: usize) -> EngineResult<i32> {
    if limit > MAX_TOP_K {
        return Err(EngineError::invalid_argument(format!(
            "storage query limit must not exceed {MAX_TOP_K}"
        )));
    }
    i32::try_from(limit)
        .map_err(|_| EngineError::invalid_argument("storage query limit is too large"))
}

fn reject_foreign_ids(
    collection: &Collection,
    keys: &[String],
    file_id: FileId,
) -> EngineResult<()> {
    for doc in fetch_map(collection, keys)?.into_values() {
        if u32_field(&doc, "file_id")? != file_id.get() {
            return Err(EngineError::invalid_argument(
                "entity or fragment ID is already owned by another file",
            ));
        }
    }
    Ok(())
}

/// Every canonical fragment has exactly one projection, and its entity has one model.
/// # Errors
/// Returns storage access or encoding failures.
pub fn validate_projections(entities: &[Entity], entries: &[IndexedFragment]) -> EngineResult<()> {
    let expected = entities
        .iter()
        .flat_map(|entity| {
            entity
                .fragments()
                .iter()
                .map(move |fragment| (&fragment.id, entity.id()))
        })
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut models = HashMap::new();
    for entry in entries {
        if expected.get(&entry.fragment_id).copied() != Some(&entry.entity_id) {
            return Err(EngineError::invalid_argument(
                "search projection does not reference its canonical entity fragment",
            ));
        }
        if !seen.insert(&entry.fragment_id) {
            return Err(EngineError::invalid_argument(
                "canonical fragment has more than one search projection",
            ));
        }
        if models
            .insert(&entry.entity_id, &entry.model)
            .is_some_and(|previous| previous != &entry.model)
        {
            return Err(EngineError::invalid_argument(
                "all fragments of an entity must use one embedding model",
            ));
        }
    }
    if expected.len() != seen.len() {
        return Err(EngineError::invalid_argument(
            "every canonical fragment requires a search projection",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

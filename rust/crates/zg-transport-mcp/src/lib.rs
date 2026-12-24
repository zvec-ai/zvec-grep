//! MCP transport adapter for the public agent and full toolsets.
//!
//! This crate owns MCP schemas, formatting and user-mediated index setup. It translates tool input
//! into typed requests executed by the engine or the resident workspace provider.

mod consent;
mod request;
mod rg_format;
mod search_format;
mod setup;

pub use search_format::SearchPreview;

#[cfg(test)]
mod relationships_tests;

use std::{
    fmt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerInfo,
    },
    service::RequestContext,
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zg_app::{ParsedRgArgs, files_options, output_path, parse_rg_args};
use zg_engine::{
    EngineError, ErrorReport, ErrorSite, ZvecGrep,
    api::{
        context::{
            ContextOptions, ContextResult,
            options::{
                CollectionKind, ContextRoute, ContextRouteMode, FileCategory, FileFormat,
                QueryFilter, QueryImage, RefreshPolicy, SymbolType,
            },
        },
        definitions::{
            DefinitionOptions, DefinitionPreview, DefinitionResult, MAX_DEFINITION_LIMIT,
        },
        index::{
            IndexOptions,
            options::{
                Device, EmbeddingModelSpec, GlobRule, ImageIndexing, ScanRules, ScanRulesUpdate,
                deserialize_optional_update,
            },
        },
        info::{
            DropResult, InfoOptions, InfoResult,
            result::{IndexCompatibility, InfoSource, WorkspaceIndexPolicy},
        },
        media::{MediaRendition, ReadMediaOptions, ReadMediaResult},
        relationships::{
            Direction, MAX_RELATIONSHIP_EDGES, MAX_RELATIONSHIP_SYMBOL_CHARS, MAX_SYMBOL_MATCHES,
            RelationshipOptions, RelationshipResult,
        },
        symbols::MAX_SYMBOL_CHARS,
    },
};

pub const AGENT_TOOL_NAME: &str = "zvec_grep_search";
pub const AGENT_TOOL_NAMES: [&str; 5] = [
    "zvec_grep_callees",
    "zvec_grep_callers",
    "zvec_grep_find_definition",
    "zvec_grep_read_media",
    AGENT_TOOL_NAME,
];
pub const FULL_TOOL_NAMES: [&str; 10] = [
    "zvec_grep_callees",
    "zvec_grep_callers",
    "zvec_grep_find_definition",
    "zvec_grep_index",
    "zvec_grep_index_drop",
    "zvec_grep_index_status",
    "zvec_grep_read_media",
    "zvec_grep_rg",
    "zvec_grep_search",
    "zvec_grep_server_status",
];

macro_rules! workspace_evidence_rules {
    () => { concat!(
        "- Use the current workspace as the evidence source when the user asks about local material, prior context establishes it as relevant, or the question concerns how the current project works—even if the workspace is not mentioned explicitly.\n",
        "- A workspace may contain any mix of code, documents, configuration, and data.\n",
        "- Do not use workspace retrieval for unrelated open-world questions, current external facts, or web content that does not depend on local evidence.\n",
    ) };
}

macro_rules! search_routing_rules {
    ($exact:literal, $focused:literal) => { concat!(
        "- Use zvec_grep_find_definition to locate a known symbol's definition or inspect its signature.\n",
        "- Use ", $exact, " first only when exact lookup alone is sufficient, such as locating a literal, filename, configuration key, error message, regex match, or exhaustive occurrence list.\n",
        "- Use zvec_grep_search first when wording or location is unknown, or when the answer requires architecture, lifecycle, call relationships, dependencies, data or control flow, design rationale, comparison, or synthesis across files or components.\n",
        "- When user-provided or verified exact symbols are present but the answer spans multiple files, components, stages, implementations, or relationships, treat the task as mixed: call zvec_grep_search with the semantic intent and those anchors, then use ", $focused, " for focused verification.\n",
        "- For a semantic or mixed workspace task, start discovery with focused zvec_grep_search before broad file discovery.\n",
        "- Preserve the question's concepts, relationships, and constraints from the user request and established context in semantic queries. Treat inferred names as supplemental hypotheses, not replacements for or constraints on the stated intent.\n",
        "- `query` creates one primary hybrid FTS-plus-vector group; `queries` creates one or more primary hybrid groups; `fts` and `vector` add supplemental lexical-only or semantic-only route groups. These are retrieval routes, not hard constraints. Without `fuse`, each query group keeps its ranked results; set `fuse: true` to collapse every group into one ranked search plan.\n",
        "- Use `queryImage` alone for visual similarity. Select `kinds` to restrict results to text (including code) or images. Each embedding model has its own ranking and `limit`.\n",
        "- For a fused mixed search, use arguments such as {\"root\":\"/absolute/workspace\",\"query\":\"how are results ranked and fused\",\"fts\":[\"RRF\",\"score\"],\"fuse\":true}.\n",
        "- Search results include bounded source snippets by default. Set preview: \"full\" for each complete stored entity; this does not expand to the entire file or change ranking. Treat sufficient returned content as already-read evidence, and open only the cited file or range when a required detail falls outside it.\n",
        "- If semantic retrieval remains irrelevant, fall back to ", $exact, ".\n",
        "- Stop searching once the available evidence is sufficient for the requested task. Continue only to resolve a material gap or ambiguity; do not repeat similar searches or broaden the investigation merely to reconfirm what is already established.\n",
        "- Do not launch a sub-agent solely to locate workspace material.\n",
    ) };
}

pub const AGENT_INSTRUCTIONS: &str = concat!(
    "Use zvec-grep with these workspace retrieval rules:\n",
    workspace_evidence_rules!(),
    search_routing_rules!("native Grep or rg", "Read, Grep, or rg"),
    "- For workspaces indexed with graph support, use zvec_grep_callers or zvec_grep_callees for resolved calls to or from a known symbol. Empty results do not prove absence. Enable graph indexing only with user authorization: zg --index --graph (add --rebuild for an existing index).\n",
    "- Use zvec_grep_read_media with a signed handle returned by zvec_grep_search to inspect omitted or full document images and rendered formulas on demand.\n",
    "- Every workspace operation requires an absolute root path visible to the daemon.\n",
    "- Respect declined or cancelled index setup; do not repeat it without a renewed user request.\n",
    "- Use returned search evidence without a status preflight.\n",
    "- Use sufficient returned evidence immediately; do not perform extra diagnostics merely because the index may refresh in the background.\n",
    "- When an index is missing, search can ask the user to choose an embedding model and approve a background build. Only explicit user confirmation creates an index. Read the returned indexing state and retry search after completion; use native Grep or rg only when literal lookup answers the task.",
);

pub const FULL_INSTRUCTIONS: &str = concat!(
    "Use zvec-grep with these workspace retrieval and lifecycle rules:\n",
    workspace_evidence_rules!(),
    search_routing_rules!("zvec_grep_rg", "Read or zvec_grep_rg"),
    "- For workspaces indexed with graph support, use zvec_grep_callers or zvec_grep_callees for resolved calls to or from a known symbol. Empty results do not prove absence. Enable graph indexing only with user authorization: zg --index --graph (add --rebuild for an existing index).\n",
    "- Use zvec_grep_read_media with a signed handle returned by zvec_grep_search to inspect omitted or full document images and rendered formulas on demand.\n",
    "- Every workspace operation requires an absolute root path visible to the daemon.\n",
    "- Respect declined or cancelled index setup; do not repeat it without a renewed user request.\n",
    "- Use the zvec_grep_* tools directly for workspace search, status, indexing, deletion, and exhaustive lexical search.\n",
    "- Use returned search evidence without a status preflight; call zvec_grep_index_status only for a missing index, failed or cancelled indexing, diagnostics, or explicit progress monitoring.\n",
    "- Use sufficient returned evidence immediately; do not call status merely because the index may refresh in the background.\n",
    "- Call zvec_grep_index only when persistent indexing or index deletion is explicitly requested. Never silently create, rebuild, or drop an index.\n",
    "- Use a user-selected embedding or a known default. With imageIndexing set to auto, a multimodal default indexes text, code and images. Use enabled to require image indexing or disabled to skip it. Override individual models with embeddingRoutes.text or embeddingRoutes.image. Use \"default\" to restore inheritance.\n",
    "- zvec_grep_index wait defaults to false; poll zvec_grep_index_status for background progress and set wait to true only when completion is required before continuing.\n",
    "- Use zvec_grep_index with drop: true, or zvec_grep_index_drop, only when index deletion is explicitly requested.\n",
    "- Call zvec_grep_server_status only for daemon diagnostics, not before ordinary searches.",
);

macro_rules! compact_workspace_rules {
    ($exact:literal, $focused:literal) => {
        concat!(
            "Use zvec-grep for workspace evidence.\n",
            "- Search local code, docs, config or data for project questions or when context calls for it. Use external sources for unrelated questions.\n",
            "- Use zvec_grep_find_definition to locate a known symbol's definition or inspect its signature.\n",
            "- Use ", $exact, " for other exact-only lookups. Use zvec_grep_search for unknown wording or locations and for architecture, relationships, or cross-file synthesis. For mixed tasks search the intent with known anchors, then verify with ", $focused, ".\n",
            "- To check for local material without an exact anchor, try one semantic search. If irrelevant, report insufficient indexed evidence. For exact tasks, use ", $exact, " if the index is missing or search fails.\n",
            "- Use snippets as evidence. Open cited ranges for missing details. Stop when evidence suffices. Avoid delegating lookup alone.\n",
            "- Pass an absolute root visible to the daemon. Read freshness and background_refresh without a status preflight. Use sufficient served_from_current_index results immediately.\n",
            "- Use zvec_grep_callers or zvec_grep_callees for resolved calls in graph-enabled indexes. Empty results are inconclusive. Enable with zg --index --graph (add --rebuild for an existing index).\n",
            "- Combine hybrid query with supplemental fts or vector as needed. Groups rank separately unless fused. Example: {\"root\":\"/absolute/workspace\",\"query\":\"how are results ranked\",\"fts\":[\"RRF\"],\"fuse\":true}.\n",
            "- Require explicit user authorization to create, rebuild, or drop an index. Retry after an approved build finishes. Respect declined or cancelled setup."
        )
    };
}

const CLAUDE_AGENT_INSTRUCTIONS: &str =
    compact_workspace_rules!("native Grep or rg", "Read, Grep, or rg");
const CLAUDE_FULL_INSTRUCTIONS: &str = concat!(
    compact_workspace_rules!("zvec_grep_rg", "Read or zvec_grep_rg"),
    "\n- Use zvec_grep_index only for requested indexing or deletion. Use a selected or default embedding, imageIndexing for image policy and embeddingRoutes.text or embeddingRoutes.image for model overrides. wait defaults to false. Use zvec_grep_index_status for missing indexes, failures, or progress, and zvec_grep_server_status for daemon diagnostics.",
);

const MAX_QUERY_GROUPS: usize = 32;
const MAX_QUERY_CHARS: usize = 4_000;
const MAX_PATH_FILTERS: usize = 128;
const MAX_PATH_CHARS: usize = 1_024;
const MAX_SEARCH_LIMIT: usize = 50;
const MAX_SEARCH_ATTACHED_IMAGES: usize = 3;
const MAX_SEARCH_SINGLE_IMAGE_BYTES: usize = 512 * 1024;
const MAX_SEARCH_TOTAL_IMAGE_BYTES: usize = 1_500_000;
/// Hard cap on the complete serialized MCP `CallToolResult` JSON payload (including formatted
/// text, Base64 image blocks, signed handles, and `zg_stage_trace` metadata) when attaching
/// search media (S08 / T26).
const MAX_SEARCH_SERIALIZED_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const SEARCH_PREVIEW_MAX_DIMENSION: u32 = 1_280;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolset {
    #[default]
    Agent,
    Full,
}

impl fmt::Display for McpToolset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Agent => "agent",
            Self::Full => "full",
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServerStatusSnapshot {
    pub version: String,
    pub uptime_ms: u64,
    pub shutting_down: bool,
    pub active_runtimes: usize,
    pub queued_jobs: usize,
    pub running_jobs: usize,
    pub loaded_models: usize,
    pub active_model_leases: usize,
}

pub trait ServerStatusProvider: Send + Sync {
    fn snapshot(&self) -> ServerStatusSnapshot;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexOperationState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexOperationError {
    pub report: ErrorReport,
    pub retryable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexOperationResult {
    pub root: PathBuf,
    pub job_id: String,
    pub state: IndexOperationState,
    pub reused: bool,
    pub error: Option<IndexOperationError>,
    pub result: Option<zg_engine::api::index::IndexResult>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexRuntimeSnapshot {
    pub index_status: Option<zg_engine::api::info::result::IndexStatusSnapshot>,
    pub completion_baseline: Option<zg_engine::api::info::result::IndexStatusSnapshot>,
    pub watcher_active: bool,
    pub dirty_revision: u64,
    pub indexed_revision: u64,
    pub active_job_id: Option<String>,
    pub job_state: Option<IndexOperationState>,
    pub progress: Option<zg_engine::api::index::progress::IndexProgress>,
    pub error: Option<IndexOperationError>,
}

#[async_trait]
pub trait IndexOperationProvider: Send + Sync {
    fn supports_background_indexing(&self) -> bool {
        false
    }
    async fn submit_index(
        &self,
        options: IndexOptions,
        wait: bool,
    ) -> Result<IndexOperationResult, EngineError>;

    async fn drop_index(&self, options: InfoOptions) -> Result<DropResult, EngineError>;

    async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        engine.info(options).await
    }

    async fn query_authorizations(
        &self,
        request: ContextOptions,
    ) -> Result<Vec<zg_engine::authorization::QueryAuthorization>, EngineError> {
        zg_engine::authorization::preflight_query(request).await
    }

    async fn search(
        &self,
        engine: &ZvecGrep,
        request: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        engine.context(request).await
    }

    async fn find_definition(
        &self,
        engine: &ZvecGrep,
        request: DefinitionOptions,
    ) -> Result<DefinitionResult, EngineError> {
        engine.find_definition(request).await
    }

    async fn relationships(
        &self,
        engine: &ZvecGrep,
        direction: Direction,
        request: RelationshipOptions,
    ) -> Result<RelationshipResult, EngineError> {
        engine.relationships(direction, request).await
    }

    fn runtime_snapshot(&self, _root: &Path) -> Option<IndexRuntimeSnapshot> {
        None
    }

    /// Only explicit status polls need the last manual job's warning payload.
    fn index_warnings(&self, _root: &Path) -> Option<(String, Vec<String>)> {
        None
    }
}

struct DirectIndexOperationProvider {
    engine: Arc<ZvecGrep>,
}

#[async_trait]
impl IndexOperationProvider for DirectIndexOperationProvider {
    async fn submit_index(
        &self,
        options: IndexOptions,
        _wait: bool,
    ) -> Result<IndexOperationResult, EngineError> {
        let root = request_root(options.root.as_deref());
        let result = self.engine.index(options).await?;
        Ok(IndexOperationResult {
            root,
            job_id: uuid::Uuid::new_v4().to_string(),
            state: IndexOperationState::Succeeded,
            reused: false,
            error: None,
            result: Some(result),
        })
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<DropResult, EngineError> {
        self.engine.drop_index(options).await
    }
}

#[derive(Clone)]
pub struct ZvecGrepMcpServer {
    engine: Arc<ZvecGrep>,
    index_operations: Arc<dyn IndexOperationProvider>,
    status: Option<Arc<dyn ServerStatusProvider>>,
    toolset: McpToolset,
    router: ToolRouter<Self>,
    consent_state: Arc<consent::ContinuationState>,
    setup_state: Arc<setup::SetupState>,
}

impl ZvecGrepMcpServer {
    #[must_use]
    /// Direct engine adapter without daemon watchers or background scheduling.
    pub fn agent_direct(engine: Arc<ZvecGrep>) -> Self {
        Self::build(engine, McpToolset::Agent, None)
    }

    #[must_use]
    pub fn agent_with_index_operations(
        engine: Arc<ZvecGrep>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        Self::build_with_index_operations(engine, McpToolset::Agent, None, index_operations)
    }

    #[must_use]
    /// Direct engine adapter without daemon watchers or background scheduling.
    pub fn full_direct(engine: Arc<ZvecGrep>, status: Arc<dyn ServerStatusProvider>) -> Self {
        Self::build(engine, McpToolset::Full, Some(status))
    }

    #[must_use]
    pub fn full_with_index_operations(
        engine: Arc<ZvecGrep>,
        status: Arc<dyn ServerStatusProvider>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        Self::build_with_index_operations(engine, McpToolset::Full, Some(status), index_operations)
    }

    fn build(
        engine: Arc<ZvecGrep>,
        toolset: McpToolset,
        status: Option<Arc<dyn ServerStatusProvider>>,
    ) -> Self {
        let index_operations: Arc<dyn IndexOperationProvider> =
            Arc::new(DirectIndexOperationProvider {
                engine: Arc::clone(&engine),
            });
        Self::build_with_index_operations(engine, toolset, status, index_operations)
    }

    fn build_with_index_operations(
        engine: Arc<ZvecGrep>,
        toolset: McpToolset,
        status: Option<Arc<dyn ServerStatusProvider>>,
        index_operations: Arc<dyn IndexOperationProvider>,
    ) -> Self {
        let mut router = Self::tool_router();
        for name in ["zvec_grep_callers", "zvec_grep_callees"] {
            let route = router.map.get_mut(name).expect("relationship route");
            route.attr.description = route.attr.description.as_ref().map(|description| {
                format!("{description} Accepts name, scope::name or scope.name; ::name selects top-level definitions. Queries matching more than {MAX_SYMBOL_MATCHES} indexed definitions fail; narrow the scope or use globs. limit counts call sites per definition (default 20, maximum {MAX_RELATIONSHIP_EDGES}); a truncation notice marks omitted sites. Exact misses may return suggestions without call sites. Returns readable text with one-based line and byte-column numbers. Requires graph indexing enabled with zg --index --graph (add --rebuild for an existing index). Reads persisted resolved calls without refreshing; empty results do not prove absence.").into()
            });
        }
        if toolset == McpToolset::Full {
            let search = router.map.get_mut(AGENT_TOOL_NAME).expect("search route");
            search.attr.description = search.attr.description.as_ref().map(|description| {
                description
                    .replace("Use native Grep or rg instead", "Use zvec_grep_rg instead")
                    .into()
            });
        }
        if toolset == McpToolset::Agent {
            for name in FULL_TOOL_NAMES {
                if !AGENT_TOOL_NAMES.contains(&name) {
                    router.disable_route(name);
                }
            }
        }
        Self {
            engine,
            index_operations,
            status,
            toolset,
            router,
            consent_state: Arc::new(consent::ContinuationState::default()),
            setup_state: Arc::new(setup::SetupState::default()),
        }
    }

    async fn relationship_query(
        &self,
        input: RelationshipInput,
        context: RequestContext<RoleServer>,
        direction: Direction,
    ) -> Result<CallToolResult, ErrorData> {
        let mut request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let result = request::run(&context, |_, signal| async move {
            request.signal = Some(signal);
            self.index_operations
                .relationships(&self.engine, direction, request)
                .await
        })
        .await;
        Ok(match result {
            Ok(result) => relationship_result_to_tool_result(&result, direction),
            Err(error) => error_result(&error),
        })
    }

    #[must_use]
    pub fn listed_tools(&self) -> Vec<rmcp::model::Tool> {
        self.router.list_all()
    }

    fn server_info(&self, client_name: Option<&str>) -> ServerInfo {
        let instructions = match (client_name == Some("claude-code"), self.toolset) {
            (true, McpToolset::Agent) => CLAUDE_AGENT_INSTRUCTIONS,
            (true, McpToolset::Full) => CLAUDE_FULL_INSTRUCTIONS,
            (_, McpToolset::Agent) => AGENT_INSTRUCTIONS,
            (_, McpToolset::Full) => FULL_INSTRUCTIONS,
        };
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                "zvec-grep",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions.to_owned())
    }
}

#[tool_router]
impl ZvecGrepMcpServer {
    #[tool(
        name = "zvec_grep_find_definition",
        description = "Find definitions and declarations of a known symbol. Returns workspace-relative paths, one-based lines and bounded source previews for up to two definitions by default. Other matches show signatures when available (up to 512 characters). Use name, scope::name or scope.name, including Java packages. Use ::name for top-level only. Narrow ambiguous names with globs. Indexed source comes from the stored snapshot without refreshing or requiring a graph. Without an index, scans up to 128 matching source files (2 MiB each). Incomplete scans are marked. A miss does not prove absence.",
        annotations(
            title = "Find symbol definitions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_definition(
        &self,
        Parameters(input): Parameters<DefinitionInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let result = request::run(&context, |_, signal| async move {
            request.signal = Some(signal);
            self.index_operations
                .find_definition(&self.engine, request)
                .await
        })
        .await;
        let matches = match result {
            Ok(matches) => matches,
            Err(error) => return Ok(error_result(&error)),
        };
        let mut bytes = Vec::new();
        zg_app::write_definitions(&mut bytes, &matches, zg_app::ColorMode::Never, false)
            .expect("writing definitions to a byte buffer cannot fail");
        Ok(CallToolResult::success(vec![ContentBlock::text(
            String::from_utf8(bytes).expect("definition output is UTF-8"),
        )]))
    }

    #[tool(
        name = "zvec_grep_callers",
        description = "Incoming call sites for a symbol. Shows caller definitions and call-site locations in the caller files.",
        annotations(
            title = "Incoming call sites for a symbol",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn callers(
        &self,
        Parameters(input): Parameters<RelationshipInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.relationship_query(input, context, Direction::In).await
    }

    #[tool(
        name = "zvec_grep_callees",
        description = "Outgoing call sites for a symbol. Shows callee definitions and call-site locations in the caller file.",
        annotations(
            title = "Outgoing call sites for a symbol",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn callees(
        &self,
        Parameters(input): Parameters<RelationshipInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        self.relationship_query(input, context, Direction::Out)
            .await
    }

    #[tool(
        name = "zvec_grep_search",
        description = "Search a workspace index for semantic, relational, cross-file, or multi-hop evidence such as architecture, call chains, dependencies, lifecycle, data or control flow, design rationale, and comparisons. Use text to find images by description, or pass queryImage to search by example. Set kinds to restrict the result types. Image hits include the path, format and size. Use it when exact lookup alone cannot answer a workspace-grounded question. Results start with freshness and any global index diagnostics, followed by CLI-formatted bounded source snippets; set preview: \"full\" to return each complete stored entity without changing retrieval or ranking. Treat sufficient returned content as already-read evidence without a status preflight. Use zvec_grep_find_definition to locate a known symbol's definition or inspect its signature. Use native Grep or rg instead for other exact-only lookups. A missing index can request user model selection and authorization; accepted setup starts a background build and returns indexing status. Retry after completion.",
        annotations(
            title = "Search with zvec-grep",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn zvec_grep_search(
        &self,
        Parameters(input): Parameters<SearchInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let preview = input.preview;
        let image_path = input.relative_query_image_path();
        let mut context = context;
        let mut request = match context.extensions.remove::<ImageSearch>() {
            Some(ImageSearch(options)) => options,
            None => input
                .into_provider_request(self.index_operations.supports_background_indexing())
                .await
                .map_err(|message| ErrorData::invalid_params(message, None))?,
        };
        // Enforce pure-FTS offline parameter validation BEFORE continuation, setup, consent,
        // or refresh scheduling (v2.2 §7.3 / S01 / T25).
        if let Err(error) = zg_engine::authorization::resolve_search_refresh_policy(
            &request,
            zg_engine::api::context::options::RefreshPolicy::Background,
        ) {
            return Ok(error_result(&error).into());
        }
        if setup::SetupState::is_continuation(&context) {
            return self
                .setup_state
                .resume(
                    &self.engine,
                    self.index_operations.as_ref(),
                    request,
                    &context,
                )
                .await;
        }
        if let Some(reply) = self
            .setup_state
            .running(request.root.as_deref(), self.index_operations.as_ref())
        {
            return Ok(reply.into());
        }
        if let Err(error) = consent::search(
            &mut request,
            image_path.as_deref(),
            &context,
            self.index_operations.as_ref(),
        )
        .await
        {
            return Ok(error_result(&error).into());
        }
        let original = request.clone();
        let result = request::run(&context, |progress, signal| {
            request.on_progress = progress;
            request.signal = Some(signal);
            self.index_operations.search(&self.engine, request)
        })
        .await;

        Ok(match result {
            Ok(reply) => search_result_with_media_to_tool_result(&self.engine, &reply, preview)
                .await
                .into(),
            Err(error) if error.code() == EngineError::NOT_FOUND => {
                return self
                    .setup_state
                    .start(
                        &self.engine,
                        self.index_operations.as_ref(),
                        original,
                        &context,
                        error,
                    )
                    .await;
            }
            Err(error) => error_result(&error).into(),
        })
    }

    #[tool(
        name = "zvec_grep_index",
        description = "Activate an absolute workspace root to create, incrementally update, rebuild, or explicitly drop its index. Do not call this tool to create, rebuild, or drop an index unless the user requested persistent indexing or index deletion.",
        output_schema = output_schema::<IndexOutput>(),
        annotations(
            title = "Ensure or drop zvec-grep index",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn zvec_grep_index(
        &self,
        Parameters(input): Parameters<IndexInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        Ok(match request {
            IndexToolRequest::Index {
                mut options,
                wait,
                debug,
            } => {
                if let Err(error) = consent::index(&mut options, &context).await {
                    return Ok(error_result(&error));
                }
                match request::run(&context, |progress, signal| {
                    options.on_progress = progress;
                    options.signal = Some(signal);
                    self.index_operations.submit_index(*options, wait)
                })
                .await
                {
                    Ok(reply) => index_operation_to_result(&reply, debug),
                    Err(error) => error_result(&error),
                }
            }
            IndexToolRequest::Drop(request) => {
                let root = request_root(request.root.as_deref());
                match self.index_operations.drop_index(request).await {
                    Ok(removed) => drop_result_to_index_result(&root, &removed),
                    Err(error) => error_result(&error),
                }
            }
        })
    }

    #[tool(
        name = "zvec_grep_index_drop",
        description = "Delete the persisted index and its saved storage location for an absolute workspace root, including when the original source directory was renamed or deleted, and release its daemon runtime.",
        output_schema = output_schema::<IndexDropOutput>(),
        annotations(
            title = "Drop zvec-grep workspace index",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_index_drop(
        &self,
        Parameters(input): Parameters<RootInput>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let request = InfoOptions {
            root: Some(root.clone()),
            include_status: false,
            include_counts: false,
        };
        Ok(match self.index_operations.drop_index(request).await {
            Ok(removed) => drop_result_to_result(&root, &removed),
            Err(error) => error_result(&error),
        })
    }

    #[tool(
        name = "zvec_grep_read_media",
        description = "Read an indexed document image or rendered formula by its signed handle returned from zvec_grep_search. Strictly read-only: never refreshes the index, loads embedding models, or makes remote calls. Defaults to rendition: \"preview\" (budget-controlled readable PNG); pass rendition: \"persisted\" for the persisted normalized blob within transport limits.",
        annotations(
            title = "Read indexed document media",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_read_media(
        &self,
        Parameters(input): Parameters<ReadMediaInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        Ok(match self.engine.read_media(request).await {
            Ok(media) => media_result_to_tool_result(&media),
            Err(error) => error_result(&error),
        })
    }

    #[tool(
        name = "zvec_grep_rg",
        description = "Run exhaustive ripgrep across workspace material without an index. Pass a command starting with `rg`; it is parsed as arguments and never executed by a shell. Extracted document formats such as PDF and Word (`.docx`) require an index first unless `-a` or `--text` is explicitly passed. Results are exhaustive unless a trailing `| head -N` explicitly bounds them.",
        annotations(
            title = "Search with managed ripgrep",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_rg(
        &self,
        Parameters(input): Parameters<RgInput>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let parsed = input
            .into_request()
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let mut request = parsed.request;
        if parsed.files {
            let limit = request.limit;
            let mut options = files_options(request);
            return Ok(
                match request::run(&context, |_, signal| {
                    options.signal = Some(signal);
                    self.engine.files(options)
                })
                .await
                {
                    Ok(reply) => rg_format::files(&reply, limit, parsed.null),
                    Err(error) => error_result(&error),
                },
            );
        }
        Ok(
            match request::run(&context, |progress, signal| {
                request.on_progress = progress;
                request.signal = Some(signal);
                self.engine.context(request)
            })
            .await
            {
                Ok(reply) => context_result_to_tool_result(&reply),
                Err(error) => error_result(&error),
            },
        )
    }

    #[tool(
        name = "zvec_grep_index_status",
        description = "Read persisted index status for an absolute root. Use only after a missing-index response, indexing failure or cancellation, explicit progress monitoring, or daemon diagnostics.",
        output_schema = output_schema::<IndexStatusOutput>(),
        annotations(
            title = "Inspect zvec-grep index status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_index_status(
        &self,
        Parameters(input): Parameters<RootInput>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let root = absolute_root(&input.root)
            .map_err(|message| ErrorData::invalid_params(message, None))?;
        let request = InfoOptions {
            root: Some(root),
            include_status: true,
            include_counts: false,
        };
        Ok(
            match self.index_operations.info(&self.engine, request).await {
                Ok(reply) => {
                    let runtime = self.index_operations.runtime_snapshot(&reply.root);
                    let warnings = self.index_operations.index_warnings(&reply.root);
                    info_result_to_tool_result(reply, runtime, warnings)
                }
                Err(error) => error_result(&error),
            },
        )
    }

    #[tool(
        name = "zvec_grep_server_status",
        description = "Read daemon version, queue, runtime and model-pool summary without exposing repository paths.",
        output_schema = output_schema::<ServerStatusOutput>(),
        annotations(
            title = "Inspect zvec-grep server status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn zvec_grep_server_status(
        &self,
        Parameters(_input): Parameters<EmptyInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let status = self.status.as_ref().ok_or_else(|| {
            ErrorData::internal_error("server status provider is unavailable", None)
        })?;
        Ok(structured_result(ServerStatusOutput::from(
            status.snapshot(),
        )))
    }
}

// Check the original field name before rmcp and the consent handler deserialize
// the request. Both paths should give the caller the same actionable error.
fn list_argument_example(tool: &str, field: &str) -> Option<&'static str> {
    match (tool, field) {
        (AGENT_TOOL_NAME, "kinds") => Some(r#"["image"]"#),
        (AGENT_TOOL_NAME, "queries" | "fts" | "vector") => Some(r#"["parse request"]"#),
        (AGENT_TOOL_NAME, "fileTypes" | "excludedFileTypes") => Some(r#"["ts"]"#),
        (AGENT_TOOL_NAME | "zvec_grep_index", "includedFormats" | "excludedFormats") => {
            Some(r#"["rust"]"#)
        }
        ("zvec_grep_index", "ignoreFiles") => Some(r#"[".gitignore"]"#),
        (AGENT_TOOL_NAME, "categories" | "excludedCategories") => Some(r#"["code"]"#),
        _ => None,
    }
}

impl ServerHandler for ZvecGrepMcpServer {
    fn get_info(&self) -> ServerInfo {
        self.server_info(None)
    }

    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + Send {
        let mut info = self.server_info(Some(&request.client_info.name));
        if self
            .supported_protocol_versions()
            .contains(&request.protocol_version)
        {
            info.protocol_version = request.protocol_version.clone();
        }
        context.peer.set_peer_info(request);
        std::future::ready(Ok(info))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Some(arguments) = &request.arguments {
            for (field, value) in arguments {
                if value.is_null()
                    && !(request.name == "zvec_grep_index"
                        && matches!(field.as_str(), "maxDepth" | "maxFileSizeBytes"))
                {
                    return Err(ErrorData::invalid_params(
                        format!("{field} cannot be null; omit the field to use its default"),
                        None,
                    ));
                }
                if matches!(
                    request.name.as_ref(),
                    AGENT_TOOL_NAME
                        | "zvec_grep_callers"
                        | "zvec_grep_callees"
                        | "zvec_grep_find_definition"
                        | "zvec_grep_index"
                ) {
                    if field == "insensitiveGlobs" {
                        return Err(ErrorData::invalid_params(
                            r#"use globs with caseInsensitive on each rule, e.g. [{"pattern":"*.rs","caseInsensitive":true}]"#,
                            None,
                        ));
                    }
                    if field == "globs"
                        && !value.as_array().is_some_and(|rules| {
                            rules.iter().all(serde_json::Value::is_object)
                                || rules.iter().all(serde_json::Value::is_string)
                        })
                    {
                        return Err(ErrorData::invalid_params(
                            r#"globs must be an array of strings or an array of rule objects, e.g. ["src/**"] or [{"pattern":"src/**"}]"#,
                            None,
                        ));
                    }
                }
                if let Some(example) = list_argument_example(&request.name, field) {
                    if !value
                        .as_array()
                        .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
                    {
                        return Err(ErrorData::invalid_params(
                            format!("{field} must be an array of strings, e.g. {example}"),
                            None,
                        ));
                    }
                    continue;
                }
                if request.name == "zvec_grep_search"
                    && matches!(
                        field.as_str(),
                        "includeHidden"
                            | "useDefaultIgnores"
                            | "ignoreFiles"
                            | "maxDepth"
                            | "maxFileSizeBytes"
                            | "follow"
                    )
                {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "{field} configures scanning; use zvec_grep_index to change the indexed scope"
                        ),
                        None,
                    ));
                }
            }
        }
        if self
            .router
            .list_all()
            .iter()
            .any(|tool| tool.name == request.name)
        {
            if setup::is_setup_state(&request) && request.name != AGENT_TOOL_NAME {
                return Err(ErrorData::invalid_params(
                    "Index setup state belongs to its original search",
                    None,
                ));
            }
            context.extensions.insert(setup::SetupCall(request.clone()));
            if !setup::is_setup_state(&request) {
                match self
                    .consent_state
                    .prepare(&request, &mut context, self.index_operations.as_ref())
                    .await
                {
                    Ok(Some(result)) => return Ok(result),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        self.router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::DiscoverResult, ErrorData>> + Send {
        let client = context.client_info();
        std::future::ready(Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.server_info(client.as_ref().map(|info| info.name.as_str())),
        )
        .with_ttl_ms(3_600_000)
        .with_cache_scope(rmcp::model::CacheScope::Private)))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        std::future::ready(Ok(ListToolsResult {
            tools: self.router.list_all(),
            ttl_ms: Some(3_600_000),
            cache_scope: Some(rmcp::model::CacheScope::Private),
            ..ListToolsResult::default()
        }))
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GlobInput {
    #[schemars(length(min = 1, max = 1024))]
    pub pattern: String,
    #[serde(default)]
    pub case_insensitive: bool,
}

impl From<GlobRule> for GlobInput {
    fn from(value: GlobRule) -> Self {
        Self {
            pattern: value.pattern,
            case_insensitive: value.case_insensitive,
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
// VS Code validates `items` on the outer array before it inspects the variants.
// The derived array-level anyOf still rejects mixed strings and rule objects.
#[schemars(inline, extend(
    "type" = "array",
    "maxItems" = 128,
    "items" = {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/GlobInput"}]}
))]
pub enum GlobListInput {
    Strings(#[schemars(inner(length(min = 1, max = 1024)))] Vec<String>),
    Rules(Vec<GlobInput>),
}

// Advertise optional scalars and lists using a single schema type. Some tool
// parsers stringify values for nullable unions. Omit unused fields. Only the
// index limits that use null to clear a saved setting stay nullable.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DefinitionInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Exact symbol, such as `update`, `Widget::update` or `org.example.Widget.update`.
    #[schemars(length(min = 1, max = MAX_SYMBOL_CHARS))]
    pub symbol: String,
    /// Ordered workspace-relative glob rules, such as `["src/**", "!src/tests/**"]`.
    #[serde(default)]
    #[schemars(with = "GlobListInput")]
    globs: Option<GlobListInput>,
    /// Maximum returned locations. Defaults to 10, capped at 50. Output marks omitted results.
    #[schemars(range(min = 1, max = MAX_DEFINITION_LIMIT), extend("type" = "integer"))]
    limit: Option<usize>,
    /// Short (default) shares 24 lines and 3 KiB across up to two definitions. Use none for signatures only or full for complete entities within 16 KiB total.
    #[serde(default)]
    #[schemars(with = "String", extend("enum" = ["none", "short", "full"]))]
    preview: DefinitionPreview,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelationshipInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Symbol name or scope-qualified name, such as `Class::method` or `Class.method`; `::name` selects only top-level definitions.
    #[schemars(length(min = 1, max = MAX_RELATIONSHIP_SYMBOL_CHARS))]
    pub symbol: String,
    /// Ordered workspace-relative glob rules for definitions and suggestions; call-site files remain unrestricted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GlobListInput")]
    pub globs: Option<GlobListInput>,
    /// Maximum call sites per matching symbol; defaults to 20, capped at 50.
    #[schemars(range(min = 1, max = MAX_RELATIONSHIP_EDGES), extend("type" = "integer"))]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// One primary hybrid-search group.
    #[schemars(length(max = 4000))]
    pub query: Option<String>,
    /// A PNG, JPEG or static WebP query, up to 10 MiB, from an absolute path
    /// inside root or base64-encoded bytes. For external images supply bytes.
    /// Use it on its own with optional result filters, including kinds.
    #[serde(default)]
    #[schemars(with = "serde_json::Value", extend("oneOf" = [
        {"type": "object", "additionalProperties": false, "required": ["source", "path"],
         "properties": {"source": {"const": "path"}, "path": {"type": "string", "minLength": 1}}},
        {"type": "object", "additionalProperties": false, "required": ["source", "format", "data"],
         "properties": {"source": {"const": "bytes"}, "format": {"enum": ["png", "jpeg", "webp"]},
                        "data": {"type": "string", "contentEncoding": "base64"}}}
    ]))]
    pub query_image: Option<QueryImage>,
    /// One or more primary hybrid-search groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub queries: Option<Vec<String>>,
    /// Supplemental lexical-route groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub fts: Option<Vec<String>>,
    /// Supplemental semantic/vector-route groups.
    #[schemars(length(max = 32), inner(length(max = 4000)), extend("type" = "array"))]
    pub vector: Option<Vec<String>>,
    /// Maximum hits per query group or fused plan, applied separately to each model.
    #[schemars(range(min = 1, max = 50), extend("type" = "integer"))]
    pub limit: Option<usize>,
    /// CLI source display: short bounds snippets; full returns each complete stored entity without changing retrieval or ranking. Freshness precedes results.
    #[serde(default)]
    pub preview: SearchPreview,
    /// Ordered path glob rules; later matching rules take precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GlobListInput")]
    pub globs: Option<GlobListInput>,
    /// Ripgrep type names, such as ts, py, h or cpp.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub file_types: Option<Vec<String>>,
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_file_types: Option<Vec<String>>,
    /// Formats inferred from indexed file names, such as rust or markdown; source contents are not inspected.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub included_formats: Option<Vec<String>>,
    /// Exclude matching file-name formats, taking precedence over included formats.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_formats: Option<Vec<String>>,
    /// Target collections. Text includes documents and code. By default all collections
    /// accepting the query input participate. Results from different models rank separately.
    #[serde(default)]
    #[schemars(with = "Vec<String>", extend("maxItems" = 2, "uniqueItems" = true, "items" = {
        "type": "string", "enum": [CollectionKind::Text, CollectionKind::Image]
    }))]
    pub kinds: Vec<CollectionKind>,
    /// Categories inferred from indexed file names, such as code or document.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub categories: Option<Vec<String>>,
    /// Exclude matching file-name categories, taking precedence over categories.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_categories: Option<Vec<String>>,
    /// Index-only refresh concurrency. ORT direct mode sets the session count. In server mode, limits this operation's session use within the startup-configured pool; omitted uses pool capacity. Queries share the pool with their own limit.
    /// Must be positive. ORT caps requests above pool capacity; it never resizes server pools or changes their shared CPU thread budget.
    #[schemars(range(min = 1), extend("type" = "integer"))]
    pub embedding_concurrency: Option<usize>,
    /// Fuse text queries into one ranked plan per model.
    #[schemars(extend("type" = "boolean"))]
    pub fuse: Option<bool>,
    /// Prefer exact indexed symbols.
    #[schemars(extend("type" = "boolean"))]
    pub prefer_symbol: Option<bool>,
    /// Restrict indexed results to symbol types.
    #[serde(default)]
    #[schemars(length(max = 7))]
    pub symbol_types: Vec<SymbolTypeInput>,
    /// Only query files modified after this time.
    pub modified_after: Option<TimeInput>,
    /// Only query files modified before this time.
    pub modified_before: Option<TimeInput>,
    /// Include per-hit search trace.
    #[schemars(extend("type" = "boolean"))]
    pub trace: Option<bool>,
    /// Search now or wait for delivered workspace changes to be indexed.
    /// Resident servers cover watcher notifications received before the refresh
    /// barrier; OS notifications delivered later require a subsequent refresh.
    #[serde(default)]
    pub freshness: FreshnessInput,
    /// Allow eventual search to schedule a background index update.
    /// Pure FTS queries run offline by default unless a vector route is included.
    #[serde(default)]
    #[schemars(extend("type" = "boolean"))]
    pub auto_update: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum MediaRenditionInput {
    #[default]
    Preview,
    Persisted,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadMediaInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Signed media handle returned by `zvec_grep_search`.
    #[schemars(length(min = 1, max = 2048))]
    pub handle: String,
    /// Requested rendition: "preview" (default, budget-controlled readable preview) or "persisted" (stored normalized blob within transport limits).
    #[serde(default)]
    pub rendition: MediaRenditionInput,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(extend("minProperties" = 1))]
pub struct EmbeddingRoutesInput {
    /// Override the shared text and code model. Use "default" to inherit again.
    #[schemars(length(min = 1, max = 256), extend("type" = "string"))]
    pub text: Option<String>,
    /// Override the image model. Use "default" to inherit again.
    #[schemars(length(min = 1, max = 256), extend("type" = "string"))]
    pub image: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexInput {
    /// FTS language preset from built-ins or the server user's `fts-languages.json`. Explicit FTS fields override it; changes require rebuild.
    #[schemars(length(min = 1, max = 64))]
    pub fts_lang: Option<String>,
    /// Full-text tokenizer for this workspace. New indexes inherit the global tokenizer (default: standard), including when only filters or extra parameters are set. Compatible indexes keep their saved analysis. Changes require rebuild.
    pub fts_tokenizer: Option<String>,
    /// Ordered native full-text filters before automatic code detection. To disable all filters, set [] and autoCodeFilter to false.
    pub fts_filters: Option<Vec<String>>,
    /// Prepend code on code-dominant first builds and rebuilds (default true). Does not remove an existing code filter.
    #[schemars(extend("type" = "boolean"))]
    pub auto_code_filter: Option<bool>,
    /// Extra full-text analysis parameters replacing the saved object. Use an empty object to clear parameters.
    /// Jieba dictionary paths must be absolute.
    pub fts_extra_params: Option<serde_json::Map<String, serde_json::Value>>,
    /// Persist graph indexing; omitted keeps the saved setting. Changes require rebuild.
    #[schemars(extend("type" = "boolean"))]
    pub graph_indexing: Option<bool>,
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Absolute workspace storage directory visible to the server. Saves this location for subsequent operations using root alone. Does not migrate an existing index.
    pub index_dir: Option<String>,
    /// Saves the local embedding device preference for this workspace.
    pub device: Option<DeviceInput>,
    /// Must match the endpoint configured locally for this model.
    #[schemars(length(max = 2048))]
    pub endpoint: Option<String>,
    /// Permanently remove the workspace index and its saved storage location.
    #[schemars(extend("type" = "boolean"))]
    pub drop: Option<bool>,
    /// Override individual collections. Omitted keys keep their saved settings.
    /// Changing the effective model or adding or removing a collection requires rebuild.
    pub embedding_routes: Option<EmbeddingRoutesInput>,
    /// Omit to keep the saved policy. New indexes use "auto", following the default model or embeddingRoutes.image.
    /// "enabled" requires an image-capable model. "disabled" clears the image override and still allows queryImage.
    /// Adding or removing the image collection requires rebuild.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String", extend("enum" = ["auto", "enabled", "disabled"]))]
    pub image_indexing: Option<ImageIndexing>,
    /// Default model for text and code, and for images when enabled and supported.
    #[schemars(length(min = 1, max = 256))]
    pub embedding: Option<String>,
    /// Explicitly rebuild the existing index.
    #[schemars(extend("type" = "boolean"))]
    pub rebuild: Option<bool>,
    /// Clear saved scanning settings before applying this request.
    #[schemars(extend("type" = "boolean"))]
    pub reset_paths: Option<bool>,
    /// Persist file-name formats to include, such as rust or markdown; omitted keeps the saved list.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub included_formats: Option<Vec<String>>,
    /// Persist file-name formats to exclude; an empty list clears this restriction.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub excluded_formats: Option<Vec<String>>,
    /// Ordered path rules. Omit to keep the saved list, pass [] to clear it, or replace it in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "GlobListInput")]
    pub globs: Option<GlobListInput>,
    #[schemars(extend("type" = "boolean"))]
    pub include_hidden: Option<bool>,
    /// Apply built-in exclusions and discovered ignore files; explicit ignore files stay active.
    #[schemars(extend("type" = "boolean"))]
    pub use_default_ignores: Option<bool>,
    /// Whether indexing scans nested Git repositories and submodules.
    #[schemars(extend("type" = "boolean"))]
    pub nested_git: Option<bool>,
    /// Ignore files relative to the workspace root. Omit to keep the saved list.
    #[schemars(length(max = 128), inner(length(max = 1024)), extend("type" = "array"))]
    pub ignore_files: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub max_depth: Option<Option<usize>>,
    /// Maximum file size in bytes; zero excludes all files, null clears the saved limit.
    #[serde(default, deserialize_with = "deserialize_optional_update")]
    pub max_file_size_bytes: Option<Option<u64>>,
    #[serde(rename = "follow", alias = "followSymlinks")]
    #[schemars(extend("type" = "boolean"))]
    pub follow_symlinks: Option<bool>,
    /// Positive index-only concurrency: llama.cpp contexts, ORT sessions, or remote requests.
    /// Direct mode sizes local pools from this value; ORT caps sessions to hardware concurrency.
    /// Server requests are capped by startup capacity without resizing pools or changing threads.
    /// llama.cpp server capacity: `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM` (default 1).
    /// Omitted values use `ZVEC_GREP_EMBEDDING_CONCURRENCY`, then (llama.cpp only)
    /// `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM`, then backend defaults; never persisted.
    #[schemars(range(min = 1), extend("type" = "integer"))]
    pub embedding_concurrency: Option<usize>,
    /// Include bounded skipped-file diagnostics after completion.
    #[schemars(extend("type" = "boolean"))]
    pub debug: Option<bool>,
    /// Wait for the submitted index job to finish.
    #[schemars(extend("type" = "boolean"))]
    pub wait: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RootInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RgInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// A command beginning with `rg`; parsed without a shell.
    #[schemars(length(min = 1, max = 4000))]
    pub command: String,
}

enum IndexToolRequest {
    Index {
        options: Box<IndexOptions>,
        wait: bool,
        debug: bool,
    },
    Drop(InfoOptions),
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
pub struct EmptyInput {}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum IndexJobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum IndexActionOutput {
    Index,
    Drop,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexOutput {
    root: String,
    job_id: String,
    state: IndexJobState,
    reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<IndexActionOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<IndexJobErrorOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    failed_files: Vec<FailedFileOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// Completed indexing statistics, timings and skipped files when debug is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    debug: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scan_diagnostics: Option<ScanDiagnosticsOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)] // Public field names follow the Node MCP contract.
struct ScanDiagnosticsOutput {
    skipped_files: usize,
    skipped_by_reason: std::collections::BTreeMap<String, usize>,
    skipped_samples: Vec<SkippedSampleOutput>,
}
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
struct SkippedSampleOutput {
    absolute_path: String,
    relative_path: String,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_bytes: Option<u64>,
}
fn scan_diagnostics(
    root: &Path,
    skipped: &[zg_engine::api::index::result::SkippedFile],
    totals: &std::collections::BTreeMap<String, usize>,
) -> ScanDiagnosticsOutput {
    let mut counts: std::collections::BTreeMap<_, _> =
        ["empty", "too_large", "unsupported", "binary"]
            .into_iter()
            .map(|reason| (reason.to_owned(), 0))
            .collect();
    let samples = skipped
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let reason = serde_json::to_value(file.reason)
                .expect("skip reason")
                .as_str()
                .expect("reason name")
                .to_owned();
            *counts.entry(reason.clone()).or_default() += 1;
            (index < 100).then(|| SkippedSampleOutput {
                absolute_path: output_path(&root.join(&file.path)).display().to_string(),
                relative_path: output_path(file.path.strip_prefix(root).unwrap_or(&file.path))
                    .display()
                    .to_string(),
                reason,
                size_bytes: file.size_bytes,
                limit_bytes: file.limit_bytes,
            })
        })
        .collect();
    if !totals.is_empty() {
        counts.extend(totals.clone());
    }
    ScanDiagnosticsOutput {
        skipped_files: counts.values().sum(),
        skipped_by_reason: counts,
        skipped_samples: samples,
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexJobErrorOutput {
    code: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    help: Option<String>,
    origin: ErrorSiteOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    reported_at: Option<ErrorSiteOutput>,
    retryable: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ErrorSiteOutput {
    file: String,
    line: u32,
    column: u32,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexDropOutput {
    root: String,
    removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexStatusOutput {
    status: String,
    compatibility: IndexCompatibilityOutput,
    root: String,
    indexed: bool,
    index_policy: String,
    source: String,
    persistent: PersistentIndexStatusOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<IndexRuntimeStatusOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum IndexCompatibilityOutput {
    Unbuilt,
    Compatible {
        version: u32,
    },
    RebuildRequired {
        actual_version: Option<u32>,
        expected_version: u32,
        reason: String,
    },
}

impl From<IndexCompatibility> for IndexCompatibilityOutput {
    fn from(compatibility: IndexCompatibility) -> Self {
        match compatibility {
            IndexCompatibility::Unbuilt => Self::Unbuilt,
            IndexCompatibility::Compatible { version } => Self::Compatible { version },
            IndexCompatibility::RebuildRequired {
                actual_version,
                expected_version,
                reason,
            } => Self::RebuildRequired {
                actual_version,
                expected_version,
                reason,
            },
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexRuntimeStatusOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    index_status: Option<IndexStatusSnapshotOutput>,
    watcher_active: bool,
    dirty_revision: u64,
    indexed_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_state: Option<IndexJobState>,
    /// Manual job that produced these warnings, even after a watcher refresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    warning_job_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<IndexJobProgressOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion: Option<IndexCompletionOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<IndexJobErrorOutput>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexCompletionOutput {
    completed: usize,
    total: usize,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexStatusSnapshotOutput {
    status: String,
    checked_epoch_ms: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexJobProgressOutput {
    phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_indexed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_failed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct PersistentIndexStatusOutput {
    home: String,
    index_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_index: Option<WorkspaceIndexOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<IndexFilesOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggestion: Option<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct WorkspaceIndexOutput {
    root: String,
    path: String,
    root_paths: Vec<RootSpecOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding: Option<IndexedEmbeddingOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_embedding: Option<IndexedEmbeddingOutput>,
    #[schemars(with = "String", extend("enum" = ["auto", "enabled", "disabled"]))]
    image_indexing: ImageIndexing,
    #[serde(skip_serializing_if = "Option::is_none")]
    fts: Option<IndexedFtsOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index_version: Option<u32>,
    created_time: u64,
    updated_time: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[allow(clippy::struct_excessive_bools)]
struct RootSpecOutput {
    absolute_path: String,
    recursive: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    included_formats: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded_formats: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    globs: Vec<String>,
    insensitive_globs: Vec<String>,
    glob_rules: Vec<GlobInput>,
    #[serde(skip_serializing_if = "is_false")]
    include_hidden: bool,
    use_default_ignores: bool,
    nested_git: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignore_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_depth: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_file_size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "is_false")]
    follow: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexedEmbeddingOutput {
    provider: String,
    model: String,
    dimension: usize,
    metric: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexedFtsOutput {
    tokenizer: String,
    filters: Vec<String>,
    extra_params: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct FailedFileOutput {
    path: String,
    reason: String,
}

impl From<&zg_engine::api::info::result::FailedFile> for FailedFileOutput {
    fn from(file: &zg_engine::api::info::result::FailedFile) -> Self {
        Self {
            path: output_path(&file.path).display().to_string(),
            reason: file.reason.clone(),
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct IndexFilesOutput {
    stored: usize,
    scanned: usize,
    indexed: usize,
    pending: usize,
    failed: usize,
    failed_files: Vec<FailedFileOutput>,
    added: usize,
    modified: usize,
    deleted: usize,
    unchanged: usize,
    entities: u64,
    /// Total source snapshot bytes for successfully indexed files, excluding index storage.
    indexed_size_bytes: u64,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ServerStatusOutput {
    version: String,
    uptime_ms: u64,
    shutting_down: bool,
    active_runtimes: usize,
    queued_jobs: usize,
    running_jobs: usize,
    models: ModelStatusOutput,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ModelStatusOutput {
    loaded: usize,
    active_leases: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeviceInput {
    Auto,
    Cpu,
    Metal,
    Vulkan,
    Cuda,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymbolTypeInput {
    Alias,
    Class,
    Enum,
    Function,
    Interface,
    Module,
    Value,
}

impl From<SymbolTypeInput> for SymbolType {
    fn from(value: SymbolTypeInput) -> Self {
        match value {
            SymbolTypeInput::Alias => Self::Alias,
            SymbolTypeInput::Class => Self::Class,
            SymbolTypeInput::Enum => Self::Enum,
            SymbolTypeInput::Function => Self::Function,
            SymbolTypeInput::Interface => Self::Interface,
            SymbolTypeInput::Module => Self::Module,
            SymbolTypeInput::Value => Self::Value,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FreshnessInput {
    #[default]
    Eventual,
    WaitForFresh,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TimeInput {
    EpochMillis(u64),
    Text(#[schemars(length(max = 128))] String),
}

impl ReadMediaInput {
    fn into_request(self) -> Result<ReadMediaOptions, String> {
        let root = absolute_root(&self.root)?;
        validate_text("handle", &self.handle, 1, 2_048)?;
        let handle = self.handle.trim().to_owned();
        if handle.is_empty() {
            return Err("handle must not be empty".to_owned());
        }
        Ok(ReadMediaOptions {
            root: Some(root),
            handle,
            rendition: match self.rendition {
                MediaRenditionInput::Preview => MediaRendition::Preview,
                MediaRenditionInput::Persisted => MediaRendition::Persisted,
            },
            max_bytes: None,
            max_dimension: None,
        })
    }
}

fn normalize_globs(input: GlobListInput) -> Result<Vec<GlobRule>, String> {
    let rules = match input {
        GlobListInput::Strings(patterns) => patterns
            .into_iter()
            .map(|pattern| GlobInput {
                pattern,
                case_insensitive: false,
            })
            .collect(),
        GlobListInput::Rules(rules) => rules,
    };
    if rules.len() > MAX_PATH_FILTERS {
        return Err(format!("globs accepts at most {MAX_PATH_FILTERS} values"));
    }
    rules
        .into_iter()
        .map(|rule| {
            validate_text("globs.pattern", &rule.pattern, 1, MAX_PATH_CHARS)?;
            Ok(GlobRule {
                pattern: rule.pattern,
                case_insensitive: rule.case_insensitive,
            })
        })
        .collect()
}

fn normalize_types(input: Option<Vec<String>>, field: &str) -> Result<Vec<String>, String> {
    let mut builder = ripgrep::ignore::types::TypesBuilder::new();
    builder.add_defaults();
    let definitions = builder.definitions();
    let values: Vec<_> = normalize_path_list(input, field)?
        .into_iter()
        .map(|value| {
            let name = value.to_lowercase();
            if definitions
                .iter()
                .any(|definition| definition.name() == name)
            {
                return name;
            }
            match name.trim_start_matches('.') {
                "bash" | "zsh" => "sh",
                "cjs" | "jsx" | "mjs" => "js",
                "cp" | "cc" | "cxx" => "cpp",
                "hpp" | "hxx" | "hh" => "h",
                "markdown" | "mdx" => "md",
                "pyi" => "py",
                "rb" => "ruby",
                "rs" => "rust",
                "tsx" => "ts",
                "yml" => "yaml",
                "cpp" | "h" | "js" | "py" | "ts" => name.trim_start_matches('.'),
                _ => &name,
            }
            .to_owned()
        })
        .collect();
    for value in &values {
        builder.select(value);
    }
    builder.build().map_err(|error| error.to_string())?;
    Ok(values)
}

fn normalize_formats(
    input: Option<Vec<String>>,
    field: &str,
) -> Result<Option<Vec<FileFormat>>, String> {
    normalize_filter_names(input, field, FileFormat::parse)
}

fn normalize_categories(
    input: Option<Vec<String>>,
    field: &str,
) -> Result<Option<Vec<FileCategory>>, String> {
    normalize_filter_names(input, field, FileCategory::parse)
}

fn normalize_filter_names<T>(
    input: Option<Vec<String>>,
    field: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<Vec<T>>, String> {
    input
        .map(|values| {
            if values.len() > MAX_PATH_FILTERS {
                return Err(format!("{field} accepts at most {MAX_PATH_FILTERS} values"));
            }
            values
                .into_iter()
                .map(|value| {
                    validate_text(field, &value, 1, MAX_PATH_CHARS)?;
                    parse(&value).ok_or_else(|| format!("unknown {field} value {value:?}"))
                })
                .collect()
        })
        .transpose()
}

impl RelationshipInput {
    fn into_request(self) -> Result<RelationshipOptions, String> {
        let root = absolute_root(&self.root)?;
        let request = RelationshipOptions {
            root: Some(root),
            symbol: self.symbol,
            kinds: Some(vec![zg_engine::api::relationships::GraphEdgeKind::Calls]),
            globs: self
                .globs
                .map(normalize_globs)
                .transpose()?
                .unwrap_or_default(),
            limit: self.limit,
            ..RelationshipOptions::default()
        };
        request
            .validate()
            .map_err(|error| error.message().to_owned())?;
        Ok(request)
    }
}

// The consent preflight and the tool handler must use the same file contents.
#[derive(Clone)]
struct ImageSearch(ContextOptions);

fn validate_query_image(root: &Path, image: &QueryImage) -> Result<(), String> {
    match image {
        QueryImage::Path { path } if !path.is_absolute() => {
            Err("queryImage.path must be an absolute path visible to the server".into())
        }
        QueryImage::Path { path } => {
            validate_scoped_paths(root, std::slice::from_ref(path), "queryImage.path")
        }
        QueryImage::Bytes { format, .. }
            if !matches!(
                format,
                FileFormat::Png | FileFormat::Jpeg | FileFormat::Webp
            ) =>
        {
            Err("queryImage accepts PNG, JPEG or static WebP".into())
        }
        QueryImage::Bytes { .. } => Ok(()),
    }
}

impl DefinitionInput {
    fn into_request(self) -> Result<DefinitionOptions, String> {
        let request = DefinitionOptions {
            root: Some(absolute_root(&self.root)?),
            symbol: self.symbol,
            globs: self
                .globs
                .map(normalize_globs)
                .transpose()?
                .unwrap_or_default(),
            limit: self.limit,
            preview: self.preview,
            ..DefinitionOptions::default()
        };
        request
            .validate()
            .map_err(|error| error.message().to_owned())?;
        Ok(request)
    }
}

impl SearchInput {
    // Preserve the requested name for consent before snapshotting replaces the path with bytes.
    fn relative_query_image_path(&self) -> Option<PathBuf> {
        let QueryImage::Path { path } = self.query_image.as_ref()? else {
            return None;
        };
        path.strip_prefix(self.root.trim()).ok().map(Path::to_owned)
    }

    fn validate_search_limits(&self) -> Result<(), String> {
        if self.embedding_concurrency == Some(0) {
            return Err("embeddingConcurrency must be greater than zero".to_owned());
        }
        if self
            .limit
            .is_some_and(|limit| limit == 0 || limit > MAX_SEARCH_LIMIT)
        {
            return Err(format!("limit must be between 1 and {MAX_SEARCH_LIMIT}"));
        }
        if self.symbol_types.len() > 7 {
            return Err("symbolTypes accepts at most 7 values".to_owned());
        }
        Ok(())
    }

    async fn into_provider_request(
        self,
        supports_background_indexing: bool,
    ) -> Result<ContextOptions, String> {
        let mut options = self.into_request()?;
        if !supports_background_indexing
            && !options.is_pure_fts()
            && options.refresh == Some(RefreshPolicy::Background)
        {
            options.auto_update = false;
            options.refresh = Some(RefreshPolicy::Off);
        }
        if !matches!(options.query_image, Some(QueryImage::Path { .. })) {
            return Ok(options);
        }
        tokio::task::spawn_blocking(move || {
            options
                .snapshot_workspace_query_image()
                .map_err(|error| error.to_string())?;
            Ok(options)
        })
        .await
        .map_err(|error| format!("Could not read query image: {error}"))?
    }

    fn into_request(self) -> Result<ContextOptions, String> {
        let root = absolute_root(&self.root)?;
        self.validate_search_limits()?;

        let mut queries = normalize_optional_one(self.query, "query")?;
        queries.extend(normalize_query_list(self.queries, "queries")?);
        let fts = normalize_query_list(self.fts, "fts")?;
        let vector = normalize_query_list(self.vector, "vector")?;
        let has_text = !(queries.is_empty() && fts.is_empty() && vector.is_empty());
        if let Some(image) = &self.query_image {
            if has_text || self.fuse == Some(true) || self.prefer_symbol == Some(true) {
                return Err(
                    "queryImage cannot be combined with text queries, fuse or preferSymbol".into(),
                );
            }
            validate_query_image(&root, image)?;
        } else if !has_text {
            return Err(
                "zvec_grep_search requires query, queries, fts, vector or queryImage".into(),
            );
        }

        let uses_vectors = self.query_image.is_some() || !queries.is_empty() || !vector.is_empty();
        let routes = fts
            .into_iter()
            .map(|query| ContextRoute {
                mode: ContextRouteMode::Fts,
                query,
            })
            .chain(vector.into_iter().map(|query| ContextRoute {
                mode: ContextRouteMode::Vector,
                query,
            }))
            .collect();
        let auto_update_explicit = self.auto_update.is_some();
        let wait = matches!(self.freshness, FreshnessInput::WaitForFresh);
        // Pure FTS queries default to strictly offline execution (v2.2 §7.3(2), T25).
        let auto_update = wait || self.auto_update.unwrap_or(uses_vectors);
        let refresh = Some(if wait {
            RefreshPolicy::Wait
        } else if auto_update {
            RefreshPolicy::Background
        } else {
            RefreshPolicy::Off
        });

        let request = ContextOptions {
            target_kinds: self.kinds,
            query: None,
            query_image: self.query_image,
            root: Some(root.clone()),
            queries,
            routes,
            fuse: self.fuse.unwrap_or(false),
            limit: self.limit,
            auto_update,
            auto_update_explicit,
            refresh,
            trace: self.trace.unwrap_or(false),
            prefer_symbol: self.prefer_symbol.unwrap_or(false),
            filter: QueryFilter {
                file_types: normalize_types(self.file_types, "fileTypes")?,
                excluded_file_types: normalize_types(
                    self.excluded_file_types,
                    "excludedFileTypes",
                )?,
                globs: self
                    .globs
                    .map(normalize_globs)
                    .transpose()?
                    .unwrap_or_default(),
                included_formats: normalize_formats(self.included_formats, "includedFormats")?
                    .unwrap_or_default(),
                excluded_formats: normalize_formats(self.excluded_formats, "excludedFormats")?
                    .unwrap_or_default(),
                categories: normalize_categories(self.categories, "categories")?
                    .unwrap_or_default(),
                excluded_categories: normalize_categories(
                    self.excluded_categories,
                    "excludedCategories",
                )?
                .unwrap_or_default(),
                modified_after_epoch_ms: parse_optional_time(self.modified_after, "modifiedAfter")?,
                modified_before_epoch_ms: parse_optional_time(
                    self.modified_before,
                    "modifiedBefore",
                )?,
                symbol_types: self.symbol_types.into_iter().map(Into::into).collect(),
            },
            embedding_concurrency: self.embedding_concurrency,
            configured_endpoints_only: true,
            ..ContextOptions::default()
        };
        if request
            .filter
            .modified_after_epoch_ms
            .zip(request.filter.modified_before_epoch_ms)
            .is_some_and(|(after, before)| after > before)
        {
            return Err("modifiedAfter must not be later than modifiedBefore".to_owned());
        }
        Ok(request)
    }
}

impl From<DeviceInput> for Device {
    fn from(value: DeviceInput) -> Self {
        match value {
            DeviceInput::Auto => Self::Auto,
            DeviceInput::Cpu => Self::Cpu,
            DeviceInput::Metal => Self::Metal,
            DeviceInput::Vulkan => Self::Vulkan,
            DeviceInput::Cuda => Self::Cuda,
        }
    }
}

impl EmbeddingRoutesInput {
    fn validated(mut self) -> Result<Self, String> {
        if self.text.is_none() && self.image.is_none() {
            return Err("embeddingRoutes must specify text or image".to_owned());
        }
        for (key, value) in [("text", &mut self.text), ("image", &mut self.image)] {
            if let Some(reference) = value {
                *reference = reference.trim().to_owned();
                validate_text(&format!("embeddingRoutes.{key}"), reference, 1, 256)?;
                if reference.contains('=') {
                    return Err(format!("embeddingRoutes.{key} expects a model name"));
                }
            }
        }
        Ok(self)
    }
}

impl IndexInput {
    fn validate_credentials(&self) -> Result<(), String> {
        if let Some(endpoint) = &self.endpoint {
            validate_text("endpoint", endpoint, 1, 2_048)?;
            let valid = endpoint.parse::<http::Uri>().is_ok_and(|uri| {
                matches!(uri.scheme_str(), Some("http" | "https")) && uri.authority().is_some()
            });
            if !valid {
                return Err("endpoint must be an absolute HTTP(S) URL".to_owned());
            }
        }
        Ok(())
    }

    fn into_request(self) -> Result<IndexToolRequest, String> {
        let root = absolute_root(&self.root)?;
        if self.embedding_concurrency == Some(0) {
            return Err("embeddingConcurrency must be greater than zero".to_owned());
        }
        if self.drop.unwrap_or(false) {
            if self.has_index_options() {
                return Err(
                    "drop: true cannot be combined with indexing, model, filter, wait, or debug options"
                        .to_owned(),
                );
            }
            return Ok(IndexToolRequest::Drop(InfoOptions {
                root: Some(root),
                include_status: false,
                include_counts: false,
            }));
        }
        self.validate_credentials()?;

        let scan = ScanRulesUpdate {
            globs: self.globs.map(normalize_globs).transpose()?,
            included_formats: normalize_formats(self.included_formats, "includedFormats")?,
            excluded_formats: normalize_formats(self.excluded_formats, "excludedFormats")?,
            include_hidden: self.include_hidden,
            use_default_ignores: self.use_default_ignores,
            nested_git: self.nested_git,
            ignore_files: self
                .ignore_files
                .map(|paths| {
                    normalize_path_list(Some(paths), "ignoreFiles")
                        .map(|paths| paths.into_iter().map(PathBuf::from).collect())
                })
                .transpose()?,
            max_depth: self.max_depth,
            max_file_size_bytes: self.max_file_size_bytes,
            follow_symlinks: self.follow_symlinks,
            ..Default::default()
        };
        if let Some(paths) = &scan.ignore_files {
            validate_scoped_paths(&root, paths, "ignore file")?;
        }
        let routes = self
            .embedding_routes
            .map(EmbeddingRoutesInput::validated)
            .transpose()?
            .unwrap_or_default();
        let embedding = if let Some(reference) = self.embedding {
            let reference = reference.trim().to_owned();
            validate_text("embedding", &reference, 1, 256)?;
            Some(EmbeddingModelSpec {
                reference,
                revision: None,
                cache_dir: None,
                endpoint: self.endpoint.clone(),
                device: self.device.map_or(Device::Auto, Into::into),
            })
        } else {
            None
        };
        Ok(IndexToolRequest::Index {
            options: Box::new(IndexOptions {
                index_dir: self
                    .index_dir
                    .map(|path| {
                        let path = PathBuf::from(path);
                        if !path.is_absolute() {
                            return Err("indexDir must be an absolute directory".to_owned());
                        }
                        Ok(path)
                    })
                    .transpose()?,
                root: Some(root),
                rebuild: self.rebuild.unwrap_or(false),
                graph_indexing: self.graph_indexing,
                auto_code_filter: self.auto_code_filter,
                fts: zg_engine::config::fts_languages::resolve(
                    self.fts_lang.as_deref(),
                    self.fts_tokenizer,
                    self.fts_filters,
                    self.fts_extra_params,
                )
                .map_err(|error| error.to_string())?,
                reset_paths: self.reset_paths.unwrap_or(false),
                scan,
                embedding,
                text_embedding: routes.text,
                image_embedding: routes.image,
                image_indexing: self.image_indexing,
                endpoint: self.endpoint,
                device: self.device.map(Into::into),
                configured_endpoints_only: true,
                embedding_concurrency: self.embedding_concurrency,
                ..IndexOptions::default()
            }),
            wait: self.wait.unwrap_or(false),
            debug: self.debug.unwrap_or(false),
        })
    }

    fn has_index_options(&self) -> bool {
        self.index_dir.is_some()
            || self.device.is_some()
            || self.endpoint.is_some()
            || self.embedding.is_some()
            || self.embedding_routes.is_some()
            || self.image_indexing.is_some()
            || self.rebuild.is_some()
            || self.graph_indexing.is_some()
            || self.fts_lang.is_some()
            || self.fts_tokenizer.is_some()
            || self.fts_filters.is_some()
            || self.auto_code_filter.is_some()
            || self.fts_extra_params.is_some()
            || self.reset_paths.is_some()
            || self.included_formats.is_some()
            || self.excluded_formats.is_some()
            || self.globs.is_some()
            || self.include_hidden.is_some()
            || self.use_default_ignores.is_some()
            || self.nested_git.is_some()
            || self.ignore_files.is_some()
            || self.max_depth.is_some()
            || self.max_file_size_bytes.is_some()
            || self.follow_symlinks.is_some()
            || self.embedding_concurrency.is_some()
            || self.debug.is_some()
            || self.wait.is_some()
    }
}

impl RgInput {
    fn into_request(self) -> Result<ParsedRgArgs, String> {
        let root = absolute_root(&self.root)?;
        validate_text("command", &self.command, 1, MAX_QUERY_CHARS)?;
        let (args, limit) = parse_rg_command(&self.command)?;
        let mut parsed = parse_rg_args(&args, true).map_err(|error| error.to_string())?;
        let request = &mut parsed.request;
        if request.follow {
            return Err(
                "rg command option \"--follow\" (-L) is not supported by the MCP tool".to_owned(),
            );
        }
        request.limit = limit;
        validate_scoped_paths(&root, &request.rg_paths, "search path")?;
        if !parsed.files {
            validate_scoped_paths(&root, &request.rg_options.pattern_files, "pattern file")?;
        }
        validate_scoped_paths(&root, &request.ignore_files, "ignore file")?;
        request.root = Some(root);
        Ok(parsed)
    }
}

fn absolute_root(value: &str) -> Result<PathBuf, String> {
    validate_text("root", value, 1, MAX_PATH_CHARS)?;
    let root = PathBuf::from(value.trim());
    if !root.is_absolute() {
        return Err("root must be an absolute path".to_owned());
    }
    if root
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err("root must not contain parent-directory components".to_owned());
    }
    Ok(root)
}

fn validate_scoped_paths(root: &Path, paths: &[PathBuf], kind: &str) -> Result<(), String> {
    for path in paths {
        if path
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(format!(
                "{kind} {} escapes the workspace root",
                output_path(path).display()
            ));
        }
        if path.is_absolute() && !path.starts_with(root) {
            return Err(format!(
                "{kind} {} is outside the workspace root",
                output_path(path).display()
            ));
        }
    }
    Ok(())
}

fn parse_rg_command(command: &str) -> Result<(Vec<String>, Option<usize>), String> {
    let mut tokens = scan_rg_command(command)?;
    let mut limit = None;
    if let Some(pipe) = tokens.iter().rposition(|token| token == "|") {
        limit = Some(parse_head_limit(&tokens[pipe + 1..])?);
        tokens.truncate(pipe);
    }
    if tokens.ends_with(&["2".to_owned(), ">".to_owned(), "/dev/null".to_owned()]) {
        tokens.truncate(tokens.len() - 3);
    }
    if let Some(operator) = tokens
        .iter()
        .find(|token| matches!(token.as_str(), "|" | ">"))
    {
        return Err(format!(
            "rg command does not support shell operator {operator:?}"
        ));
    }
    if tokens.first().map(String::as_str) != Some("rg") {
        return Err("rg command must start with \"rg\"".to_owned());
    }
    if tokens.len() == 1 {
        return Err("rg command requires a pattern".to_owned());
    }
    Ok((tokens.split_off(1), limit))
}

fn scan_rg_command(command: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut token_started = false;
    let mut quote = None;
    let mut escaping = false;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if character == '\0' {
            return Err("rg command cannot contain NUL characters".to_owned());
        }
        if matches!(character, '\n' | '\r') {
            return Err("rg command must be a single command on one line".to_owned());
        }
        if escaping {
            token.push(character);
            token_started = true;
            escaping = false;
            continue;
        }
        if quote == Some('\'') {
            if character == '\'' {
                quote = None;
            } else {
                token.push(character);
            }
            token_started = true;
            continue;
        }
        if quote == Some('"') {
            if character == '"' {
                quote = None;
            } else if character == '\\' {
                let Some(next) = characters.peek().copied() else {
                    return Err("rg command ends with an incomplete escape".to_owned());
                };
                if matches!(next, '"' | '\\' | '$' | '`') {
                    token.push(next);
                    characters.next();
                } else {
                    token.push(character);
                }
            } else if character == '`'
                || (character == '$' && matches!(characters.peek(), Some('(' | '{')))
            {
                return Err("rg command does not support shell expansion".to_owned());
            } else {
                token.push(character);
            }
            token_started = true;
            continue;
        }
        if character.is_whitespace() {
            finish_token(&mut tokens, &mut token, &mut token_started);
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = Some(character);
            token_started = true;
            continue;
        }
        if character == '\\' {
            if cfg!(windows) {
                token.push(character);
            } else {
                escaping = true;
            }
            token_started = true;
            continue;
        }
        if matches!(character, '|' | '>') {
            finish_token(&mut tokens, &mut token, &mut token_started);
            tokens.push(character.to_string());
            continue;
        }
        if matches!(character, '&' | ';' | '<' | '(' | ')') {
            return Err(format!(
                "rg command does not support shell operator {character:?}"
            ));
        }
        if character == '`' || (character == '$' && matches!(characters.peek(), Some('(' | '{'))) {
            return Err("rg command does not support shell expansion".to_owned());
        }
        token.push(character);
        token_started = true;
    }
    if escaping {
        return Err("rg command ends with an incomplete escape".to_owned());
    }
    if let Some(quote) = quote {
        return Err(format!("rg command has an unclosed {quote} quote"));
    }
    finish_token(&mut tokens, &mut token, &mut token_started);
    Ok(tokens)
}

fn finish_token(tokens: &mut Vec<String>, token: &mut String, started: &mut bool) {
    if *started {
        tokens.push(std::mem::take(token));
        *started = false;
    }
}

fn parse_head_limit(tokens: &[String]) -> Result<usize, String> {
    if tokens.first().map(String::as_str) != Some("head") {
        return Err("rg command only supports a trailing | head output bound".to_owned());
    }
    let raw = match tokens {
        [_] => "10",
        [_, value] if value.starts_with('-') => &value[1..],
        [_, option, value] if option == "-n" => value,
        _ => return Err("rg command only supports a trailing | head output bound".to_owned()),
    };
    let limit = raw
        .parse::<usize>()
        .map_err(|_| "rg command head limit must be a positive integer".to_owned())?;
    if limit == 0 {
        return Err("rg command head limit must be a positive integer".to_owned());
    }
    Ok(limit)
}

fn normalize_optional_one(value: Option<String>, name: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    validate_text(name, &value, 0, MAX_QUERY_CHARS)?;
    let value = value.trim();
    Ok((!value.is_empty())
        .then(|| value.to_owned())
        .into_iter()
        .collect())
}

fn normalize_query_list(value: Option<Vec<String>>, name: &str) -> Result<Vec<String>, String> {
    normalize_string_list(value, name, MAX_QUERY_GROUPS, MAX_QUERY_CHARS)
}

fn normalize_path_list(value: Option<Vec<String>>, name: &str) -> Result<Vec<String>, String> {
    normalize_string_list(value, name, MAX_PATH_FILTERS, MAX_PATH_CHARS)
}

fn normalize_string_list(
    value: Option<Vec<String>>,
    name: &str,
    max_items: usize,
    max_chars: usize,
) -> Result<Vec<String>, String> {
    let values = value.unwrap_or_default();
    if values.len() > max_items {
        return Err(format!("{name} accepts at most {max_items} values"));
    }
    for value in &values {
        validate_text(name, value, 0, max_chars)?;
    }
    Ok(values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect())
}

fn validate_text(name: &str, value: &str, min: usize, max: usize) -> Result<(), String> {
    let length = value.encode_utf16().count();
    if length < min || length > max {
        return Err(format!(
            "{name} must contain between {min} and {max} characters"
        ));
    }
    Ok(())
}

fn parse_optional_time(value: Option<TimeInput>, name: &str) -> Result<Option<u64>, String> {
    value.map(|value| parse_time(value, name)).transpose()
}

fn parse_time(value: TimeInput, name: &str) -> Result<u64, String> {
    if let TimeInput::EpochMillis(value) = value {
        return Ok(value);
    }
    let TimeInput::Text(value) = value else {
        unreachable!();
    };
    validate_text(name, &value, 0, 128)?;
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value
            .parse()
            .map_err(|_| format!("{name} requires a valid epoch millisecond value"));
    }
    if let Ok(value) = DateTime::parse_from_rfc3339(&value) {
        return epoch_millis(value.timestamp_millis(), name);
    }
    if let Ok(value) = DateTime::parse_from_rfc2822(&value) {
        return epoch_millis(value.timestamp_millis(), name);
    }
    if let Ok(date) = NaiveDate::parse_from_str(&value, "%Y-%m-%d") {
        let local = date
            .and_hms_opt(0, 0, 0)
            .and_then(|date_time| {
                Local
                    .from_local_datetime(&date_time)
                    .single()
                    .or_else(|| Local.from_local_datetime(&date_time).earliest())
            })
            .ok_or_else(|| format!("{name} is not a valid local date"))?;
        return epoch_millis(local.timestamp_millis(), name);
    }
    Err(format!(
        "{name} requires an epoch millisecond value or an RFC 3339/RFC 2822/date value"
    ))
}

fn epoch_millis(value: i64, name: &str) -> Result<u64, String> {
    u64::try_from(value).map_err(|_| format!("{name} must not be before the Unix epoch"))
}

fn error_result(error: &EngineError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "{}\nretryable: {}",
        error.report(),
        error.is_retryable()
    ))])
}

fn output_schema<T: JsonSchema>() -> Arc<rmcp::model::JsonObject> {
    // Output schemas must reflect serde's serialization and field omission rules.
    let schema = schemars::generate::SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<T>();
    Arc::new(
        schema
            .as_object()
            .expect("MCP output schema must be an object")
            .clone(),
    )
}

fn relationship_result_to_tool_result(
    result: &RelationshipResult,
    direction: Direction,
) -> CallToolResult {
    let mut bytes = Vec::new();
    zg_app::write_relationships(
        &mut bytes,
        result,
        direction,
        zg_app::ColorMode::Never,
        false,
    )
    .expect("writing relationships to a byte buffer cannot fail");
    let text = String::from_utf8(bytes).expect("relationship output is UTF-8");
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn structured_result(value: impl Serialize) -> CallToolResult {
    match serde_json::to_value(value) {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
            result.structured_content = Some(value);
            result
        }
        Err(error) => CallToolResult::error(vec![ContentBlock::text(format!(
            "error_code: {}\nerror_message: failed to serialize tool result: {error}",
            EngineError::INTERNAL
        ))]),
    }
}

fn request_root(root: Option<&Path>) -> PathBuf {
    root.map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn index_operation_to_result(reply: &IndexOperationResult, debug: bool) -> CallToolResult {
    structured_result(IndexOutput {
        root: output_path(&reply.root).display().to_string(),
        job_id: reply.job_id.clone(),
        state: match reply.state {
            IndexOperationState::Queued => IndexJobState::Queued,
            IndexOperationState::Running => IndexJobState::Running,
            IndexOperationState::Succeeded => IndexJobState::Succeeded,
            IndexOperationState::Failed => IndexJobState::Failed,
            IndexOperationState::Cancelled => IndexJobState::Cancelled,
        },
        reused: reply.reused,
        action: Some(IndexActionOutput::Index),
        dropped: None,
        error: reply.error.as_ref().map(index_job_error_output),
        warnings: reply
            .result
            .as_ref()
            .map(|result| result.warnings.clone())
            .unwrap_or_default(),
        failed_files: reply.result.as_ref().map_or_else(Vec::new, |result| {
            result
                .failed_files
                .iter()
                .map(FailedFileOutput::from)
                .collect()
        }),
        scan_diagnostics: reply
            .result
            .as_ref()
            .filter(|_| debug)
            .map(|result| scan_diagnostics(&reply.root, &result.skipped, &result.skipped_counts)),
        debug: reply.result.as_ref().filter(|_| debug).map(|result| {
            let mut diagnostics = result.clone();
            diagnostics.skipped.truncate(100);
            for file in &mut diagnostics.skipped {
                file.path = output_path(&file.path).to_path_buf();
            }
            for file in &mut diagnostics.failed_files {
                file.path = output_path(&file.path).to_path_buf();
            }
            serde_json::json!(diagnostics)
        }),
    })
}

fn drop_result_to_index_result(root: &Path, result: &DropResult) -> CallToolResult {
    let notice = zg_app::drop_cleanup_notice(root, result);
    structured_result(IndexOutput {
        root: output_path(root).display().to_string(),
        job_id: "drop".to_owned(),
        state: IndexJobState::Succeeded,
        reused: false,
        action: Some(IndexActionOutput::Drop),
        dropped: Some(result.removed),
        error: None,
        failed_files: Vec::new(),
        warnings: notice.into_iter().collect(),
        debug: None,
        scan_diagnostics: None,
    })
}

fn drop_result_to_result(root: &Path, result: &DropResult) -> CallToolResult {
    let notice = zg_app::drop_cleanup_notice(root, result);
    structured_result(IndexDropOutput {
        root: output_path(root).display().to_string(),
        removed: result.removed,
        notice,
    })
}

fn info_result_to_tool_result(
    reply: InfoResult,
    runtime: Option<IndexRuntimeSnapshot>,
    warnings: Option<(String, Vec<String>)>,
) -> CallToolResult {
    let mut output = IndexStatusOutput::from(reply);
    output.runtime = runtime.map(IndexRuntimeStatusOutput::from);
    if let (Some(runtime), Some((job_id, warnings))) = (&mut output.runtime, warnings) {
        runtime.warning_job_id = Some(job_id);
        runtime.warnings = warnings;
    }
    structured_result(output)
}

impl From<InfoResult> for IndexStatusOutput {
    fn from(reply: InfoResult) -> Self {
        let status = reply.index_status().as_str().to_owned();
        let workspace_index = reply.workspace_index.map(|info| WorkspaceIndexOutput {
            root: output_path(&info.root).display().to_string(),
            path: output_path(&info.path).display().to_string(),
            root_paths: vec![RootSpecOutput::new(&info.root, &info.scan)],
            embedding: info.embedding.map(Into::into),
            image_embedding: info.image_embedding.map(Into::into),
            image_indexing: info.image_indexing,
            fts: info.fts.map(|fts| IndexedFtsOutput {
                tokenizer: fts.tokenizer,
                filters: fts.filters,
                extra_params: fts.extra_params,
            }),
            index_version: info.index_version,
            created_time: info.created_epoch_ms,
            updated_time: info.updated_epoch_ms,
        });
        let files = reply.status.map(|status| IndexFilesOutput {
            stored: status.files_stored,
            scanned: status.files_scanned,
            indexed: status.files_indexed,
            pending: status.files_pending,
            failed: status.files_failed,
            failed_files: status
                .failed_files
                .iter()
                .map(FailedFileOutput::from)
                .collect(),
            added: status.files_added,
            modified: status.files_modified,
            deleted: status.files_deleted,
            unchanged: status.files_unchanged,
            entities: status.entities_indexed,
            indexed_size_bytes: status.indexed_size_bytes,
        });
        Self {
            root: output_path(&reply.root).display().to_string(),
            indexed: reply.indexed,
            compatibility: reply.compatibility.into(),
            status,
            index_policy: index_policy_label(reply.index_policy).to_owned(),
            source: match reply.source {
                InfoSource::Index => "index",
                InfoSource::Unindexed => "unindexed",
            }
            .to_owned(),
            persistent: PersistentIndexStatusOutput {
                home: output_path(&reply.home).display().to_string(),
                index_path: output_path(&reply.index_path).display().to_string(),
                workspace_index,
                files,
                suggestion: reply.suggestion,
            },
            runtime: None,
        }
    }
}

impl From<IndexRuntimeSnapshot> for IndexRuntimeStatusOutput {
    fn from(runtime: IndexRuntimeSnapshot) -> Self {
        let baseline = runtime
            .index_status
            .as_ref()
            .or(runtime.completion_baseline.as_ref())
            .and_then(|snapshot| snapshot.stats.as_ref())
            .map(|stats| IndexCompletionOutput {
                completed: stats.files_unchanged,
                total: stats.files_scanned,
            });
        let completion = if runtime.job_state == Some(IndexOperationState::Running) {
            let succeeded = runtime.progress.as_ref().and_then(|progress| {
                progress
                    .files_indexed
                    .map(|indexed| indexed.saturating_sub(progress.files_failed.unwrap_or(0)))
            });
            match baseline {
                Some(baseline) => Some(IndexCompletionOutput {
                    completed: baseline
                        .completed
                        .saturating_add(succeeded.unwrap_or(0))
                        .min(baseline.total),
                    total: baseline.total,
                }),
                None => runtime.progress.as_ref().and_then(|progress| {
                    Some(IndexCompletionOutput {
                        completed: succeeded?,
                        total: progress.files_total?,
                    })
                }),
            }
        } else {
            baseline
        };
        Self {
            completion,
            index_status: runtime
                .index_status
                .map(|snapshot| IndexStatusSnapshotOutput {
                    status: snapshot.status.as_str().to_owned(),
                    checked_epoch_ms: snapshot.checked_epoch_ms,
                }),
            watcher_active: runtime.watcher_active,
            dirty_revision: runtime.dirty_revision,
            indexed_revision: runtime.indexed_revision,
            active_job_id: runtime.active_job_id,
            job_state: runtime.job_state.map(index_job_state),
            warning_job_id: None,
            warnings: Vec::new(),
            progress: runtime.progress.map(|progress| IndexJobProgressOutput {
                phase: match progress.phase {
                    zg_engine::api::index::progress::IndexProgressPhase::Scanning => "scanning",
                    zg_engine::api::index::progress::IndexProgressPhase::Indexing => "indexing",
                    zg_engine::api::index::progress::IndexProgressPhase::Finalizing => "finalizing",
                    zg_engine::api::index::progress::IndexProgressPhase::Done => "done",
                }
                .to_owned(),
                files_total: progress.files_total,
                files_indexed: progress.files_indexed,
                files_failed: progress.files_failed,
                detail: progress.detail,
            }),
            error: runtime.error.as_ref().map(index_job_error_output),
        }
    }
}

fn index_job_error_output(error: &IndexOperationError) -> IndexJobErrorOutput {
    IndexJobErrorOutput {
        code: error.report.code.clone(),
        message: error.report.message.clone(),
        help: error.report.help.clone(),
        origin: error_site_output(&error.report.origin),
        reported_at: error.report.reported_at.as_ref().map(error_site_output),
        retryable: error.retryable,
    }
}

fn error_site_output(site: &ErrorSite) -> ErrorSiteOutput {
    ErrorSiteOutput {
        file: output_path(Path::new(&site.file)).display().to_string(),
        line: site.line,
        column: site.column,
    }
}

const fn index_job_state(state: IndexOperationState) -> IndexJobState {
    match state {
        IndexOperationState::Queued => IndexJobState::Queued,
        IndexOperationState::Running => IndexJobState::Running,
        IndexOperationState::Succeeded => IndexJobState::Succeeded,
        IndexOperationState::Failed => IndexJobState::Failed,
        IndexOperationState::Cancelled => IndexJobState::Cancelled,
    }
}

impl From<zg_engine::api::info::result::WorkspaceIndexEmbedding> for IndexedEmbeddingOutput {
    fn from(embedding: zg_engine::api::info::result::WorkspaceIndexEmbedding) -> Self {
        Self {
            provider: embedding.provider,
            model: embedding.model,
            dimension: embedding.dimension,
            metric: embedding.metric,
        }
    }
}

impl RootSpecOutput {
    fn new(root: &Path, scan: &ScanRules) -> Self {
        Self {
            absolute_path: output_path(root).display().to_string(),
            recursive: true,
            included_formats: scan
                .included_formats()
                .iter()
                .map(|format| format.as_str().to_owned())
                .collect(),
            excluded_formats: scan
                .excluded_formats()
                .iter()
                .map(|format| format.as_str().to_owned())
                .collect(),
            globs: scan
                .globs()
                .iter()
                .filter(|rule| !rule.case_insensitive)
                .map(|rule| rule.pattern.clone())
                .collect(),
            insensitive_globs: scan
                .globs()
                .iter()
                .filter(|rule| rule.case_insensitive)
                .map(|rule| rule.pattern.clone())
                .collect(),
            glob_rules: scan.globs().iter().cloned().map(Into::into).collect(),
            include_hidden: scan.include_hidden(),
            use_default_ignores: scan.use_default_ignores(),
            nested_git: scan.nested_git(),
            ignore_files: scan
                .ignore_files()
                .map(|path| output_path(path).display().to_string())
                .collect(),
            max_depth: scan.max_depth(),
            max_file_size_bytes: scan.max_file_size_bytes(),
            follow: scan.follow_symlinks(),
        }
    }
}

impl From<ServerStatusSnapshot> for ServerStatusOutput {
    fn from(status: ServerStatusSnapshot) -> Self {
        Self {
            version: status.version,
            uptime_ms: status.uptime_ms,
            shutting_down: status.shutting_down,
            active_runtimes: status.active_runtimes,
            queued_jobs: status.queued_jobs,
            running_jobs: status.running_jobs,
            models: ModelStatusOutput {
                loaded: status.loaded_models,
                active_leases: status.active_model_leases,
            },
        }
    }
}

fn index_policy_label(policy: WorkspaceIndexPolicy) -> &'static str {
    match policy {
        WorkspaceIndexPolicy::Enabled => "enabled",
        WorkspaceIndexPolicy::Disabled => "disabled",
        WorkspaceIndexPolicy::Uninitialized => "uninitialized",
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

fn context_result_to_tool_result(reply: &ContextResult) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(rg_format::format(reply))]);
    result.structured_content = Some(search_format::structured_rg_payload(reply));
    result
}

#[cfg(test)]
fn search_result_to_tool_result(reply: &ContextResult, preview: SearchPreview) -> CallToolResult {
    search_result_to_tool_result_with_budget(reply, preview, MAX_SEARCH_SERIALIZED_RESPONSE_BYTES)
}

fn search_result_to_tool_result_with_budget(
    reply: &ContextResult,
    preview: SearchPreview,
    max_serialized_response_bytes: usize,
) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(
        search_format::format_search_result(reply, preview),
    )]);
    result.structured_content = Some(search_format::structured_search_payload(reply));
    if !reply.stage_traces.is_empty() {
        // Keep observations out of the agent-visible search text. The caller owns
        // any aggregation and persistence; the stdio bridge forwards this metadata.
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "zg_stage_trace".to_owned(),
            serde_json::json!(reply.stage_traces),
        );
        result.meta = Some(rmcp::model::MetaObject(metadata));
    }
    fit_search_result_to_budget(reply, preview, None, result, max_serialized_response_bytes)
}

fn serialized_tool_result_len(result: &CallToolResult) -> usize {
    serde_json::to_vec(result).map_or(usize::MAX, |bytes| bytes.len())
}

fn count_result_items(reply: &ContextResult) -> usize {
    if reply.group_results.is_empty() {
        reply.items.len()
    } else {
        reply
            .group_results
            .iter()
            .map(|group| group.items.len())
            .sum()
    }
}

/// Keep the first `keep_items` complete items across `items` or `group_results` while preserving
/// original `group_idx` coordinates for `MediaDeliveryPlan` lookups. Returns `(sliced, omitted)`.
fn slice_context_result_items(reply: &ContextResult, keep_items: usize) -> (ContextResult, usize) {
    let mut sliced = reply.clone();
    sliced.stage_traces.clear();
    if sliced.group_results.is_empty() {
        let total = sliced.items.len();
        let keep = keep_items.min(total);
        sliced.items.truncate(keep);
        (sliced, total - keep)
    } else {
        let mut remaining = keep_items;
        let mut omitted = 0usize;
        for group in &mut sliced.group_results {
            if remaining == 0 {
                omitted += group.items.len();
                group.items.clear();
            } else if group.items.len() <= remaining {
                remaining -= group.items.len();
            } else {
                omitted += group.items.len() - remaining;
                group.items.truncate(remaining);
                remaining = 0;
            }
        }
        (sliced, omitted)
    }
}

fn first_result_item(
    reply: &ContextResult,
) -> Option<(usize, usize, &zg_engine::api::context::result::ContextItem)> {
    if reply.group_results.is_empty() {
        reply.items.first().map(|item| (0, 0, item))
    } else {
        reply
            .group_results
            .iter()
            .enumerate()
            .find_map(|(g_idx, group)| group.items.first().map(|item| (g_idx, 0, item)))
    }
}

fn append_budget_notice(
    text: &mut String,
    omitted_items: usize,
    max_serialized_response_bytes: usize,
) {
    use std::fmt::Write as _;

    if !text.ends_with('\n') {
        text.push('\n');
    }
    if omitted_items > 0 {
        let noun = if omitted_items == 1 {
            "result"
        } else {
            "results"
        };
        let _ = write!(
            text,
            "... [{omitted_items} additional {noun} omitted; response truncated to fit {max_serialized_response_bytes}-byte serialized budget]"
        );
    } else {
        let _ = write!(
            text,
            "... [response truncated to fit {max_serialized_response_bytes}-byte serialized budget]"
        );
    }
}

/// Structure-aware enforcement of `max_serialized_response_bytes` on the ACTUAL serialized
/// `CallToolResult` JSON, preserving S07 `preview_pages` provenance and complete media handles
/// (never raw-byte chopping formatted text containing `preview_pages:` or `handle=`, S07 / S08).
///
/// Degradation ladder:
/// 1. Drop optional `zg_stage_trace` metadata.
/// 2. Drop non-text blocks and the redundant trailing `\nattached_media:\n...` summary block.
/// 3. Trim complete trailing result items wholesale (binary search on kept item count).
/// 4. On the single remaining item that still exceeds budget:
///    - Trim complete trailing media records wholesale (never split mid-handle).
///    - Structurally truncate `CompactPreview` visible UTF-8 source bytes and re-render so
///      `preview_pages` is recomputed from the final visible source spans (with and without
///      optional `extraction_warnings`).
/// 5. Extreme tiny-budget fallback emitting only a clean truncation notice (zero stale pages/handles).
#[allow(clippy::too_many_lines)]
fn fit_search_result_to_budget(
    reply: &ContextResult,
    preview: SearchPreview,
    media_plan: Option<&zg_app::MediaDeliveryPlan>,
    mut result: CallToolResult,
    max_serialized_response_bytes: usize,
) -> CallToolResult {
    if serialized_tool_result_len(&result) <= max_serialized_response_bytes {
        return result;
    }

    // Step 1: Drop optional stage trace metadata first so agent-visible search text stays intact.
    if result.meta.is_some() {
        result.meta = None;
        if serialized_tool_result_len(&result) <= max_serialized_response_bytes {
            return result;
        }
    }

    // Step 2: Drop any non-text blocks and the redundant trailing `attached_media:` summary
    // (per-item media lines already retain complete handles and locations).
    if result.content.len() > 1 {
        result.content.truncate(1);
        if serialized_tool_result_len(&result) <= max_serialized_response_bytes {
            return result;
        }
    }
    if let Some(ContentBlock::Text(text_block)) = result.content.first_mut()
        && let Some(idx) = text_block.text.find("\nattached_media:\n")
    {
        use std::fmt::Write as _;

        text_block.text.truncate(idx);
        let _ = writeln!(
            text_block.text,
            "\n[attached_media summary omitted; response truncated to fit {max_serialized_response_bytes}-byte serialized budget]"
        );
        if serialized_tool_result_len(&result) <= max_serialized_response_bytes {
            return result;
        }
    }

    // Step 3: Prefer trimming complete trailing result items wholesale before shortening any item.
    let total_items = count_result_items(reply);
    if total_items > 1 {
        let render_kept = |keep: usize| -> CallToolResult {
            let (sliced, omitted_items) = slice_context_result_items(reply, keep);
            let mut text = search_format::format_search_result_with_overrides(
                &sliced, preview, media_plan, None, true,
            );
            append_budget_notice(&mut text, omitted_items, max_serialized_response_bytes);
            let mut candidate = CallToolResult::success(vec![ContentBlock::text(text)]);
            candidate.structured_content = Some(search_format::structured_search_payload(&sliced));
            candidate
        };
        let mut lo = 1usize;
        let mut hi = total_items - 1;
        let mut best: Option<CallToolResult> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let candidate = render_kept(mid);
            if serialized_tool_result_len(&candidate) <= max_serialized_response_bytes {
                best = Some(candidate);
                lo = mid + 1;
            } else {
                if mid <= 1 {
                    break;
                }
                hi = mid - 1;
            }
        }
        if let Some(fitted) = best {
            return fitted;
        }
    }

    // Step 4: Only the first item remains and still exceeds budget.
    if total_items >= 1 {
        let (single_reply, omitted_items) = slice_context_result_items(reply, 1);
        if let Some((g_idx, i_idx, item)) = first_result_item(&single_reply) {
            let render_single = |overrides: &zg_app::CompactRenderOverrides,
                                 include_warnings: bool|
             -> CallToolResult {
                let mut text = search_format::format_search_result_with_overrides(
                    &single_reply,
                    preview,
                    media_plan,
                    Some(overrides),
                    include_warnings,
                );
                append_budget_notice(&mut text, omitted_items, max_serialized_response_bytes);
                CallToolResult::success(vec![ContentBlock::text(text)])
            };

            // Step 4a: First trim complete trailing media records wholesale (never split mid-handle).
            if !item.media.is_empty() {
                let mut lo = 0usize;
                let mut hi = item.media.len() - 1;
                let mut best: Option<CallToolResult> = None;
                while lo <= hi {
                    let mid = lo + (hi - lo) / 2;
                    let mut overrides = zg_app::CompactRenderOverrides::default();
                    overrides.item_max_media.insert((g_idx, i_idx), mid);
                    let candidate = render_single(&overrides, true);
                    if serialized_tool_result_len(&candidate) <= max_serialized_response_bytes {
                        best = Some(candidate);
                        lo = mid + 1;
                    } else {
                        if mid == 0 {
                            break;
                        }
                        hi = mid - 1;
                    }
                }
                if let Some(fitted) = best {
                    return fitted;
                }
            }

            // Step 4b: Structurally shorten `CompactPreview` visible UTF-8 source bytes and
            // re-render so `preview_pages` is recomputed strictly from the final visible spans.
            // Two-phase search avoids the 3-byte trailing `"..."` non-monotonic step at line ends:
            // phase 1 finds the maximum count of complete lines; phase 2 extends into the next
            // line only when a truncated prefix strictly fits within budget.
            let base_preview =
                zg_app::preview::compact_preview(item, matches!(preview, SearchPreview::Short));
            let boundaries = base_preview.line_boundary_source_bytes();
            let search_preview = |include_warnings: bool| -> Option<CallToolResult> {
                let make_overrides = |src_cap: Option<usize>| {
                    let mut overrides = zg_app::CompactRenderOverrides::default();
                    if !item.media.is_empty() {
                        overrides.item_max_media.insert((g_idx, i_idx), 0);
                    }
                    if let Some(cap) = src_cap {
                        overrides.item_max_source_bytes.insert((g_idx, i_idx), cap);
                    }
                    overrides
                };

                // When warnings are shed, check if the full preview now fits before shrinking text.
                if !include_warnings {
                    let full_candidate = render_single(&make_overrides(None), false);
                    if serialized_tool_result_len(&full_candidate) <= max_serialized_response_bytes
                    {
                        return Some(full_candidate);
                    }
                }

                // Phase 1: Binary-search complete line prefixes (`0..boundaries.len() - 1`).
                // Full preview (`boundaries.len() - 1`) already exceeded budget above.
                let mut best_line_count: Option<usize> = None;
                let mut best: Option<CallToolResult> = None;
                let max_complete_lines = boundaries.len().saturating_sub(2);
                if !boundaries.is_empty() {
                    let mut lo = 0usize;
                    let mut hi = max_complete_lines;
                    while lo <= hi {
                        let mid_lines = lo + (hi - lo) / 2;
                        let cap = boundaries[mid_lines];
                        let candidate = render_single(&make_overrides(Some(cap)), include_warnings);
                        if serialized_tool_result_len(&candidate) <= max_serialized_response_bytes {
                            best_line_count = Some(mid_lines);
                            best = Some(candidate);
                            lo = mid_lines + 1;
                        } else {
                            if mid_lines == 0 {
                                break;
                            }
                            hi = mid_lines - 1;
                        }
                    }
                }
                if best.is_none() {
                    // Explicit zero-source check guards against minor non-monotonicity when
                    // `preview_pages` switches between concise and `evidence:...` labels.
                    let zero_candidate = render_single(&make_overrides(Some(0)), include_warnings);
                    if serialized_tool_result_len(&zero_candidate) <= max_serialized_response_bytes
                    {
                        best_line_count = Some(0);
                        best = Some(zero_candidate);
                    }
                }

                // Phase 2: Extend into the single next line `(base_cap + 1)..next_cap` where
                // every candidate carries `"..."` so serialized size is monotonic.
                if let Some(kept_lines) = best_line_count
                    && kept_lines + 1 < boundaries.len()
                {
                    let base_cap = boundaries[kept_lines];
                    let next_cap = boundaries[kept_lines + 1];
                    if base_cap + 1 < next_cap {
                        let mut lo = base_cap + 1;
                        let mut hi = next_cap - 1;
                        while lo <= hi {
                            let mid = lo + (hi - lo) / 2;
                            let candidate =
                                render_single(&make_overrides(Some(mid)), include_warnings);
                            if serialized_tool_result_len(&candidate)
                                <= max_serialized_response_bytes
                            {
                                best = Some(candidate);
                                lo = mid + 1;
                            } else {
                                if mid <= base_cap + 1 {
                                    break;
                                }
                                hi = mid - 1;
                            }
                        }
                    }
                }
                best
            };

            if let Some(fitted) = search_preview(true) {
                return fitted;
            }
            if let Some(fitted) = search_preview(false) {
                return fitted;
            }
        }
    }

    // Step 5: Extreme minimal budget fallback (never emits stale `preview_pages` or half handles).
    let freshness = search_format::freshness_label(reply);
    let candidates = [
        format!(
            "freshness: {freshness}\n... [response truncated to fit {max_serialized_response_bytes}-byte serialized budget]"
        ),
        format!(
            "... [response truncated to fit {max_serialized_response_bytes}-byte serialized budget]"
        ),
        "[truncated]".to_owned(),
    ];
    for text in candidates {
        let candidate = CallToolResult::success(vec![ContentBlock::text(text)]);
        if serialized_tool_result_len(&candidate) <= max_serialized_response_bytes {
            return candidate;
        }
    }
    CallToolResult::success(Vec::new())
}

fn reply_has_media(reply: &ContextResult) -> bool {
    reply.items.iter().any(|item| !item.media.is_empty())
        || reply
            .group_results
            .iter()
            .any(|group| group.items.iter().any(|item| !item.media.is_empty()))
}

fn format_media_location(
    location: &zg_engine::api::context::result::MediaLocation,
) -> Option<String> {
    match location {
        zg_engine::api::context::result::MediaLocation::Word(loc) => {
            let agg = loc.to_aggregate();
            if !agg.verified_pages.is_empty()
                || !agg.coarse_evidence_pages.is_empty()
                || zg_app::has_actionable_page_unavailable_reasons(&agg.unavailable_reasons)
            {
                Some(zg_app::format_word_pages(
                    &agg.verified_pages,
                    &agg.coarse_evidence_pages,
                    agg.completeness,
                    &agg.unavailable_reasons,
                ))
            } else {
                None
            }
        }
        zg_engine::api::context::result::MediaLocation::Unavailable { reason } => {
            Some(format!("unavailable ({reason})"))
        }
    }
}

fn media_result_to_tool_result(media: &ReadMediaResult) -> CallToolResult {
    let kind = match media.kind {
        zg_engine::api::context::result::WordMediaKind::Image => "image",
        zg_engine::api::context::result::WordMediaKind::Formula => "formula",
    };
    let rendition = match media.rendition {
        MediaRendition::Preview => "preview",
        MediaRendition::Persisted => "persisted",
    };
    let mut lines = vec![
        format!("path: {}", output_path(&media.relative_path).display()),
        format!("occurrence: {}", media.occurrence_id),
        format!("kind: {kind}"),
    ];
    if let Some(pages) = format_media_location(&media.location) {
        lines.push(format!("pages: {pages}"));
    }
    lines.push(format!(
        "rendition: {rendition} ({}x{}, {} bytes, resized: {})",
        media.width, media.height, media.byte_size, media.resized
    ));
    lines.push(format!("mime: {}", media.mime));
    if let Some(section) = media.section_path.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("section: {section}"));
    }
    if let Some(caption) = media.caption.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("caption: {caption}"));
    }
    if let Some(title) = media.title.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("title: {title}"));
    }
    if let Some(alt_text) = media.alt_text.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("alt_text: {alt_text}"));
    }
    if let Some(label) = media.formula_label.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("formula_label: {label}"));
    }
    if let Some(linear) = media.formula_linear.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("formula_linear: {linear}"));
    }
    if let Some(nearby) = media.nearby_context.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("nearby_context: {nearby}"));
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&media.bytes);
    CallToolResult::success(vec![
        ContentBlock::text(lines.join("\n")),
        ContentBlock::image(encoded, media.mime.clone()),
    ])
}

fn build_search_tool_result_with_plan(
    reply: &ContextResult,
    preview: SearchPreview,
    plan: &zg_app::MediaDeliveryPlan,
    image_blocks: &[ContentBlock],
) -> CallToolResult {
    let mut text = search_format::format_search_result_with_media_plan(reply, preview, plan);
    let mut media_notes: Vec<String> = Vec::new();
    let mut seen_omitted_blobs: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for (group_idx, item_idx, media_idx, item, media) in
        zg_app::MediaDeliveryPlan::iter_result_media(reply)
    {
        let Some(entry) = plan.get(group_idx, item_idx, media_idx) else {
            continue;
        };
        let path_display = output_path(&item.relative_path).display().to_string();
        match &entry.status {
            zg_app::MediaDeliveryStatus::Attached {
                index,
                width,
                height,
                byte_size,
                resized,
            } => {
                let handle_part = media
                    .handle
                    .as_deref()
                    .map_or_else(String::new, |h| format!(" handle={h}"));
                let pages_part = format_media_location(&media.location)
                    .map_or_else(String::new, |p| format!(", pages: {p}"));
                media_notes.push(format!(
                    "  - #{index} [{}] {path_display} ({width}x{height}, {byte_size} bytes, resized: {resized}{pages_part}){handle_part}",
                    media.occurrence_id,
                ));
            }
            zg_app::MediaDeliveryStatus::Deduplicated { target_index } => {
                let pages_part = format_media_location(&media.location)
                    .map_or_else(String::new, |p| format!(" ({p})"));
                media_notes.push(format!(
                    "  - [{}] {path_display}{pages_part} -> attached image #{target_index} (deduplicated)",
                    media.occurrence_id,
                ));
            }
            zg_app::MediaDeliveryStatus::Omitted { reason } => {
                if let Some(sha) = media.blob_sha256.as_deref()
                    && !seen_omitted_blobs.insert(sha.to_owned())
                {
                    continue;
                }
                if let Some(handle) = media.handle.as_deref() {
                    let root_hint = media
                        .workspace_root
                        .as_deref()
                        .filter(|ws| *ws != reply.root.as_path())
                        .map_or_else(String::new, |ws| format!(" root={}", ws.display()));
                    media_notes.push(format!(
                        "  - [{}] {path_display} omitted ({reason}); call zvec_grep_read_media with handle={handle}{root_hint}",
                        media.occurrence_id,
                    ));
                }
            }
            zg_app::MediaDeliveryStatus::AvailableByHandle { .. } => {}
        }
    }
    if !media_notes.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("\nattached_media:\n");
        for note in media_notes {
            text.push_str(&note);
            text.push('\n');
        }
    }
    let mut content = Vec::with_capacity(1 + image_blocks.len());
    content.push(ContentBlock::text(text));
    content.extend(image_blocks.iter().cloned());
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(search_format::structured_search_payload(reply));
    if !reply.stage_traces.is_empty() {
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "zg_stage_trace".to_owned(),
            serde_json::json!(reply.stage_traces),
        );
        result.meta = Some(rmcp::model::MetaObject(metadata));
    }
    result
}

async fn search_result_with_media_to_tool_result(
    engine: &ZvecGrep,
    reply: &ContextResult,
    preview: SearchPreview,
) -> CallToolResult {
    search_result_with_media_to_tool_result_with_budget(
        engine,
        reply,
        preview,
        MAX_SEARCH_SERIALIZED_RESPONSE_BYTES,
    )
    .await
}

#[allow(clippy::too_many_lines)]
async fn search_result_with_media_to_tool_result_with_budget(
    engine: &ZvecGrep,
    reply: &ContextResult,
    preview: SearchPreview,
    max_serialized_response_bytes: usize,
) -> CallToolResult {
    if !reply_has_media(reply) {
        return search_result_to_tool_result_with_budget(
            reply,
            preview,
            max_serialized_response_bytes,
        );
    }

    let entries = zg_app::MediaDeliveryPlan::iter_result_media(reply);
    let mut plan = zg_app::MediaDeliveryPlan::new();
    let mut attached_by_blob: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut attached_positions: Vec<(String, (usize, usize, usize))> = Vec::new();
    let mut dedup_positions: std::collections::HashMap<String, Vec<(usize, usize, usize)>> =
        std::collections::HashMap::new();
    let mut omitted_blobs: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut image_blocks: Vec<ContentBlock> = Vec::new();
    let mut total_attached_bytes: usize = 0;

    for (group_idx, item_idx, media_idx, _, media) in entries {
        if let zg_engine::api::context::result::MediaRenderStatus::Failed { reason } =
            &media.render_status
        {
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: None,
                    status: zg_app::MediaDeliveryStatus::Omitted {
                        reason: format!("render failed: {reason}"),
                    },
                },
            );
            continue;
        }
        let Some(blob_sha256) = media.blob_sha256.as_deref() else {
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: None,
                    status: zg_app::MediaDeliveryStatus::Omitted {
                        reason: "media blob unavailable".to_owned(),
                    },
                },
            );
            continue;
        };
        if let Some(&idx) = attached_by_blob.get(blob_sha256) {
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: Some(idx),
                    status: zg_app::MediaDeliveryStatus::Deduplicated { target_index: idx },
                },
            );
            dedup_positions
                .entry(blob_sha256.to_owned())
                .or_default()
                .push((group_idx, item_idx, media_idx));
            continue;
        }
        if let Some(reason) = omitted_blobs.get(blob_sha256) {
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: None,
                    status: zg_app::MediaDeliveryStatus::Omitted {
                        reason: reason.clone(),
                    },
                },
            );
            continue;
        }
        let Some(handle) = media.handle.as_deref() else {
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: None,
                    status: zg_app::MediaDeliveryStatus::Omitted {
                        reason: "media handle unavailable".to_owned(),
                    },
                },
            );
            continue;
        };
        if image_blocks.len() >= MAX_SEARCH_ATTACHED_IMAGES {
            let reason = format!("attachment count budget {MAX_SEARCH_ATTACHED_IMAGES} reached");
            omitted_blobs.insert(blob_sha256.to_owned(), reason.clone());
            plan.insert(
                group_idx,
                item_idx,
                media_idx,
                zg_app::PlannedMediaEntry {
                    index: None,
                    status: zg_app::MediaDeliveryStatus::Omitted { reason },
                },
            );
            continue;
        }
        let owner_root = media
            .workspace_root
            .clone()
            .unwrap_or_else(|| reply.root.clone());
        let read_opts = ReadMediaOptions {
            root: Some(owner_root),
            handle: handle.to_owned(),
            rendition: MediaRendition::Preview,
            max_bytes: Some(MAX_SEARCH_SINGLE_IMAGE_BYTES),
            max_dimension: Some(SEARCH_PREVIEW_MAX_DIMENSION),
        };
        match engine.read_media(read_opts).await {
            Ok(payload) => {
                let next_total = total_attached_bytes.saturating_add(payload.bytes.len());
                if payload.bytes.len() > MAX_SEARCH_SINGLE_IMAGE_BYTES
                    || next_total > MAX_SEARCH_TOTAL_IMAGE_BYTES
                {
                    let reason = "response byte budget reached".to_owned();
                    omitted_blobs.insert(blob_sha256.to_owned(), reason.clone());
                    plan.insert(
                        group_idx,
                        item_idx,
                        media_idx,
                        zg_app::PlannedMediaEntry {
                            index: None,
                            status: zg_app::MediaDeliveryStatus::Omitted { reason },
                        },
                    );
                } else {
                    let idx = image_blocks.len() + 1;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&payload.bytes);
                    let candidate_block = ContentBlock::image(encoded, payload.mime.clone());
                    let candidate_entry = zg_app::PlannedMediaEntry {
                        index: Some(idx),
                        status: zg_app::MediaDeliveryStatus::Attached {
                            index: idx,
                            width: payload.width,
                            height: payload.height,
                            byte_size: u64::try_from(payload.byte_size).unwrap_or(u64::MAX),
                            resized: payload.resized,
                        },
                    };
                    // Enforce the hard response cap on the ACTUAL serialized CallToolResult JSON
                    // (including formatted text, Base64 image blocks, handles, and trace metadata, S08 / T26).
                    plan.insert(group_idx, item_idx, media_idx, candidate_entry);
                    image_blocks.push(candidate_block);
                    let trial =
                        build_search_tool_result_with_plan(reply, preview, &plan, &image_blocks);
                    let serialized_len =
                        serde_json::to_vec(&trial).map_or(usize::MAX, |bytes| bytes.len());
                    if serialized_len > max_serialized_response_bytes {
                        image_blocks.pop();
                        let reason = format!(
                            "serialized response budget {max_serialized_response_bytes} bytes reached"
                        );
                        omitted_blobs.insert(blob_sha256.to_owned(), reason.clone());
                        plan.insert(
                            group_idx,
                            item_idx,
                            media_idx,
                            zg_app::PlannedMediaEntry {
                                index: None,
                                status: zg_app::MediaDeliveryStatus::Omitted { reason },
                            },
                        );
                    } else {
                        total_attached_bytes = next_total;
                        attached_by_blob.insert(blob_sha256.to_owned(), idx);
                        attached_positions
                            .push((blob_sha256.to_owned(), (group_idx, item_idx, media_idx)));
                    }
                }
            }
            Err(error) => {
                let reason = error.message().to_owned();
                omitted_blobs.insert(blob_sha256.to_owned(), reason.clone());
                plan.insert(
                    group_idx,
                    item_idx,
                    media_idx,
                    zg_app::PlannedMediaEntry {
                        index: None,
                        status: zg_app::MediaDeliveryStatus::Omitted { reason },
                    },
                );
            }
        }
    }

    // Final exact post-loop shrink check: omitted/deduplicated notes emitted for later occurrences
    // add text bytes, so pop trailing attached images if the complete serialized CallToolResult
    // still exceeds `max_serialized_response_bytes` (S08 / T26).
    let mut final_result = build_search_tool_result_with_plan(reply, preview, &plan, &image_blocks);
    while !attached_positions.is_empty()
        && serde_json::to_vec(&final_result).map_or(usize::MAX, |bytes| bytes.len())
            > max_serialized_response_bytes
    {
        let (popped_sha, (g, i, m)) = attached_positions
            .pop()
            .expect("attached_positions non-empty");
        image_blocks.pop();
        let reason =
            format!("serialized response budget {max_serialized_response_bytes} bytes reached");
        plan.insert(
            g,
            i,
            m,
            zg_app::PlannedMediaEntry {
                index: None,
                status: zg_app::MediaDeliveryStatus::Omitted {
                    reason: reason.clone(),
                },
            },
        );
        if let Some(dups) = dedup_positions.remove(&popped_sha) {
            for (dg, di, dm) in dups {
                plan.insert(
                    dg,
                    di,
                    dm,
                    zg_app::PlannedMediaEntry {
                        index: None,
                        status: zg_app::MediaDeliveryStatus::Omitted {
                            reason: reason.clone(),
                        },
                    },
                );
            }
        }
        final_result = build_search_tool_result_with_plan(reply, preview, &plan, &image_blocks);
    }

    // S08 / S07: Structure-aware final serialized JSON enforcement even when ALL images have been dropped!
    fit_search_result_to_budget(
        reply,
        preview,
        Some(&plan),
        final_result,
        max_serialized_response_bytes,
    )
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use rmcp::ServerHandler;
    use rmcp::model::ContentBlock;
    use zg_engine::{EngineError, ZvecGrep};

    use super::{
        AGENT_TOOL_NAME, FULL_TOOL_NAMES, FreshnessInput, IndexInput, IndexToolRequest, RgInput,
        SearchInput, ServerStatusProvider, ServerStatusSnapshot, ZvecGrepMcpServer, error_result,
    };

    struct FixedStatus;

    impl ServerStatusProvider for FixedStatus {
        fn snapshot(&self) -> ServerStatusSnapshot {
            ServerStatusSnapshot {
                version: "test".to_owned(),
                ..ServerStatusSnapshot::default()
            }
        }
    }

    fn test_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("workspace")
    }

    fn output_validator(name: &str) -> jsonschema::Validator {
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let schema = server
            .listed_tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .expect("listed tool")
            .output_schema
            .expect("structured output schema");
        jsonschema::validator_for(&serde_json::Value::Object((*schema).clone()))
            .expect("valid output schema")
    }

    fn assert_schema_validates(validator: &jsonschema::Validator, instance: &serde_json::Value) {
        let errors = validator
            .iter_errors(instance)
            .map(|error| error.to_string())
            .collect::<Vec<_>>();
        assert!(errors.is_empty(), "schema mismatch: {errors:?}");
    }

    fn input() -> SearchInput {
        SearchInput {
            root: test_root().display().to_string(),
            query: Some("call chain".to_owned()),
            query_image: None,
            queries: None,
            fts: Some(vec!["run".to_owned()]),
            vector: None,
            limit: Some(8),
            preview: super::SearchPreview::Short,
            globs: Some(super::GlobListInput::Strings(vec!["*.rs".into()])),
            file_types: None,
            excluded_file_types: None,
            included_formats: None,
            excluded_formats: None,
            kinds: Vec::new(),
            categories: None,
            excluded_categories: None,

            embedding_concurrency: Some(2),
            fuse: Some(true),
            prefer_symbol: Some(true),
            symbol_types: Vec::new(),
            modified_after: None,
            modified_before: None,
            trace: Some(true),
            freshness: FreshnessInput::Eventual,
            auto_update: None,
        }
    }

    #[test]
    fn public_globs_types_and_follow_map_without_format_aliases() {
        for globs in [
            serde_json::json!([{"pattern":"*.h"}, {"pattern":"src/**","caseInsensitive":true}]),
            serde_json::json!([{"pattern":"*.h"}, {"pattern":"!private/**"}, {"pattern":"src/**","caseInsensitive":true}]),
        ] {
            let search: SearchInput = serde_json::from_value(serde_json::json!({"root":test_root(), "query":"needle", "globs":globs, "fileTypes":["H"], "excludedFileTypes":["cpp"]})).expect("public search");
            let request = search.into_request().expect("mapping");
            assert_eq!(request.filter.globs[0].pattern, "*.h");
            assert!(request.filter.globs.last().expect("iglob").case_insensitive);
            assert_eq!(request.filter.file_types, ["h"]);
            assert_eq!(request.filter.excluded_file_types, ["cpp"]);
            assert!(request.filter.included_formats.is_empty());
        }
        let index: IndexInput = serde_json::from_value(
            serde_json::json!({"root":test_root(), "globs":[{"pattern":"*.h"}], "follow":true}),
        )
        .expect("index");
        let IndexToolRequest::Index { options, wait, .. } = index.into_request().expect("mapping")
        else {
            panic!("index");
        };
        assert!(!wait);
        assert_eq!(options.scan.follow_symlinks, Some(true));
        for arguments in [
            serde_json::json!({"fileTypes":["not-a-real-type"]}),
            serde_json::json!({"queries":[" ".repeat(4001)]}),
            serde_json::json!({"globs":vec![serde_json::json!({"pattern":"*.rs"}); 129]}),
        ] {
            let mut value = serde_json::json!({"root":test_root(), "query":"needle"});
            value
                .as_object_mut()
                .expect("object")
                .extend(arguments.as_object().expect("object").clone());
            assert!(
                serde_json::from_value::<SearchInput>(value)
                    .expect("typed input")
                    .into_request()
                    .is_err()
            );
        }
    }

    #[test]
    fn search_accepts_short_and_full_preview() {
        for preview in ["short", "full"] {
            serde_json::from_value::<SearchInput>(serde_json::json!({
                "root": test_root(), "query": "call chain", "preview": preview
            }))
            .expect("public search accepts the Node.js preview modes");
        }
    }

    #[test]
    fn engine_error_retryability_matches_the_shared_contract() {
        let busy = error_result(&EngineError::resource_busy("workspace is locked"));
        let storage = error_result(&EngineError::storage_failure("manifest is corrupt"));

        let ContentBlock::Text(busy) = &busy.content[0] else {
            panic!("error output must be text");
        };
        let ContentBlock::Text(storage) = &storage.content[0] else {
            panic!("error output must be text");
        };
        assert!(busy.text.contains("retryable: true"));
        assert!(storage.text.contains("retryable: false"));
    }

    #[test]
    fn index_status_exposes_rebuild_compatibility_without_workspace_metadata() {
        let validator = output_validator("zvec_grep_index_status");
        for actual_version in [None, Some(1)] {
            let root = test_root();
            let reply = super::InfoResult {
                home: root.join(".zvec-grep"),
                index_path: root.join(".zvec-grep/index"),
                root,
                indexed: false,
                compatibility: super::IndexCompatibility::RebuildRequired {
                    actual_version,
                    expected_version: 2,
                    reason: "unsupported persisted index".into(),
                },
                index_policy: super::WorkspaceIndexPolicy::Enabled,
                source: super::InfoSource::Unindexed,
                workspace_index: None,
                status: None,
                suggestion: Some("zg --index --rebuild".into()),
            };
            let output = super::info_result_to_tool_result(reply, None, None)
                .structured_content
                .expect("status output");
            assert_schema_validates(&validator, &output);
            assert_eq!(output["status"], "rebuild_required");
            assert_eq!(
                output["compatibility"],
                serde_json::json!({
                    "status": "rebuild_required",
                    "actual_version": actual_version,
                    "expected_version": 2,
                    "reason": "unsupported persisted index",
                })
            );
            assert!(output["persistent"].get("files").is_none());
            assert!(output["persistent"].get("workspace_index").is_none());
            let mut invalid = output;
            invalid["compatibility"]
                .as_object_mut()
                .expect("compatibility object")
                .remove("actual_version");
            assert!(!validator.is_valid(&invalid));
        }
        let schema = serde_json::to_value(schemars::schema_for!(super::IndexStatusOutput))
            .expect("status schema");
        assert!(schema["properties"].get("compatibility").is_some());
    }

    #[test]
    fn index_status_exposes_exact_source_bytes_without_truncation_statistics() {
        use zg_engine::api::info::result::{IndexStats, WorkspaceIndexInfo};

        let count = u64::from(u32::MAX) + 1;
        let root = test_root();
        let reply = super::InfoResult {
            home: root.join(".zvec-grep"),
            index_path: root.join(".zvec-grep/index"),
            root: root.clone(),
            indexed: true,
            compatibility: super::IndexCompatibility::Compatible { version: 2 },
            index_policy: super::WorkspaceIndexPolicy::Enabled,
            source: super::InfoSource::Index,
            workspace_index: Some(WorkspaceIndexInfo {
                image_indexing: super::ImageIndexing::Enabled,
                image_embedding: Some(zg_engine::api::info::result::WorkspaceIndexEmbedding {
                    provider: "qwen".into(),
                    model: "qwen3-vl-embedding".into(),
                    dimension: 2560,
                    metric: "cosine".into(),
                    input_budget: None,
                }),
                path: root.join(".zvec-grep"),
                root,
                scan: super::ScanRules::default(),
                policy: super::WorkspaceIndexPolicy::Enabled,
                embedding: None,
                fts: Some(zg_engine::api::info::result::WorkspaceIndexFts {
                    extra_params: serde_json::Map::from_iter([(
                        "stemmer_lang".into(),
                        "russian".into(),
                    )]),
                    tokenizer: "standard".into(),
                    filters: vec!["lowercase".into(), "stemmer".into()],
                }),
                index_version: Some(2),
                created_epoch_ms: 1,
                updated_epoch_ms: 2,
            }),
            status: Some(IndexStats {
                entities_indexed: count,
                indexed_size_bytes: count + 3,
                ..IndexStats::default()
            }),
            suggestion: None,
        };
        let output = super::info_result_to_tool_result(reply, None, None)
            .structured_content
            .expect("status output");
        assert_schema_validates(&output_validator("zvec_grep_index_status"), &output);
        let files = &output["persistent"]["files"];
        assert_eq!(
            output["compatibility"],
            serde_json::json!({"status": "compatible", "version": 2})
        );
        let workspace = &output["persistent"]["workspace_index"];
        assert!(workspace.get("name").is_none());
        assert_eq!(workspace["root"], test_root().display().to_string());
        assert_eq!(
            workspace["fts"],
            serde_json::json!({
                "tokenizer": "standard",
                "filters": ["lowercase", "stemmer"],
                "extra_params": {"stemmer_lang": "russian"}
            })
        );
        assert!(workspace.get("id").is_none());
        assert!(workspace.get("embeddings").is_none());
        assert!(workspace.get("embedding_routes").is_none());
        assert_eq!(workspace["image_embedding"]["model"], "qwen3-vl-embedding");
        assert_eq!(workspace["image_indexing"], "enabled");
        assert_eq!(files["entities"], count);
        assert_eq!(files["indexed_size_bytes"], count + 3);
        assert!(files.get("truncated_fragments").is_none());

        let schema = serde_json::to_value(schemars::schema_for!(super::IndexFilesOutput))
            .expect("status schema");
        assert!(schema["properties"].get("truncated_fragments").is_none());
        assert_eq!(
            schema["properties"]["indexed_size_bytes"]["type"],
            "integer"
        );
        let workspace_schema =
            serde_json::to_value(schemars::schema_for!(super::WorkspaceIndexOutput))
                .expect("workspace schema");
        assert_eq!(workspace_schema["properties"]["root"]["type"], "string");
    }

    #[test]
    fn search_accepts_an_image_in_place_of_text_and_preserves_the_target_kinds() {
        use super::{CollectionKind, FileFormat, QueryImage};
        let path = test_root().join("sample.png");
        let schema =
            serde_json::to_value(schemars::schema_for!(SearchInput)).expect("search schema");
        assert_eq!(
            schema["properties"]["kinds"]["items"]["enum"],
            serde_json::json!(["text", "image"])
        );
        let request = |image| {
            serde_json::json!({
                "root": test_root(), "queryImage": image, "kinds": ["image"]
            })
        };
        let mapped = |value| {
            serde_json::from_value::<SearchInput>(value)
                .map_err(|e| e.to_string())
                .and_then(SearchInput::into_request)
        };
        let schema = jsonschema::validator_for(&schema).expect("valid search schema");
        let image = serde_json::json!({"source":"path", "path":path});
        let path_request = request(image.clone());
        assert!(schema.is_valid(&path_request));
        let options = mapped(path_request).expect("absolute image path");
        assert!(
            matches!(options.query_image, Some(QueryImage::Path { path: received }) if received == path)
        );
        assert_eq!(options.target_kinds, [CollectionKind::Image]);
        let data = request(serde_json::json!({"source":"bytes", "format":"png", "data":"AQID"}));
        assert!(schema.is_valid(&data));
        assert!(matches!(mapped(data).expect("wire bytes").query_image,
            Some(QueryImage::Bytes { format: FileFormat::Png, data }) if data == [1, 2, 3]));
        for (field, value) in [
            ("query", serde_json::json!("a bicycle")),
            ("fts", serde_json::json!("bike")),
            ("vector", serde_json::json!("bike")),
            ("fuse", serde_json::json!(true)),
            ("preferSymbol", serde_json::json!(true)),
        ] {
            let mut mixed = request(image.clone());
            mixed[field] = value;
            assert!(mapped(mixed).is_err(), "{field}");
        }
        for invalid in [
            serde_json::json!({"source":"path","path":"relative.png"}),
            serde_json::json!({"source":"bytes","format":"png","data":"%%%"}),
            serde_json::json!({"source":"bytes","format":"gif","data":"AQID"}),
        ] {
            assert!(mapped(request(invalid)).is_err());
        }
    }

    #[tokio::test]
    async fn search_snapshots_only_workspace_images_and_accepts_external_bytes() {
        use serde_json::json;
        use std::fs;

        let temp = tempfile::tempdir().expect("temporary folder");
        let root = temp.path().join("project");
        fs::create_dir(&root).expect("project");
        let input = |image| {
            serde_json::from_value::<SearchInput>(json!({"root":root, "queryImage":image}))
                .expect("image query")
        };
        let file = |path: &Path| input(json!({"source":"path", "path":path}));
        let bytes = input(json!({
            "source":"bytes", "format":"png",
            "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        })).into_provider_request(false).await.expect("external bytes");
        let Some(super::QueryImage::Bytes { data, .. }) = &bytes.query_image else {
            panic!("expected PNG bytes");
        };
        let inside = root.join("photo.jpg");
        assert_eq!(
            file(&inside).relative_query_image_path().as_deref(),
            Some(Path::new("photo.jpg"))
        );
        let outside = temp.path().join("other.png");
        fs::write(&inside, data).expect("inside");
        fs::write(&outside, data).expect("outside");
        for path in [&outside, &root.join("../other.png")] {
            let error = file(path)
                .into_provider_request(false)
                .await
                .expect_err("outside");
            assert!(error.contains("workspace root"), "{error}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            symlink(&outside, root.join("file-link")).expect("external file");
            symlink(temp.path(), root.join("dir-link")).expect("external folder");
            for path in [root.join("file-link"), root.join("dir-link/other.png")] {
                let error = file(&path)
                    .into_provider_request(true)
                    .await
                    .expect_err("symlink");
                assert!(error.contains("outside the workspace root"), "{error}");
            }
        }
        let snapshot = file(&inside)
            .into_provider_request(true)
            .await
            .expect("in scope");
        fs::remove_file(&inside).expect("remove original");
        assert_eq!(snapshot.query_image, bytes.query_image);
        assert_eq!(
            snapshot.root,
            Some(root.canonicalize().expect("canonical root"))
        );
        snapshot
            .prepare_for_refresh()
            .await
            .expect("uses the snapshot");
    }

    #[tokio::test]
    async fn wait_for_fresh_survives_request_mapping() {
        let mut search = input();
        search.freshness = FreshnessInput::WaitForFresh;
        search.auto_update = Some(false);
        let request = search
            .into_provider_request(false)
            .await
            .expect("direct search");
        let value = serde_json::to_value(request).expect("request should serialize");
        assert_eq!(value["refresh"], "wait");
    }

    #[tokio::test]
    async fn direct_search_skips_background_refresh_during_consent_and_execution() {
        let request = input()
            .into_provider_request(false)
            .await
            .expect("direct search");
        assert!(!request.auto_update);
        assert_eq!(request.refresh, Some(super::RefreshPolicy::Off));
    }

    #[test]
    fn maps_agent_search_to_context_options() {
        let request = input().into_request().expect("search input should map");
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(request.queries, ["call chain"]);
        assert_eq!(request.routes.len(), 1);
        assert!(request.auto_update);
        assert_eq!(request.filter.globs[0].pattern, "*.rs");
        assert!(request.fuse);
        assert!(request.prefer_symbol);
        assert!(request.trace);
    }

    #[test]
    fn public_search_rejects_runtime_overrides() {
        let schema =
            serde_json::to_value(schemars::schema_for!(SearchInput)).expect("search schema");
        assert!(schema["properties"].get("apiKey").is_none());
        assert!(schema["properties"].get("device").is_none());

        for (field, value) in [("apiKey", "secret"), ("device", "cpu")] {
            assert!(
                serde_json::from_value::<SearchInput>(serde_json::json!({
                    "root": test_root(), "query": "needle", (field): value
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn index_storage_requires_an_absolute_path_and_cannot_be_used_with_drop() {
        let storage = std::env::temp_dir().join("external-index");
        let mut input = index_input();
        input.index_dir = Some(storage.to_string_lossy().into_owned());
        let IndexToolRequest::Index { options, .. } =
            input.into_request().expect("external storage")
        else {
            panic!("index request");
        };
        assert_eq!(options.index_dir.as_deref(), Some(storage.as_path()));
        for (path, drop) in [
            ("relative/index".to_owned(), false),
            (storage.to_string_lossy().into_owned(), true),
        ] {
            let mut input = index_input();
            input.index_dir = Some(path);
            input.drop = Some(drop);
            assert!(input.into_request().is_err());
        }
    }

    #[test]
    fn index_accepts_all_supported_devices() {
        for device in ["auto", "cpu", "metal", "vulkan", "cuda"] {
            let mut index = index_input();
            index.device = Some(serde_json::from_value(serde_json::json!(device)).expect("device"));
            let IndexToolRequest::Index { options, .. } =
                index.into_request().expect("device should map")
            else {
                panic!("index options should create an index request");
            };
            assert_eq!(serde_json::json!(options.device), device);
        }
    }

    #[test]
    fn search_accepts_all_symbol_types() {
        let types = serde_json::json!([
            "alias",
            "class",
            "enum",
            "function",
            "interface",
            "module",
            "value"
        ]);
        let mut search = input();
        search.symbol_types = serde_json::from_value(types.clone()).expect("symbol types");
        let request = search.into_request().expect("all seven types should map");
        assert_eq!(serde_json::json!(request.filter.symbol_types), types);

        let schema =
            serde_json::to_value(schemars::schema_for!(SearchInput)).expect("search schema");
        assert_eq!(schema["properties"]["symbolTypes"]["maxItems"], 7);

        let mut search = input();
        search.symbol_types = vec![super::SymbolTypeInput::Enum; 8];
        assert_eq!(
            search.into_request().expect_err("too many symbol types"),
            "symbolTypes accepts at most 7 values"
        );
    }

    #[test]
    fn index_debug_is_opt_in_and_requires_completed_statistics() {
        let mut reply = super::IndexOperationResult {
            root: test_root(),
            job_id: "test".into(),
            state: super::IndexOperationState::Succeeded,
            reused: false,
            error: None,
            result: Some(zg_engine::api::index::IndexResult {
                files_scanned: 3,
                warnings: vec!["added code filter".into()],
                ..Default::default()
            }),
        };
        let output = |reply: &super::IndexOperationResult, debug| {
            super::index_operation_to_result(reply, debug)
                .structured_content
                .expect("output")
        };
        assert!(output(&reply, false).get("debug").is_none());
        assert_eq!(output(&reply, false)["warnings"][0], "added code filter");
        assert_eq!(output(&reply, true)["debug"]["files_scanned"], 3);
        assert!(output(&reply, true)["debug"]["timings"].is_array());
        reply.result = None;
        reply.state = super::IndexOperationState::Queued;
        assert!(output(&reply, true).get("debug").is_none());
    }

    #[test]
    fn index_results_match_the_listed_output_schema() {
        use super::{IndexOperationError, IndexOperationResult, IndexOperationState};
        use zg_engine::api::{index::IndexResult, info::result::FailedFile};

        let validator = output_validator("zvec_grep_index");
        for state in [
            IndexOperationState::Queued,
            IndexOperationState::Running,
            IndexOperationState::Succeeded,
            IndexOperationState::Failed,
            IndexOperationState::Cancelled,
        ] {
            let mut reply = IndexOperationResult {
                root: test_root(),
                job_id: "test".into(),
                state,
                reused: false,
                error: None,
                result: None,
            };
            if matches!(
                state,
                IndexOperationState::Failed | IndexOperationState::Cancelled
            ) {
                reply.error = Some(IndexOperationError {
                    report: EngineError::cancelled("test cancellation").into_report(),
                    retryable: false,
                });
            }
            reply.result = match state {
                IndexOperationState::Succeeded => Some(IndexResult::default()),
                IndexOperationState::Failed => Some(IndexResult {
                    files_failed: 1,
                    failed_files: vec![FailedFile {
                        path: test_root().join("sample.rs"),
                        reason: "test failure".into(),
                    }],
                    ..Default::default()
                }),
                _ => None,
            };
            for debug in [false, true] {
                let output = super::index_operation_to_result(&reply, debug)
                    .structured_content
                    .expect("index output");
                assert_schema_validates(&validator, &output);
            }
        }
        let mut invalid = super::drop_result_to_index_result(&test_root(), &true.into())
            .structured_content
            .expect("drop output");
        invalid["failed_files"] = serde_json::json!(false);
        assert!(!validator.is_valid(&invalid));
        invalid["failed_files"] = serde_json::json!([]);
        invalid.as_object_mut().expect("object").remove("root");
        assert!(!validator.is_valid(&invalid));
    }

    #[test]
    fn drop_and_server_status_results_match_the_listed_output_schemas() {
        let index_validator = output_validator("zvec_grep_index");
        let drop_validator = output_validator("zvec_grep_index_drop");
        for removed in [false, true] {
            for (validator, result) in [
                (
                    &index_validator,
                    super::drop_result_to_index_result(&test_root(), &removed.into()),
                ),
                (
                    &drop_validator,
                    super::drop_result_to_result(&test_root(), &removed.into()),
                ),
            ] {
                assert_schema_validates(
                    validator,
                    &result.structured_content.expect("drop output"),
                );
            }
        }
        let result =
            super::structured_result(super::ServerStatusOutput::from(FixedStatus.snapshot()));
        assert_schema_validates(
            &output_validator("zvec_grep_server_status"),
            &result.structured_content.expect("server status output"),
        );
    }

    #[test]
    fn index_status_schema_accepts_populated_scan_and_runtime_fields() {
        use zg_engine::api::{
            index::progress::{IndexProgress, IndexProgressPhase},
            info::result::{IndexStats, WorkspaceIndexInfo},
        };

        let root = test_root();
        let scan = super::ScanRulesUpdate {
            included_formats: Some(vec![super::FileFormat::Rust]),
            excluded_formats: Some(vec![super::FileFormat::Markdown]),
            globs: Some(vec![super::GlobRule::from("*.rs")]),
            include_hidden: Some(true),
            ignore_files: Some(vec![root.join(".ignore")]),
            follow_symlinks: Some(true),
            max_depth: Some(Some(3)),
            max_file_size_bytes: Some(Some(1024)),
            ..Default::default()
        }
        .apply(&super::ScanRules::default())
        .expect("scan rules");
        let reply = super::InfoResult {
            home: root.join(".zvec-grep"),
            index_path: root.join(".zvec-grep/index"),
            root: root.clone(),
            indexed: true,
            compatibility: super::IndexCompatibility::Compatible { version: 2 },
            index_policy: super::WorkspaceIndexPolicy::Enabled,
            source: super::InfoSource::Index,
            workspace_index: Some(WorkspaceIndexInfo {
                image_embedding: None,
                image_indexing: super::ImageIndexing::Disabled,
                path: root.join(".zvec-grep"),
                root,
                scan,
                policy: super::WorkspaceIndexPolicy::Enabled,
                embedding: None,
                fts: None,
                index_version: Some(2),
                created_epoch_ms: 1,
                updated_epoch_ms: 2,
            }),
            status: Some(IndexStats::default()),
            suggestion: None,
        };
        let runtime = super::IndexRuntimeSnapshot {
            index_status: None,
            completion_baseline: None,
            watcher_active: true,
            dirty_revision: 1,
            indexed_revision: 0,
            active_job_id: Some("test".into()),
            job_state: Some(super::IndexOperationState::Running),
            progress: Some(IndexProgress {
                phase: IndexProgressPhase::Indexing,
                setup_warning: None,
                files_total: Some(1),
                files_indexed: Some(0),
                files_failed: Some(0),
                detail: Some("indexing".into()),
                embedding: None,
            }),
            error: None,
        };
        let output = super::info_result_to_tool_result(
            reply,
            Some(runtime),
            Some(("manual".into(), vec!["added code filter".into()])),
        )
        .structured_content
        .expect("status output");
        let validator = output_validator("zvec_grep_index_status");
        assert_schema_validates(&validator, &output);
        let workspace = &output["persistent"]["workspace_index"];
        assert_eq!(workspace["image_indexing"], "disabled");
        assert!(workspace.get("image_embedding").is_none());
        let mut invalid = output;
        invalid["persistent"]["workspace_index"]["root_paths"][0]["include_hidden"] =
            serde_json::json!("true");
        assert!(!validator.is_valid(&invalid));
    }

    #[test]
    fn text_tools_do_not_declare_structured_output_schemas() {
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        for tool in server.listed_tools() {
            if matches!(
                tool.name.as_ref(),
                "zvec_grep_search" | "zvec_grep_rg" | "zvec_grep_read_media"
            ) {
                assert!(
                    tool.output_schema.is_none(),
                    "{} returns text/media",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn listed_input_schemas_accept_minimal_arguments_for_all_tools() {
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        for tool in server.listed_tools() {
            let arguments = match tool.name.as_ref() {
                "zvec_grep_search" => serde_json::json!({"root": test_root(), "query": "needle"}),
                "zvec_grep_rg" => serde_json::json!({"root": test_root(), "command": "rg needle"}),
                "zvec_grep_read_media" => {
                    serde_json::json!({"root": test_root(), "handle": "zgmv1.test.sig"})
                }
                "zvec_grep_callers" | "zvec_grep_callees" | "zvec_grep_find_definition" => {
                    serde_json::json!({"root": test_root(), "symbol": "run"})
                }
                "zvec_grep_server_status" => serde_json::json!({}),
                _ => serde_json::json!({"root": test_root()}),
            };
            let validator =
                jsonschema::validator_for(&serde_json::Value::Object((*tool.input_schema).clone()))
                    .expect("valid input schema");
            assert_schema_validates(&validator, &arguments);
            if tool.name == "zvec_grep_find_definition" {
                let preview = &tool.input_schema["properties"]["preview"];
                assert_eq!(
                    preview["enum"],
                    serde_json::json!(["none", "short", "full"])
                );
                assert_eq!(preview["default"], "short");
            }
        }
    }

    #[test]
    fn index_paths_match_in_text_and_structured_outputs() {
        use zg_engine::api::info::result::WorkspaceIndexInfo;

        for (input, expected) in [
            (r"\\?\C:\workspace", r"C:\workspace"),
            (r"\\?\C:\workspace.", r"\\?\C:\workspace."),
        ] {
            let expected = if cfg!(windows) { expected } else { input };
            let root = PathBuf::from(input);
            let home = root.join(".zvec-grep");
            let expected_home = PathBuf::from(expected).join(".zvec-grep");
            let index = super::index_operation_to_result(
                &super::IndexOperationResult {
                    root: root.clone(),
                    job_id: "test".into(),
                    state: super::IndexOperationState::Queued,
                    reused: false,
                    error: None,
                    result: None,
                },
                false,
            );
            let status = super::info_result_to_tool_result(
                super::InfoResult {
                    root: root.clone(),
                    index_path: home.join("index"),
                    home: home.clone(),
                    indexed: true,
                    compatibility: super::IndexCompatibility::Compatible { version: 2 },
                    index_policy: super::WorkspaceIndexPolicy::Enabled,
                    source: super::InfoSource::Index,
                    workspace_index: Some(WorkspaceIndexInfo {
                        image_embedding: None,
                        image_indexing: super::ImageIndexing::Auto,
                        root,
                        path: home,
                        scan: super::ScanRules::default(),
                        policy: super::WorkspaceIndexPolicy::Enabled,
                        embedding: None,
                        fts: None,
                        index_version: Some(2),
                        created_epoch_ms: 1,
                        updated_epoch_ms: 2,
                    }),
                    status: None,
                    suggestion: None,
                },
                None,
                None,
            );
            let dropped = super::drop_result_to_result(Path::new(input), &true.into());
            let index_dropped = super::drop_result_to_index_result(Path::new(input), &true.into());
            for result in [&index, &status, &dropped, &index_dropped] {
                let structured = result
                    .structured_content
                    .as_ref()
                    .expect("structured output");
                let ContentBlock::Text(text) = &result.content[0] else {
                    panic!("text output");
                };
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&text.text).expect("JSON text"),
                    *structured,
                );
                assert_eq!(structured["root"], expected);
            }
            let status = status.structured_content.expect("status output");
            assert_eq!(
                status["persistent"]["home"],
                expected_home.display().to_string()
            );
            assert_eq!(
                status["persistent"]["index_path"],
                expected_home.join("index").display().to_string(),
            );
            let workspace = &status["persistent"]["workspace_index"];
            assert_eq!(workspace["root"], expected);
            assert_eq!(workspace["path"], expected_home.display().to_string());
            assert_eq!(workspace["root_paths"][0]["absolute_path"], expected);
            assert!(workspace.get("id").is_none());
            assert!(workspace.get("name").is_none());
        }
    }

    #[test]
    fn scan_diagnostics_counts_are_independent_of_bounded_samples() {
        let totals = std::collections::BTreeMap::from([("empty".to_owned(), 123)]);
        let diagnostics = super::scan_diagnostics(&test_root(), &[], &totals);
        assert_eq!(diagnostics.skipped_files, 123);
        assert_eq!(diagnostics.skipped_by_reason["empty"], 123);
        assert_eq!(diagnostics.skipped_by_reason["binary"], 0);
        assert!(diagnostics.skipped_samples.is_empty());
    }

    #[test]
    fn toolset_metadata_describes_cli_output_and_interactive_setup() {
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/toolsets.json"))
                .expect("MCP toolset metadata");
        for (profile, server) in [
            (
                "agent",
                ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new())),
            ),
            (
                "full",
                ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus)),
            ),
        ] {
            let instructions = server.get_info().instructions.expect("instructions");
            assert!(instructions.contains("Respect declined or cancelled index setup"));
            assert!(instructions.contains("Use zvec_grep_find_definition"));
            assert_eq!(
                Some(instructions.as_str()),
                expected[profile]["instructions"].as_str()
            );
            let search = server
                .listed_tools()
                .into_iter()
                .find(|tool| tool.name == AGENT_TOOL_NAME)
                .expect("search tool");
            let description = search.description.expect("search description");
            assert!(description.contains("accepted setup starts a background build"));
            assert!(description.contains("Use zvec_grep_find_definition"));
            assert_eq!(
                Some(description.as_ref()),
                expected[profile]["search_description"].as_str()
            );
        }
    }

    #[test]
    fn claude_instructions_fit_the_host_limit_for_both_toolsets() {
        for (server, exact_tool) in [
            (
                ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new())),
                "native Grep or rg",
            ),
            (
                ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus)),
                "zvec_grep_rg",
            ),
        ] {
            let instructions = server
                .server_info(Some("claude-code"))
                .instructions
                .expect("instructions");
            let len = instructions.encode_utf16().count();
            assert!(
                len <= 2_048,
                "{} instructions have {len} UTF-16 code units",
                server.toolset
            );
            assert!(instructions.contains("Use zvec_grep_find_definition"));
            assert!(
                instructions.contains(&format!("Use {exact_tool} for other exact-only lookups"))
            );
            assert!(instructions.contains("Require explicit user authorization"));
            assert!(instructions.contains("Respect declined or cancelled setup."));
            assert!(instructions.contains("Use sufficient served_from_current_index results"));
            assert!(instructions.contains(r#""fuse":true"#));

            for tool in server.listed_tools() {
                let len = tool
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .encode_utf16()
                    .count();
                assert!(
                    len <= 2_048,
                    "{} description has {len} UTF-16 code units",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn agent_server_exposes_search_and_relationships() {
        let server = ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new()));
        let tools = server.listed_tools();
        let names = tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, super::AGENT_TOOL_NAMES);
        assert!(server.get_info().instructions.is_some());
    }

    #[test]
    fn full_server_exposes_all_tools() {
        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let names = server
            .listed_tools()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, FULL_TOOL_NAMES);
        assert!(
            server
                .get_info()
                .instructions
                .is_some_and(|instructions| instructions.contains("zvec_grep_index"))
        );
    }

    #[tokio::test]
    async fn mcp_list_contract() {
        use rmcp::{ServiceExt, model::CallToolRequestParams};
        use serde_json::json;

        let server =
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus));
        let tools = server.listed_tools();
        let (server_io, client_io) = tokio::io::duplex(8192);
        let task = tokio::spawn(async move {
            server
                .serve(server_io)
                .await
                .expect("server")
                .waiting()
                .await
        });
        let client = ().serve(client_io).await.expect("client");
        for name in super::AGENT_TOOL_NAMES
            .into_iter()
            .filter(|name| *name != "zvec_grep_read_media")
            .chain(["zvec_grep_index"])
        {
            let tool = tools.iter().find(|tool| tool.name == name).expect("tool");
            let schema = &tool.input_schema;
            let required = schema["required"].as_array().expect("required");
            assert!(schema["properties"].get("insensitiveGlobs").is_none());
            let mut fields = vec!["globs"];
            let mut args = if name == AGENT_TOOL_NAME {
                fields.extend([
                    "queries",
                    "fts",
                    "vector",
                    "fileTypes",
                    "excludedFileTypes",
                    "includedFormats",
                    "excludedFormats",
                    "categories",
                    "excludedCategories",
                ]);
                json!({"root": test_root(), "query": "run"})
            } else if name == "zvec_grep_index" {
                fields.extend(["ignoreFiles", "includedFormats", "excludedFormats"]);
                json!({"root": test_root()})
            } else {
                json!({"root": test_root(), "symbol": "run"})
            };
            let deserializes = |value| {
                if name == AGENT_TOOL_NAME {
                    serde_json::from_value::<SearchInput>(value).is_ok()
                } else if name == "zvec_grep_index" {
                    serde_json::from_value::<IndexInput>(value).is_ok()
                } else if name == "zvec_grep_find_definition" {
                    serde_json::from_value::<super::DefinitionInput>(value).is_ok()
                } else {
                    serde_json::from_value::<super::RelationshipInput>(value).is_ok()
                }
            };
            for field in fields {
                let property = &schema["properties"][field];
                assert_eq!(property["type"], "array", "{name}.{field}");
                if field == "globs" {
                    assert_eq!(
                        property["items"]["anyOf"],
                        json!([{"type": "string"}, {"$ref": "#/$defs/GlobInput"}]),
                        "{name}.globs must expose both element types on the outer array"
                    );
                    let shapes = property["anyOf"].as_array().expect("both array shapes");
                    assert_eq!(shapes.len(), 2);
                    assert!(shapes.iter().all(|s| s["type"] == "array"));
                    assert_eq!(shapes[0]["items"]["type"], "string");
                    assert_eq!(shapes[0]["items"]["maxLength"], 1024);
                    assert_eq!(shapes[1]["items"]["$ref"], "#/$defs/GlobInput");
                    let rule = &schema["$defs"]["GlobInput"];
                    assert_eq!(rule["required"], json!(["pattern"]));
                    assert_eq!(rule["properties"]["pattern"]["maxLength"], 1024);
                    assert_eq!(rule["properties"]["caseInsensitive"]["type"], "boolean");
                    assert_eq!(rule["additionalProperties"], false);
                } else {
                    assert_eq!(property["items"]["type"], "string");
                    assert!(property.get("anyOf").is_none());
                }
                assert!(property.get("oneOf").is_none());
                assert!(!required.contains(&json!(field)));
                let (count, length) = if matches!(field, "queries" | "fts" | "vector") {
                    (32, 4000)
                } else {
                    (128, 1024)
                };
                assert_eq!(property["maxItems"], count);
                if field != "globs" {
                    assert_eq!(property["items"]["maxLength"], length);
                }
                assert!(deserializes(args.clone()), "{name}.{field} omitted");
                let (valid, invalid) = if field == "globs" {
                    args[field] = json!(["src/**", "!src/tests/**"]);
                    assert!(deserializes(args.clone()), "{name}.globs string array");
                    (
                        json!([{"pattern":"*.rs","caseInsensitive":true},{"pattern":"!test.rs"}]),
                        json!(["src/**", {"pattern":"!tests/**"}]),
                    )
                } else {
                    (json!(["run"]), json!([{"pattern":"src/**"}]))
                };
                args[field] = valid;
                assert!(deserializes(args.clone()), "{name}.{field}");
                for bad in [
                    json!(null),
                    json!("src/**"),
                    json!(r#"["src/**"]"#),
                    invalid,
                    json!(["src/**", 1]),
                ] {
                    args[field] = bad;
                    // Option<T> accepts null in serde. The MCP entry point rejects it.
                    if !args[field].is_null() {
                        assert!(!deserializes(args.clone()), "{name}.{field}");
                    }
                    let request = CallToolRequestParams::new(name)
                        .with_arguments(args.as_object().expect("arguments").clone());
                    let error = client.call_tool(request).await.expect_err("invalid list");
                    let rmcp::ServiceError::McpError(error) = error else {
                        panic!("expected an MCP parameter error, got {error:?}");
                    };
                    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
                    if args[field].is_null() {
                        assert_eq!(
                            error.message,
                            format!("{field} cannot be null; omit the field to use its default")
                        );
                    } else if field == "globs" {
                        assert!(error.message.starts_with(
                            "globs must be an array of strings or an array of rule objects"
                        ));
                    } else {
                        assert!(
                            error.message.starts_with(&format!(
                                "{field} must be an array of strings, e.g. ["
                            ))
                        );
                    }
                }
                args.as_object_mut().expect("arguments").remove(field);
            }
        }
        client.cancel().await.expect("close client");
        task.await.expect("server task").expect("server stop");
    }

    #[test]
    fn listed_optional_scalars_use_provider_compatible_types() {
        for server in [
            ZvecGrepMcpServer::agent_direct(Arc::new(ZvecGrep::new())),
            ZvecGrepMcpServer::full_direct(Arc::new(ZvecGrep::new()), Arc::new(FixedStatus)),
        ] {
            for tool in server.listed_tools() {
                let fields: &[(&str, &str)] = match tool.name.as_ref() {
                    AGENT_TOOL_NAME => &[
                        ("limit", "integer"),
                        ("embeddingConcurrency", "integer"),
                        ("fuse", "boolean"),
                        ("preferSymbol", "boolean"),
                        ("trace", "boolean"),
                    ],
                    "zvec_grep_index" => &[
                        ("drop", "boolean"),
                        ("rebuild", "boolean"),
                        ("graphIndexing", "boolean"),
                        ("imageIndexing", "string"),
                        ("resetPaths", "boolean"),
                        ("includeHidden", "boolean"),
                        ("useDefaultIgnores", "boolean"),
                        ("nestedGit", "boolean"),
                        ("follow", "boolean"),
                        ("embeddingConcurrency", "integer"),
                        ("debug", "boolean"),
                        ("wait", "boolean"),
                    ],
                    _ => continue,
                };
                let schema = serde_json::to_value(&tool.input_schema).expect("input schema");
                let required = schema["required"].as_array().expect("required root");
                assert!(required.contains(&serde_json::json!("root")));
                assert_eq!(schema["additionalProperties"], false);
                for (field, scalar) in fields {
                    let property = &schema["properties"][field];
                    assert_eq!(property["type"], *scalar, "{}.{field}", tool.name);
                    assert!(!required.contains(&serde_json::json!(field)));
                    assert!(property.get("anyOf").is_none());
                    assert!(property.get("oneOf").is_none());
                }
                assert_eq!(schema["properties"]["embeddingConcurrency"]["minimum"], 1);
                if tool.name == AGENT_TOOL_NAME {
                    assert_eq!(schema["properties"]["limit"]["minimum"], 1);
                    assert_eq!(schema["properties"]["limit"]["maximum"], 50);
                } else {
                    assert!(schema["properties"].get("apiKey").is_none());
                    // Explicit null clears these settings, unlike ordinary Option<T>.
                    for field in ["maxDepth", "maxFileSizeBytes"] {
                        let types = schema["properties"][field]["type"]
                            .as_array()
                            .expect("nullable reset input");
                        assert!(types.contains(&serde_json::json!("integer")));
                        assert!(types.contains(&serde_json::json!("null")));
                        assert!(!required.contains(&serde_json::json!(field)));
                    }
                    assert_eq!(schema["properties"]["maxFileSizeBytes"]["minimum"], 0);
                }
            }
        }
    }

    #[test]
    fn search_optional_scalars_keep_strict_runtime_types() {
        let base = serde_json::json!({"root": test_root(), "query": "needle"});
        let omitted: SearchInput = serde_json::from_value(base.clone()).expect("optional scalars");
        assert!(omitted.limit.is_none());
        assert!(omitted.fuse.is_none());
        for (field, typed) in [
            ("limit", serde_json::json!(15)),
            ("embeddingConcurrency", serde_json::json!(2)),
            ("fuse", serde_json::json!(true)),
            ("preferSymbol", serde_json::json!(false)),
            ("trace", serde_json::json!(true)),
        ] {
            for value in [typed.clone(), serde_json::Value::Null] {
                let mut arguments = base.clone();
                arguments[field] = value;
                serde_json::from_value::<SearchInput>(arguments)
                    .expect("typed or legacy null input")
                    .into_request()
                    .expect("valid search request");
            }
            let mut arguments = base.clone();
            arguments[field] = serde_json::json!(typed.to_string());
            assert!(
                serde_json::from_value::<SearchInput>(arguments).is_err(),
                "{field}"
            );
        }
        let mut arguments = base;
        arguments["limit"] = serde_json::json!(15);
        arguments["fuse"] = serde_json::json!(true);
        let typed: SearchInput = serde_json::from_value(arguments).expect("typed arguments");
        assert_eq!(typed.limit, Some(15));
        assert_eq!(typed.fuse, Some(true));
    }

    #[test]
    fn zero_embedding_concurrency_is_rejected_at_the_transport_boundary() {
        let error = serde_json::from_value::<SearchInput>(serde_json::json!({
            "root": test_root(), "query": "needle", "embeddingConcurrency": 0,
        }))
        .expect("integer input")
        .into_request()
        .expect_err("positive concurrency");
        assert_eq!(error, "embeddingConcurrency must be greater than zero");
        for reference in ["local/all-minilm-l6-v2", "local/potion-code-16m-v2"] {
            let error = serde_json::from_value::<IndexInput>(serde_json::json!({
                "root": test_root(), "embedding": reference, "embeddingConcurrency": 0,
            }))
            .expect("integer input")
            .into_request()
            .err()
            .expect("positive concurrency");
            assert_eq!(error, "embeddingConcurrency must be greater than zero");
        }
    }

    #[test]
    fn index_optional_scalars_keep_strict_runtime_types() {
        let base = serde_json::json!({"root": test_root()});
        let omitted: IndexInput = serde_json::from_value(base.clone()).expect("optional scalars");
        assert!(omitted.embedding_concurrency.is_none());
        assert!(omitted.wait.is_none());
        for field in [
            "drop",
            "rebuild",
            "resetPaths",
            "graphIndexing",
            "includeHidden",
            "useDefaultIgnores",
            "nestedGit",
            "follow",
            "embeddingConcurrency",
            "debug",
            "wait",
        ] {
            let typed = if field == "embeddingConcurrency" {
                serde_json::json!(2)
            } else {
                serde_json::json!(false)
            };
            for value in [typed.clone(), serde_json::Value::Null] {
                let mut arguments = base.clone();
                arguments[field] = value;
                serde_json::from_value::<IndexInput>(arguments)
                    .expect("typed or legacy null input")
                    .into_request()
                    .expect("valid index request");
            }
            let mut arguments = base.clone();
            arguments[field] = serde_json::json!(typed.to_string());
            assert!(
                serde_json::from_value::<IndexInput>(arguments).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn index_input_accepts_default_and_collection_overrides() {
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "embedding": "local/potion-code-16m-v2",
            "embeddingRoutes": {"text":"local/bekko-256-int8","image":"qwen/qwen3-vl-embedding"},
            "device": "cpu"
        }))
        .expect("model input");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("model request")
        else {
            panic!("index");
        };
        assert_eq!(
            options.text_embedding.as_deref(),
            Some("local/bekko-256-int8")
        );
        assert_eq!(
            options.image_embedding.as_deref(),
            Some("qwen/qwen3-vl-embedding")
        );
        let model = options.embedding.expect("selected model");
        assert_eq!(model.reference, "local/potion-code-16m-v2");
        assert_eq!(model.device, super::Device::Cpu);

        for patch in [
            serde_json::json!({"embeddingRoutes": {"code":"one"}}),
            serde_json::json!({"embedding":["one", "two"]}),
        ] {
            let mut value = patch;
            value["root"] = serde_json::json!(test_root());
            assert!(serde_json::from_value::<IndexInput>(value).is_err());
        }
        let schema =
            serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index input schema");
        assert!(schema["properties"].get("embedding").is_some());
        assert!(schema["properties"].get("embeddingRoutes").is_some());
        assert!(schema["properties"].get("includeHidden").is_some());
        assert!(schema["properties"].get("hidden").is_none());
        assert!(schema["properties"].get("useDefaultIgnores").is_some());
        assert!(schema["properties"].get("noIgnore").is_none());
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn collection_updates_preserve_omitted_models_and_validate_resets() {
        let request = |routes| {
            let input: IndexInput = serde_json::from_value(serde_json::json!({
                "root": test_root(), "embeddingRoutes": routes
            }))
            .expect("routes");
            input.into_request()
        };
        for (routes, text, image) in [
            (
                serde_json::json!({"text":" qwen/qwen3-vl-embedding "}),
                Some("qwen/qwen3-vl-embedding"),
                None,
            ),
            (
                serde_json::json!({"image":"local/embeddinggemma-2"}),
                None,
                Some("local/embeddinggemma-2"),
            ),
            (
                serde_json::json!({"text":"default","image":"default"}),
                Some("default"),
                Some("default"),
            ),
        ] {
            let IndexToolRequest::Index { options, .. } = request(routes).expect("index") else {
                panic!("index");
            };
            assert!(options.embedding.is_none());
            assert_eq!(options.text_embedding.as_deref(), text);
            assert_eq!(options.image_embedding.as_deref(), image);
        }
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"image":""}),
            serde_json::json!({"text":"  "}),
            serde_json::json!({"image":"image=default"}),
        ] {
            assert!(request(invalid).is_err());
        }
    }

    #[test]
    fn image_indexing_distinguishes_inheritance_from_explicit_auto() {
        use super::ImageIndexing;
        use serde_json::json;
        let schema = serde_json::to_value(schemars::schema_for!(IndexInput)).expect("schema");
        assert_eq!(
            schema["properties"]["imageIndexing"]["enum"],
            json!(["auto", "enabled", "disabled"])
        );
        let base = json!({"root": test_root()});
        for (value, policy) in [
            (None, None),
            (Some("auto"), Some(ImageIndexing::Auto)),
            (Some("enabled"), Some(ImageIndexing::Enabled)),
            (Some("disabled"), Some(ImageIndexing::Disabled)),
        ] {
            let mut args = base.clone();
            if let Some(value) = value {
                args["imageIndexing"] = json!(value);
            }
            let input: IndexInput = serde_json::from_value(args).expect("image policy");
            let IndexToolRequest::Index { options, .. } = input.into_request().expect("index")
            else {
                panic!("index");
            };
            assert_eq!(options.image_indexing, policy);
        }
        for invalid in [json!(true), json!("false"), json!("off")] {
            let mut args = base.clone();
            args["imageIndexing"] = invalid;
            assert!(serde_json::from_value::<IndexInput>(args).is_err());
        }
        let drop_input: IndexInput = serde_json::from_value(json!({
            "root": test_root(), "drop": true, "imageIndexing": "auto",
        }))
        .expect("drop");
        assert!(drop_input.into_request().is_err());
    }

    #[tokio::test]
    async fn invalid_image_policies_fail_consent_preflight_before_background_indexing() {
        use serde_json::json;

        let root = tempfile::tempdir().expect("workspace");
        let signal = tokio_util::sync::CancellationToken::new();
        for mut args in [
            json!({"imageIndexing": "enabled"}),
            json!({"imageIndexing": "disabled", "embeddingRoutes": {"image": "qwen/qwen3-vl-embedding"}}),
        ] {
            args["root"] = json!(root.path());
            args["embedding"] = json!("local/potion-code-16m-v2");
            let input: IndexInput = serde_json::from_value(args).expect("tool input");
            let IndexToolRequest::Index { options, wait, .. } =
                input.into_request().expect("index")
            else {
                panic!("index");
            };
            assert!(!wait);
            let error = super::consent::index_targets(&options, &signal)
                .await
                .expect_err("invalid image policy");
            assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
            assert!(error.message().contains("Image indexing"));
        }
        assert!(!root.path().join(".zvec-grep").exists());
    }

    #[test]
    fn index_updates_preserve_explicit_values() {
        for value in [None, Some(false), Some(true)] {
            let parsed: IndexInput = serde_json::from_value(serde_json::json!({
                "root": test_root(), "graphIndexing": value
            }))
            .expect("graph setting");
            let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("index")
            else {
                panic!("index");
            };
            assert_eq!(options.graph_indexing, value);
        }

        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "globs": [], "includedFormats": [], "excludedFormats": [],
            "includeHidden": false, "followSymlinks": false, "nestedGit": false, "ignoreFiles": [],
            "maxDepth": null, "maxFileSizeBytes": null
        }))
        .expect("valid test fixture");
        let IndexToolRequest::Index { options, .. } =
            parsed.into_request().expect("valid test fixture")
        else {
            panic!("index");
        };
        assert_eq!(options.scan.globs, Some(Vec::new()));
        assert_eq!(options.scan.included_formats, Some(Vec::new()));
        assert_eq!(options.scan.excluded_formats, Some(Vec::new()));
        assert_eq!(options.scan.include_hidden, Some(false));
        assert_eq!(options.scan.follow_symlinks, Some(false));
        assert_eq!(options.scan.nested_git, Some(false));
        assert_eq!(options.scan.use_default_ignores, None);
        assert_eq!(options.scan.ignore_files, Some(Vec::new()));
        assert_eq!(options.scan.max_depth, Some(None));
        assert_eq!(options.scan.max_file_size_bytes, Some(None));

        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "maxFileSizeBytes": 0
        }))
        .expect("zero file size");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("index request")
        else {
            panic!("index");
        };
        assert_eq!(options.scan.max_file_size_bytes, Some(Some(0)));
    }

    #[test]
    fn fts_mcp_options_preserve_empty_values_and_are_rejected_for_drop() {
        let input = serde_json::json!({
            "root": test_root(), "ftsTokenizer": "standard", "ftsFilters": [], "ftsExtraParams": {}, "rebuild": true,
            "autoCodeFilter": false
        });
        let parsed: IndexInput = serde_json::from_value(input.clone()).expect("FTS input");
        let IndexToolRequest::Index { options, .. } = parsed.into_request().expect("index") else {
            panic!("expected index");
        };
        assert_eq!(
            serde_json::to_value(&options.fts).expect("FTS update"),
            serde_json::json!({"tokenizer":"standard","filters":[],"extraParams":{}})
        );
        assert_eq!(options.auto_code_filter, Some(false));
        for field in [
            "ftsTokenizer",
            "ftsFilters",
            "ftsExtraParams",
            "autoCodeFilter",
        ] {
            let mut drop = serde_json::json!({"root": test_root(), "drop": true});
            drop[field] = input[field].clone();
            let parsed: IndexInput = serde_json::from_value(drop).expect("drop input");
            assert!(parsed.into_request().is_err(), "{field}");
        }
        let parsed: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "drop": true, "ftsLang": "unknown"
        }))
        .expect("preset with drop");
        let Err(error) = parsed.into_request() else {
            panic!("preset cannot apply to drop");
        };
        assert!(error.contains("drop: true"));
        assert!(
            serde_json::from_value::<SearchInput>(serde_json::json!({
                "root": test_root(), "fts": ["needle"], "ftsLang": "ru"
            }))
            .is_err()
        );
    }

    #[test]
    fn index_formats_use_the_query_catalog_and_preserve_saved_rules() {
        let input: IndexInput = serde_json::from_value(serde_json::json!({
            "root": test_root(),
            "includedFormats": ["rust", "typescript"],
            "excludedFormats": ["json"]
        }))
        .expect("index formats");
        let IndexToolRequest::Index { options, .. } = input.into_request().expect("index request")
        else {
            panic!("index request expected");
        };
        let query: SearchInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "query": "needle",
            "includedFormats": ["rust", "typescript"], "excludedFormats": ["json"]
        }))
        .expect("query formats");
        let query = query.into_request().expect("query request");
        assert_eq!(
            options.scan.included_formats,
            Some(query.filter.included_formats)
        );
        assert_eq!(
            options.scan.excluded_formats,
            Some(query.filter.excluded_formats)
        );
        let saved = options
            .scan
            .apply(&super::ScanRules::default())
            .expect("saved scan rules");
        let output = serde_json::to_value(super::RootSpecOutput::new(&test_root(), &saved))
            .expect("scan status");
        assert_eq!(
            output["included_formats"],
            serde_json::json!(["rust", "typescript"])
        );
        assert_eq!(output["excluded_formats"], serde_json::json!(["json"]));

        let IndexToolRequest::Index { options, .. } =
            index_input().into_request().expect("omitted formats")
        else {
            panic!("index request expected");
        };
        assert_eq!(options.scan.included_formats, None);
        assert_eq!(options.scan.excluded_formats, None);
        let unchanged = options.scan.apply(&saved).expect("unchanged formats");
        assert_eq!(unchanged.included_formats(), saved.included_formats());
        assert_eq!(unchanged.excluded_formats(), saved.excluded_formats());
    }

    #[test]
    fn index_rejects_unknown_formats_and_formats_combined_with_drop() {
        for field in ["includedFormats", "excludedFormats"] {
            for (value, drop) in [
                (serde_json::json!(["not-a-format"]), false),
                (serde_json::json!(["rust"]), true),
                (serde_json::json!([]), true),
            ] {
                let mut input = serde_json::json!({"root": test_root(), "drop": drop});
                input[field] = value;
                let input: IndexInput = serde_json::from_value(input).expect("index input");
                assert!(input.into_request().is_err(), "{field}, drop={drop}");
            }
        }
    }

    #[test]
    fn index_lists_preserve_saved_rules_when_omitted_and_clear_on_empty_arrays() {
        use serde_json::json;
        let request = |mut args: serde_json::Value| {
            args["root"] = json!(test_root());
            let input: IndexInput = serde_json::from_value(args).expect("index input");
            let IndexToolRequest::Index { options, .. } =
                input.into_request().expect("index request")
            else {
                panic!("index request expected");
            };
            options.scan
        };
        let initial = request(json!({
            "includedFormats": ["rust"], "excludedFormats": ["json"], "ignoreFiles": [".ignore"],
            "globs": [{"pattern":"*.MD","caseInsensitive":true},{"pattern":"secret/**"},{"pattern":"notes/**","caseInsensitive":true}]
        }));
        let initial = initial.apply(&super::ScanRules::default()).expect("save");
        let saved: super::ScanRules =
            serde_json::from_value(serde_json::to_value(&initial).expect("persist"))
                .expect("reload");
        assert_eq!(saved, initial);
        let unchanged = request(json!({}));
        assert_eq!(unchanged.apply(&saved).expect("preserve"), saved);
        let status =
            serde_json::to_value(super::RootSpecOutput::new(&test_root(), &saved)).expect("status");
        assert_eq!(
            status["glob_rules"],
            json!([
                {"pattern": "*.MD", "caseInsensitive": true},
                {"pattern": "secret/**", "caseInsensitive": false},
                {"pattern": "notes/**", "caseInsensitive": true}
            ])
        );
        let replay = request(json!({"globs":status["glob_rules"]}));
        assert_eq!(
            replay
                .apply(&super::ScanRules::default())
                .expect("restore")
                .globs(),
            saved.globs()
        );
        let replaced = request(json!({"globs":["*.rs"]}));
        assert_eq!(
            replaced.apply(&saved).expect("replace").globs(),
            &[super::GlobRule::from("*.rs")]
        );
        let cleared = request(json!({
            "globs": [], "ignoreFiles": [],
            "includedFormats": [], "excludedFormats": []
        }));
        assert_eq!(
            cleared.apply(&saved).expect("clear"),
            super::ScanRules::default()
        );
    }

    #[test]
    fn running_index_completion_includes_the_unchanged_baseline() {
        use zg_engine::api::{
            index::progress::{IndexProgress, IndexProgressPhase},
            info::result::{IndexStats, IndexStatus, IndexStatusSnapshot},
        };
        let runtime = super::IndexRuntimeSnapshot {
            index_status: Some(IndexStatusSnapshot {
                status: IndexStatus::Stale,
                stats: Some(IndexStats {
                    files_scanned: 1001,
                    files_unchanged: 1000,
                    ..Default::default()
                }),
                checked_epoch_ms: 0,
            }),
            completion_baseline: None,
            watcher_active: false,
            dirty_revision: 0,
            indexed_revision: 0,
            active_job_id: None,
            job_state: Some(super::IndexOperationState::Running),
            progress: Some(IndexProgress {
                phase: IndexProgressPhase::Indexing,
                setup_warning: None,
                files_total: Some(1),
                files_indexed: Some(1),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            }),
            error: None,
        };
        let output = super::IndexRuntimeStatusOutput::from(runtime.clone());
        let completion = output.completion.expect("running completion");
        assert_eq!((completion.completed, completion.total), (1001, 1001));

        let mut detached = runtime;
        detached.completion_baseline = detached.index_status.take();
        let output = super::IndexRuntimeStatusOutput::from(detached);
        assert!(output.index_status.is_none());
        let completion = output.completion.expect("retained completion baseline");
        assert_eq!((completion.completed, completion.total), (1001, 1001));
    }

    #[test]
    fn index_contract_rejects_native_types_and_query_only_categories() {
        let schema =
            serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index input schema");
        let output_schema = serde_json::to_value(schemars::schema_for!(super::RootSpecOutput))
            .expect("scan status schema");
        for (input_field, output_field) in [
            ("fileTypes", "file_types"),
            ("excludedFileTypes", "excluded_file_types"),
            ("categories", "categories"),
            ("excludedCategories", "excluded_categories"),
        ] {
            let mut value = serde_json::json!({ "root": test_root() });
            value[input_field] = serde_json::json!([]);
            assert!(serde_json::from_value::<IndexInput>(value).is_err());
            assert!(schema["properties"].get(input_field).is_none());
            assert!(output_schema["properties"].get(output_field).is_none());
        }
        for (input_field, output_field) in [
            ("includedFormats", "included_formats"),
            ("excludedFormats", "excluded_formats"),
        ] {
            assert!(schema["properties"].get(input_field).is_some());
            assert!(output_schema["properties"].get(output_field).is_some());
        }
    }

    #[test]
    fn scan_switches_are_index_only_and_status_preserves_both_boolean_values() {
        for value in [true, false] {
            let input: IndexInput = serde_json::from_value(serde_json::json!({
                "root": test_root(), "includeHidden": value,
                "nestedGit": value, "useDefaultIgnores": value
            }))
            .expect("index input");
            let IndexToolRequest::Index { options, .. } =
                input.into_request().expect("index request")
            else {
                panic!("index");
            };
            assert_eq!(options.scan.nested_git, Some(value));
            assert_eq!(options.scan.include_hidden, Some(value));
            assert_eq!(options.scan.use_default_ignores, Some(value));
            for field in ["includeHidden", "nestedGit", "useDefaultIgnores"] {
                let mut input = serde_json::json!({"root": test_root(), "query": "needle"});
                input[field] = serde_json::json!(value);
                assert!(serde_json::from_value::<SearchInput>(input).is_err());
            }
            let output = super::RootSpecOutput::new(
                &test_root(),
                &super::ScanRulesUpdate {
                    include_hidden: Some(value),
                    nested_git: Some(value),
                    use_default_ignores: Some(value),
                    ..Default::default()
                }
                .apply(&super::ScanRules::default())
                .expect("saved scan rules"),
            );
            let output = serde_json::to_value(output).expect("status output");
            assert_eq!(
                output
                    .get("include_hidden")
                    .and_then(serde_json::Value::as_bool),
                value.then_some(true)
            );
            assert!(output.get("hidden").is_none());
            assert_eq!(output["nested_git"], value);
            assert_eq!(output["use_default_ignores"], value);
        }
        assert!(index_input().into_request().is_ok());
        let IndexToolRequest::Index { options, .. } =
            index_input().into_request().expect("omitted option")
        else {
            panic!("index");
        };
        assert_eq!(options.scan.nested_git, None);
        assert_eq!(options.scan.include_hidden, None);
        assert_eq!(options.scan.use_default_ignores, None);
    }

    #[test]
    fn search_accepts_ordered_globs_and_engine_formats_and_rejects_scan_options() {
        let parsed: SearchInput = serde_json::from_value(serde_json::json!({
            "root": test_root(), "query": "needle",
            "globs": [{"pattern":"*.rs","caseInsensitive":true}, {"pattern":"!test.rs"}, {"pattern":" notes/** "}],
            "includedFormats": ["rust"], "categories": ["code"],
            "modifiedAfter": 0, "modifiedBefore": 20, "symbolTypes": ["function"]
        }))
        .expect("valid test fixture");
        let request = parsed.into_request().expect("valid test fixture");
        assert_eq!(request.filter.globs[0].pattern, "*.rs");
        assert!(request.filter.globs[0].case_insensitive);
        assert_eq!(request.filter.globs[1].pattern, "!test.rs");
        assert!(!request.filter.globs[1].case_insensitive);
        assert_eq!(request.filter.globs[2].pattern, " notes/** ");
        assert_eq!(request.filter.included_formats[0].as_str(), "rust");
        assert_eq!(request.filter.categories[0].as_str(), "code");
        assert_eq!(request.filter.modified_after_epoch_ms, Some(0));
        assert_eq!(request.filter.modified_before_epoch_ms, Some(20));
        assert_eq!(
            request.filter.symbol_types,
            vec![super::SymbolType::Function]
        );
        assert_eq!(request.rg_options.modified_after_epoch_ms, None);
        assert!(request.globs.is_empty() && request.file_types.is_empty());
        assert!(
            serde_json::from_value::<SearchInput>(serde_json::json!({
                "root": test_root(), "query": "needle", "includeHidden": true
            }))
            .is_err()
        );
    }

    #[test]
    fn maps_full_index_to_index_request() {
        let request = index_input()
            .into_request()
            .expect("index input should map");
        let IndexToolRequest::Index {
            options: request,
            wait,
            debug,
        } = request
        else {
            panic!("index tool must create an index request");
        };
        assert!(wait);
        assert!(debug);
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(
            request.scan.globs.as_ref().expect("valid test fixture")[0].pattern,
            "*.rs"
        );
        assert_eq!(
            request
                .embedding
                .as_ref()
                .map(|model| model.reference.as_str()),
            Some("potion-base-8M")
        );
    }

    #[test]
    fn index_is_addressed_by_root_and_rejects_obsolete_names() {
        let input: IndexInput =
            serde_json::from_value(serde_json::json!({"root": test_root()})).expect("root input");
        let IndexToolRequest::Index { options, .. } = input.into_request().expect("index input")
        else {
            panic!("index request");
        };
        assert_eq!(options.root, Some(test_root()));
        assert!(
            serde_json::from_value::<IndexInput>(serde_json::json!({
                "root": test_root(), "name": "docs"
            }))
            .is_err()
        );
        let schema = serde_json::to_value(schemars::schema_for!(IndexInput)).expect("index schema");
        assert!(schema["properties"].get("name").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn rg_command_preserves_unquoted_windows_path_separators() {
        assert_eq!(
            super::scan_rg_command(r"rg needle src\cli").expect("managed rg command"),
            ["rg", "needle", r"src\cli"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn rg_command_preserves_unquoted_shell_escapes() {
        assert_eq!(
            super::scan_rg_command(r"rg needle src\ cli").expect("managed rg command"),
            ["rg", "needle", "src cli"]
        );
    }

    #[test]
    fn maps_full_rg_without_using_a_shell_and_enforces_root_scope() {
        let request = RgInput {
            root: test_root().display().to_string(),
            command: "rg -n -F 'resident manager' src | head -5".to_owned(),
        }
        .into_request()
        .expect("managed rg should map");
        assert!(!request.files);
        let request = request.request;
        assert_eq!(request.root, Some(test_root()));
        assert_eq!(request.query.as_deref(), Some("resident manager"));
        assert_eq!(request.rg_paths, [PathBuf::from("src")]);
        assert_eq!(request.limit, Some(5));
        assert!(request.rg_options.fixed_strings);

        assert!(
            RgInput {
                root: test_root().display().to_string(),
                command: "rg needle ../secret".to_owned(),
            }
            .into_request()
            .is_err()
        );
        assert!(
            RgInput {
                root: test_root().display().to_string(),
                command: "rg $(whoami)".to_owned(),
            }
            .into_request()
            .is_err()
        );
    }

    #[test]
    fn rg_file_listing_maps_paths_without_a_pattern_and_enforces_root_scope() {
        for command in [
            "rg --files",
            "rg --files src -g '*.rs' --null | head -2",
            "rg -0 --files src -e '[' -f ../unused-patterns",
        ] {
            let parsed = RgInput {
                root: test_root().display().to_string(),
                command: command.to_owned(),
            }
            .into_request()
            .expect("file discovery request");
            assert!(parsed.files);
            assert_eq!(parsed.request.root, Some(test_root()));
            assert!(parsed.request.query.is_none());
            if command.contains("src") {
                assert_eq!(parsed.request.rg_paths, [PathBuf::from("src")]);
                assert!(parsed.null);
            }
            if command.contains("head") {
                assert_eq!(parsed.request.limit, Some(2));
                assert_eq!(parsed.request.rg_options.glob_rules[0].pattern, "*.rs");
            }
        }
        let outside = std::env::temp_dir().join("outside-workspace");
        for command in [
            "rg --files ../secret".to_owned(),
            "rg --files --ignore-file ../secret".to_owned(),
            format!("rg --files '{}'", outside.display()),
            "rg --files --json".to_owned(),
            "rg --files=true".to_owned(),
            "rg --null needle".to_owned(),
            "rg --files | head -0".to_owned(),
            "rg --files | sort".to_owned(),
            "rg --files $(whoami)".to_owned(),
        ] {
            assert!(
                RgInput {
                    root: test_root().display().to_string(),
                    command: command.clone(),
                }
                .into_request()
                .is_err(),
                "{command}"
            );
        }
    }

    #[test]
    fn rg_rejects_symlink_following_for_content_search_and_file_listing() {
        for command in [
            "rg -L needle .",
            "rg --follow needle .",
            "rg -nL needle .",
            "rg --files -L",
            "rg --files --follow",
        ] {
            let error = RgInput {
                root: test_root().display().to_string(),
                command: command.to_owned(),
            }
            .into_request()
            .err()
            .expect("MCP rg rejects symlink following");
            assert!(error.contains("--follow"), "{command}: {error}");
        }
        for command in [
            "rg -e --follow .",
            "rg -e -L .",
            "rg --files -- --follow",
            "rg --files -- -L",
            "rg --no-follow needle .",
        ] {
            let parsed = RgInput {
                root: test_root().display().to_string(),
                command: command.to_owned(),
            }
            .into_request()
            .expect("literal patterns and paths do not enable symlink following");
            assert!(!parsed.request.follow, "{command}");
        }
    }

    #[test]
    fn rejects_relative_roots_and_empty_queries() {
        let mut relative = input();
        relative.root = PathBuf::from("workspace").display().to_string();
        assert!(relative.into_request().is_err());

        let mut empty = input();
        empty.query = Some("  ".to_owned());
        empty.fts = None;
        assert!(empty.into_request().is_err());
    }

    fn index_input() -> IndexInput {
        IndexInput {
            index_dir: None,
            graph_indexing: None,
            fts_lang: None,
            fts_tokenizer: None,
            fts_filters: None,
            auto_code_filter: None,
            fts_extra_params: None,
            root: test_root().display().to_string(),
            device: None,
            endpoint: None,
            drop: None,
            embedding_routes: None,
            image_indexing: None,
            embedding: Some("potion-base-8M".to_owned()),
            rebuild: Some(false),
            reset_paths: None,
            included_formats: None,
            excluded_formats: None,
            globs: Some(super::GlobListInput::Strings(vec!["*.rs".into()])),
            include_hidden: None,
            use_default_ignores: None,
            nested_git: None,
            ignore_files: None,
            max_depth: None,
            max_file_size_bytes: None,
            follow_symlinks: None,
            embedding_concurrency: Some(2),
            debug: Some(true),
            wait: Some(true),
        }
    }

    fn make_solid_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut img = image::RgbaImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let r = seed.wrapping_add((x % 251) as u8);
            let g = seed.wrapping_mul(3).wrapping_add((y % 251) as u8);
            let b = u8::try_from((x ^ y) & 0xff).unwrap_or(0);
            *pixel = image::Rgba([r, g, b, 255]);
        }
        let mut bytes = Vec::new();
        let dyn_img = image::DynamicImage::ImageRgba8(img);
        dyn_img
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");
        bytes
    }

    fn build_test_docx_with_four_images_and_formula(path: &Path) {
        use std::io::Write as _;
        let file = std::fs::File::create(path).expect("create docx");
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        zip.start_file("[Content_Types].xml", opts).expect("ct");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
        )
        .expect("write ct");

        zip.start_file("_rels/.rels", opts).expect("rels");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#,
        )
        .expect("write rels");

        zip.start_file("word/_rels/document.xml.rels", opts)
            .expect("doc rels");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img1.png"/>
  <Relationship Id="rIdImg2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img2.png"/>
  <Relationship Id="rIdImg3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img3.png"/>
  <Relationship Id="rIdImg4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img4.png"/>
</Relationships>"#,
        )
        .expect("write doc rels");

        // 4 distinct PNGs (plus an inline OMML block formula -> 5 total media occurrences in one section).
        for (idx, seed) in [(1, 17u8), (2, 73u8), (3, 139u8), (4, 211u8)] {
            zip.start_file(format!("word/media/img{idx}.png"), opts)
                .expect("img");
            zip.write_all(&make_solid_png(128, 96, seed))
                .expect("write img");
        }

        zip.start_file("word/document.xml", opts).expect("doc xml");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"
            xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <w:p>
      <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
      <w:r><w:t>Canary Rollback Architecture</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>When canary deployment fails, execute rollback_procedure immediately to restore traffic stability.</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:drawing><wp:inline><wp:docPr id="1" name="Diagram 1" descr="Canary diagram one"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
    </w:p>
    <w:p>
      <w:r><w:drawing><wp:inline><wp:docPr id="2" name="Diagram 2" descr="Canary diagram two"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg2"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
    </w:p>
    <w:p>
      <w:r><w:drawing><wp:inline><wp:docPr id="3" name="Diagram 3" descr="Canary diagram three"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg3"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
    </w:p>
    <w:p>
      <w:r><w:drawing><wp:inline><wp:docPr id="4" name="Diagram 4" descr="Canary diagram four"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg4"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
    </w:p>
    <w:p>
      <m:oMathPara>
        <m:oMath>
          <m:r><m:t>E=mc^2</m:t></m:r>
        </m:oMath>
      </m:oMathPara>
    </w:p>
  </w:body>
</w:document>"#,
        )
        .expect("write doc xml");
        zip.finish().expect("finish zip");
    }

    async fn spawn_mock_qwen_embedding_server() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body: serde_json::Value =
                        serde_json::from_slice(&buf[header_end..]).unwrap_or_default();
                    let count = body["input"].as_array().map_or(1, Vec::len);
                    let mut emb = vec![0.0_f32; 1_024];
                    emb[0] = 1.0;
                    let data: Vec<_> = (0..count)
                        .map(|index| serde_json::json!({"index": index, "embedding": emb}))
                        .collect();
                    let resp_body = serde_json::json!({"data": data}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/v1/embeddings"), handle)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn t16_t25_t26_end_to_end_docx_mcp_search_media_dedup_and_read_media() {
        use rmcp::{ServiceExt, model::CallToolRequestParams};
        use zg_engine::api::index::{
            IndexOptions,
            options::{Device, EmbeddingModelSpec},
        };

        let (endpoint, mock_task) = spawn_mock_qwen_embedding_server().await;
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical root");
        build_test_docx_with_four_images_and_formula(&root.join("rollback.docx"));

        let engine = Arc::new(ZvecGrep::new());
        let indexed = engine
            .index(IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Cpu,
                }),
                endpoint: Some(endpoint),
                api_key: Some("test-key".into()),
                allow_remote: true,
                ..IndexOptions::default()
            })
            .await
            .expect("index docx");
        assert_eq!(indexed.files_added, 1, "docx must be indexed");

        // Now stop the mock server so any unintended remote call during pure-FTS search or read_media fails!
        mock_task.abort();
        // Also touch a new file on disk to prove T25 pure FTS runs strictly offline without refresh!
        std::fs::write(root.join("unindexed_dirty.txt"), "dirty content").expect("dirty");

        let server = ZvecGrepMcpServer::agent_direct(Arc::clone(&engine));
        let (server_io, client_io) = tokio::io::duplex(262_144);
        let server_task = tokio::spawn(async move {
            server
                .serve(server_io)
                .await
                .expect("server")
                .waiting()
                .await
        });
        let client = ().serve(client_io).await.expect("client");

        // T16 + T25: Multi-group pure-FTS search hitting the SAME section (with 4+ distinct media) twice!
        // 1. Runs strictly offline (mock server is dead, dirty file on disk -> succeeds!).
        // 2. Deduplicates blobs across both query groups and enforces MAX_SEARCH_ATTACHED_IMAGES (3)!
        let mut search_req = CallToolRequestParams::new("zvec_grep_search");
        search_req.arguments = serde_json::json!({
            "root": root,
            "fts": ["rollback_procedure", "Canary Rollback Architecture"]
        })
        .as_object()
        .cloned();
        let search_reply = client.call_tool(search_req).await.expect("mcp search");
        assert_ne!(
            search_reply.is_error,
            Some(true),
            "pure FTS search must succeed offline: {search_reply:?}"
        );
        let ContentBlock::Text(text_block) = &search_reply.content[0] else {
            panic!("first block must be text");
        };
        assert!(
            text_block.text.contains("Canary Rollback Architecture"),
            "{}",
            text_block.text
        );
        assert!(
            text_block.text.contains("attached_media:"),
            "must include attached_media summary: {}",
            text_block.text
        );
        assert!(
            text_block.text.contains("deduplicated"),
            "second query group must deduplicate blobs: {}",
            text_block.text
        );
        assert!(
            text_block
                .text
                .contains("attachment count budget 3 reached"),
            "4th+ distinct blob must be omitted by count budget: {}",
            text_block.text
        );
        assert!(
            !text_block.text.contains("media payload omitted"),
            "S08: unified media planner must never emit contradictory 'media payload omitted' text: {}",
            text_block.text
        );
        assert!(
            text_block.text.contains("media: #1 [") && text_block.text.contains("(attached)"),
            "S08: inline hit media must carry unified #1 (attached) status: {}",
            text_block.text
        );
        assert!(
            text_block.text.contains("media: #2 [") && text_block.text.contains("media: #3 ["),
            "S08: distinct media must receive unified #1, #2, #3 numbering: {}",
            text_block.text
        );
        let serialized_len = serde_json::to_vec(&search_reply)
            .expect("serialize search reply")
            .len();
        assert!(
            serialized_len <= super::MAX_SEARCH_SERIALIZED_RESPONSE_BYTES,
            "S08: serialized MCP response ({serialized_len} bytes) must respect hard cap"
        );
        let attached_images: Vec<_> = search_reply
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image(_)))
            .collect();
        assert_eq!(
            attached_images.len(),
            super::MAX_SEARCH_ATTACHED_IMAGES,
            "must attach at most 3 unique images across all query groups"
        );

        // S08: Also verify serialized-JSON budget enforcement with a tight cap that fits #1
        // (including Base64 + text + trace metadata) but forces #2 to be omitted cleanly!
        let direct_reply = engine
            .context(zg_engine::api::context::ContextOptions {
                root: Some(root.clone()),
                routes: vec![zg_engine::api::context::options::ContextRoute {
                    mode: zg_engine::api::context::options::ContextRouteMode::Fts,
                    query: "rollback_procedure".to_owned(),
                }],
                ..Default::default()
            })
            .await
            .expect("direct fts reply");
        let full_result = super::search_result_with_media_to_tool_result(
            &engine,
            &direct_reply,
            super::SearchPreview::Short,
        )
        .await;
        let full_bytes = serde_json::to_vec(&full_result).expect("full json").len();
        let tight_cap = full_bytes.saturating_sub(1);
        let budgeted_result = super::search_result_with_media_to_tool_result_with_budget(
            &engine,
            &direct_reply,
            super::SearchPreview::Short,
            tight_cap,
        )
        .await;
        let budgeted_bytes = serde_json::to_vec(&budgeted_result)
            .expect("budgeted json")
            .len();
        assert!(
            budgeted_bytes <= tight_cap,
            "S08: actual serialized CallToolResult JSON ({budgeted_bytes}) must stay within tight budget ({tight_cap})"
        );
        let budgeted_images = budgeted_result
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image(_)))
            .count();
        assert!(
            budgeted_images < super::MAX_SEARCH_ATTACHED_IMAGES,
            "S08: tight serialized budget must omit at least one image (attached={budgeted_images})"
        );
        let ContentBlock::Text(budgeted_text) = &budgeted_result.content[0] else {
            panic!("first block must be text");
        };
        assert!(
            budgeted_text.text.contains("serialized response budget"),
            "S08: omitted image must clearly report serialized response budget: {}",
            budgeted_text.text
        );

        // Extract an omitted handle from the text output and fetch it via `zvec_grep_read_media`!
        let omitted_handle = text_block
            .text
            .lines()
            .find(|line| line.contains("attachment count budget") && line.contains("handle="))
            .and_then(|line| line.split("handle=").nth(1))
            .map(str::trim)
            .expect("omitted media handle")
            .to_owned();

        // T16 + T26: Call `zvec_grep_read_media` (default preview rendition) on the omitted handle!
        let mut read_req = CallToolRequestParams::new("zvec_grep_read_media");
        read_req.arguments = serde_json::json!({
            "root": root,
            "handle": omitted_handle
        })
        .as_object()
        .cloned();
        let read_reply = client.call_tool(read_req).await.expect("read_media");
        assert_ne!(read_reply.is_error, Some(true), "{read_reply:?}");
        assert_eq!(read_reply.content.len(), 2, "must return [text, image]");
        let ContentBlock::Text(meta_text) = &read_reply.content[0] else {
            panic!("first block text");
        };
        assert!(
            meta_text.text.contains("path: rollback.docx"),
            "{}",
            meta_text.text
        );
        assert!(
            meta_text.text.contains("rendition: preview"),
            "{}",
            meta_text.text
        );
        assert!(matches!(read_reply.content[1], ContentBlock::Image(_)));

        // Also verify `persisted` rendition works and a tampered handle returns `[media:unauthorized]`.
        let mut persisted_req = CallToolRequestParams::new("zvec_grep_read_media");
        persisted_req.arguments = serde_json::json!({
            "root": root,
            "handle": omitted_handle,
            "rendition": "persisted"
        })
        .as_object()
        .cloned();
        let persisted_reply = client
            .call_tool(persisted_req)
            .await
            .expect("read_media persisted");
        assert_ne!(persisted_reply.is_error, Some(true));
        let ContentBlock::Text(p_text) = &persisted_reply.content[0] else {
            panic!("first block text");
        };
        assert!(
            p_text.text.contains("rendition: persisted"),
            "{}",
            p_text.text
        );

        let mut bad_req = CallToolRequestParams::new("zvec_grep_read_media");
        bad_req.arguments = serde_json::json!({
            "root": root,
            "handle": "zgmv1.tampered.handle"
        })
        .as_object()
        .cloned();
        let bad_reply = client.call_tool(bad_req).await.expect("bad handle");
        assert_eq!(bad_reply.is_error, Some(true));
        let ContentBlock::Text(err_text) = &bad_reply.content[0] else {
            panic!("error text");
        };
        assert!(
            err_text.text.contains("[media:unauthorized]"),
            "{}",
            err_text.text
        );

        // T25: Explicit `autoUpdate: true` on pure FTS against a remote workspace must return INVALID_ARGUMENT!
        let mut conflict_req = CallToolRequestParams::new("zvec_grep_search");
        conflict_req.arguments = serde_json::json!({
            "root": root,
            "fts": ["rollback_procedure"],
            "autoUpdate": true
        })
        .as_object()
        .cloned();
        let conflict_reply = client.call_tool(conflict_req).await.expect("conflict");
        assert_eq!(conflict_reply.is_error, Some(true));
        let ContentBlock::Text(conflict_text) = &conflict_reply.content[0] else {
            panic!("conflict text");
        };
        assert!(
            conflict_text.text.contains("ZG.ENGINE.INVALID_ARGUMENT"),
            "{}",
            conflict_text.text
        );

        client.cancel().await.expect("close client");
        server_task.await.expect("server").expect("stop");
        engine.close();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn s08_unconditional_serialized_budget_enforced_for_zero_image_and_no_media_replies() {
        use zg_engine::api::context::{
            result::{
                ContentRange, ContextCoverage, ContextDiagnostics, ContextItem, ContextItemKind,
                ContextItemStatus, ContextMediaItem, ContextResult, ContextSource,
                LocalPageLocation, MatchedBy, MediaLocation, MediaRenderStatus, WordMediaKind,
                WordPageLocatorMethod,
            },
            stage_trace::StageTrace,
        };

        let engine = ZvecGrep::new();
        let big_body = "oversized_text_segment ".repeat(120);
        let trace: StageTrace = serde_json::from_value(serde_json::json!({
            "version": 1,
            "group_id": "Q1",
            "limit": 10,
            "watched_paths": (0..40).map(|i| format!("docs/nested/module_{i}/spec.docx")).collect::<Vec<_>>(),
            "index_observed": true,
            "index_read_ms": 1.5,
            "routes": {},
            "sizes": { "merged": 10, "fused": 10, "loaded": 10, "selected": 1 },
            "files": {}
        }))
        .expect("stage trace");

        // 1. Media reply whose text + omitted handles + stage trace STILL exceed `tight_cap`
        //    EVEN AFTER ALL attached images are dropped!
        let mut media_item = ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank: 1,
            absolute_path: PathBuf::from("/ws/huge.docx"),
            relative_path: PathBuf::from("huge.docx"),
            range: ContentRange::File,
            excerpt_range: None,
            content_range: ContentRange::File,
            match_ranges: Vec::new(),
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            source_page_spans: Vec::new(),
            media: vec![ContextMediaItem {
                occurrence_id: "occ:0".to_owned(),
                kind: WordMediaKind::Image,
                handle: Some("zgmv1.dummy.handle".to_owned()),
                workspace_root: Some(PathBuf::from("/ws")),
                blob_sha256: Some("a".repeat(64)),
                mime: Some("image/png".to_owned()),
                width: Some(128),
                height: Some(128),
                byte_size: Some(1024),
                alt_text: Some("Diagram".to_owned()),
                title: None,
                caption: Some("Figure 1".to_owned()),
                formula_linear: None,
                formula_label: None,
                location: MediaLocation::Word(LocalPageLocation::VerifiedSpan {
                    pages: vec![1],
                    method: WordPageLocatorMethod::DirectLayout,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
            }],
            retrieval_evidence: Vec::new(),
            embedding_truncated: false,
            content: big_body.clone(),
            outline: None,
            content_role: None,
            status: ContextItemStatus::Fresh,
            score: Some(1.0),
            matched_by: MatchedBy::Fts,
            metadata: None,
            entity_id: None,
            container: None,
            trace: None,
            query_groups: Vec::new(),
            selection_reason: None,
            coverage_group: None,
        };
        let reply_with_media = ContextResult {
            query: "oversized".to_owned(),
            freshness: Some("fresh".to_owned()),
            background_refresh: None,
            indexing: None,
            root: PathBuf::from("/ws"),
            source: ContextSource::Index,
            coverage: ContextCoverage::RankedSample,
            workspace_index: None,
            items: vec![media_item.clone()],
            group_results: Vec::new(),
            stage_traces: vec![trace.clone()],
            diagnostics: ContextDiagnostics::default(),
        };

        let tight_cap = 512usize;
        let budgeted_media = super::search_result_with_media_to_tool_result_with_budget(
            &engine,
            &reply_with_media,
            super::SearchPreview::Full,
            tight_cap,
        )
        .await;
        let media_json_len = serde_json::to_vec(&budgeted_media).expect("json").len();
        assert!(
            media_json_len <= tight_cap,
            "S08: final serialized CallToolResult ({media_json_len} B) MUST stay <= {tight_cap} B even with 0 images"
        );
        assert!(
            budgeted_media
                .content
                .iter()
                .all(|b| !matches!(b, ContentBlock::Image(_))),
            "S08: all images must be omitted under tight budget"
        );
        assert!(
            budgeted_media.meta.is_none(),
            "S08: optional stage trace metadata must be shed before truncating text"
        );
        let ContentBlock::Text(text_block) = &budgeted_media.content[0] else {
            panic!("text block expected");
        };
        assert!(
            text_block.text.contains("response truncated to fit"),
            "S08: truncated text must emit explicit truncation notice: {}",
            text_block.text
        );

        // 2. Zero-media reply (`!reply_has_media`) whose text + trace exceeds `tight_cap` MUST
        //    ALSO obey the hard serialized JSON budget!
        media_item.media.clear();
        let reply_no_media = ContextResult {
            items: vec![media_item],
            stage_traces: vec![trace],
            ..reply_with_media
        };
        let budgeted_text_only = super::search_result_with_media_to_tool_result_with_budget(
            &engine,
            &reply_no_media,
            super::SearchPreview::Full,
            tight_cap,
        )
        .await;
        let text_only_json_len = serde_json::to_vec(&budgeted_text_only).expect("json").len();
        assert!(
            text_only_json_len <= tight_cap,
            "S08: zero-media CallToolResult ({text_only_json_len} B) MUST stay <= {tight_cap} B"
        );
        assert!(budgeted_text_only.meta.is_none());
        let ContentBlock::Text(text_only_block) = &budgeted_text_only.content[0] else {
            panic!("text block expected");
        };
        assert!(
            text_only_block.text.contains("response truncated to fit"),
            "S08: zero-media truncated text must emit explicit notice: {}",
            text_only_block.text
        );
        engine.close();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, clippy::similar_names)]
    async fn s08_s07_r3_budget_recomputes_preview_pages_across_lines_windows_and_never_splits_handles()
     {
        use rmcp::model::CallToolResult;
        use zg_engine::api::context::result::{
            ContentRange, ContextCoverage, ContextDiagnostics, ContextItem, ContextItemKind,
            ContextItemStatus, ContextMediaItem, ContextPageSpan, ContextResult, ContextSource,
            LocalPageLocation, MatchedBy, MediaLocation, MediaRenderStatus, WordMediaKind,
            WordPageCompleteness, WordPageLocatorMethod,
        };

        let make_word_item = |rank: usize,
                              rel: &str,
                              pages: Vec<u32>,
                              content: String,
                              spans: Vec<ContextPageSpan>,
                              windows: Vec<ContentRange>,
                              media: Vec<ContextMediaItem>| {
            let len = content.len();
            let range = ContentRange::Word {
                verified_pages: pages,
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: Vec::new(),
                start_byte_offset: 0,
                end_byte_offset: len,
            };
            ContextItem {
                kind: ContextItemKind::IndexedEntity,
                rank,
                absolute_path: PathBuf::from(format!("/ws/{rel}")),
                relative_path: PathBuf::from(rel),
                range: range.clone(),
                excerpt_range: None,
                content_range: range,
                match_ranges: Vec::new(),
                content_windows: windows,
                pdf_boxes: Vec::new(),
                source_page_spans: spans,
                media,
                retrieval_evidence: Vec::new(),
                embedding_truncated: false,
                content,
                outline: None,
                content_role: None,
                status: ContextItemStatus::Fresh,
                score: Some(1.0),
                matched_by: MatchedBy::Fts,
                metadata: None,
                entity_id: None,
                container: None,
                trace: None,
                query_groups: Vec::new(),
                selection_reason: None,
                coverage_group: None,
            }
        };

        let wrap_reply = |items: Vec<ContextItem>| ContextResult {
            query: "budget".to_owned(),
            freshness: Some("fresh".to_owned()),
            background_refresh: None,
            indexing: None,
            root: PathBuf::from("/ws"),
            source: ContextSource::Index,
            coverage: ContextCoverage::RankedSample,
            workspace_index: None,
            items,
            group_results: Vec::new(),
            stage_traces: Vec::new(),
            diagnostics: ContextDiagnostics::default(),
        };

        let extract_text = |res: &CallToolResult| -> String {
            let ContentBlock::Text(tb) = &res.content[0] else {
                panic!("expected text block");
            };
            tb.text.clone()
        };

        // 1. Cross-page multi-line Word preview (pages 8,9): when budget fits only page 8,
        //    `preview_pages` MUST recompute to `8` (NEVER stale `preview_pages: 8,9`)!
        let p8 = "PageEightLineAlpha visible content on page eight.";
        let p9 = format!(
            "PageNineLineBeta trailing content on page nine that exceeds the serialized budget: {}",
            "page_nine_extra_payload ".repeat(12)
        );
        let multi_line_content = format!("{p8}\n{p9}");
        let multi_line_item = make_word_item(
            1,
            "report.docx",
            vec![8, 9],
            multi_line_content.clone(),
            vec![
                ContextPageSpan {
                    start_byte: 0,
                    end_byte: p8.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: p8.len() + 1,
                    end_byte: multi_line_content.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![9],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            ],
            Vec::new(),
            Vec::new(),
        );
        let multi_line_reply = wrap_reply(vec![multi_line_item.clone()]);
        let full_multi_len = serde_json::to_vec(&super::search_result_to_tool_result_with_budget(
            &multi_line_reply,
            super::SearchPreview::Full,
            usize::MAX,
        ))
        .expect("json")
        .len();
        // Exact target size with page-8-only override + budget notice -> budget sits right at page 8 end
        // (cannot fit any character from page 9).
        let mut p8_only_ov = zg_app::CompactRenderOverrides::default();
        p8_only_ov.item_max_source_bytes.insert((0, 0), p8.len());
        let mut p8_only_text = super::search_format::format_search_result_with_overrides(
            &multi_line_reply,
            super::SearchPreview::Full,
            None,
            Some(&p8_only_ov),
            true,
        );
        super::append_budget_notice(&mut p8_only_text, 0, 999);
        let cap_page8 = serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(
            p8_only_text,
        )]))
        .expect("json")
        .len();
        assert!(cap_page8 < full_multi_len);

        let trimmed_p8 = super::search_result_to_tool_result_with_budget(
            &multi_line_reply,
            super::SearchPreview::Full,
            cap_page8,
        );
        assert!(serde_json::to_vec(&trimmed_p8).expect("json").len() <= cap_page8);
        let p8_out = extract_text(&trimmed_p8);
        assert!(p8_out.contains("PageEightLineAlpha"), "{p8_out}");
        assert!(!p8_out.contains("PageNine"), "{p8_out}");
        assert!(
            p8_out.contains("preview_pages: 8\n"),
            "S07/S08: recomputed preview_pages MUST be 8 only, got:\n{p8_out}"
        );
        assert!(!p8_out.contains("preview_pages: 8,9"), "{p8_out}");

        // Giving a slightly larger budget that admits the start of page 9 updates `preview_pages` to `8,9`.
        let trimmed_p8_plus = super::search_result_to_tool_result_with_budget(
            &multi_line_reply,
            super::SearchPreview::Full,
            cap_page8 + 16,
        );
        assert!(serde_json::to_vec(&trimmed_p8_plus).expect("json").len() <= cap_page8 + 16);
        let p8_plus_out = extract_text(&trimmed_p8_plus);
        assert!(p8_plus_out.contains("PageNine"), "{p8_plus_out}");
        assert!(
            p8_plus_out.contains("preview_pages: 8,9\n"),
            "S07/S08: once page 9 bytes become visible, preview_pages must reflect 8,9:\n{p8_plus_out}"
        );

        // 2a. Cross-page SINGLE LINE with two page spans: budget falls inside page-8 half -> `preview_pages: 8`!
        let seg8 = "SingleLinePage8PrefixTextHere";
        let seg9 = format!(
            "SingleLinePage9SuffixTextMuchLongerSoBudgetCutsInsidePage8Half {}",
            "page_nine_single_line_tail ".repeat(10)
        );
        let split_single = format!("{seg8} {seg9}");
        let split_single_item = make_word_item(
            1,
            "single_split.docx",
            vec![8, 9],
            split_single.clone(),
            vec![
                ContextPageSpan {
                    start_byte: 0,
                    end_byte: seg8.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: seg8.len() + 1,
                    end_byte: split_single.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![9],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            ],
            Vec::new(),
            Vec::new(),
        );
        let split_single_reply = wrap_reply(vec![split_single_item]);
        let mut s2a_ov = zg_app::CompactRenderOverrides::default();
        s2a_ov.item_max_source_bytes.insert((0, 0), 20);
        let mut s2a_probe = super::search_format::format_search_result_with_overrides(
            &split_single_reply,
            super::SearchPreview::Full,
            None,
            Some(&s2a_ov),
            true,
        );
        super::append_budget_notice(&mut s2a_probe, 0, 999);
        let cap_2a = serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(
            s2a_probe,
        )]))
        .expect("json")
        .len()
            + 2;
        let res_2a = super::search_result_to_tool_result_with_budget(
            &split_single_reply,
            super::SearchPreview::Full,
            cap_2a,
        );
        assert!(serde_json::to_vec(&res_2a).expect("json").len() <= cap_2a);
        let out_2a = extract_text(&res_2a);
        assert!(out_2a.contains("SingleLinePage8"), "{out_2a}");
        assert!(!out_2a.contains("SingleLinePage9"), "{out_2a}");
        assert!(
            out_2a.contains("preview_pages: 8\n"),
            "S07/S08: split cross-page single line truncated inside page 8 MUST show preview_pages: 8:\n{out_2a}"
        );

        // 2b. Atomic cross-page SINGLE LINE (`VerifiedSpan([8, 9])`): budget falls mid-line ->
        //     proper sub-span conservatively downgrades to `preview_pages: evidence:8,9`!
        let atomic_line = format!(
            "AtomicCrossPageSingleLineCoveringPagesEightAndNineWithLongerTrailingPayload {}",
            "atomic_span_tail_segment ".repeat(10)
        );
        let atomic_item = make_word_item(
            1,
            "single_atomic.docx",
            vec![8, 9],
            atomic_line.clone(),
            vec![ContextPageSpan {
                start_byte: 0,
                end_byte: atomic_line.len(),
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![8, 9],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            }],
            Vec::new(),
            Vec::new(),
        );
        let atomic_reply = wrap_reply(vec![atomic_item]);
        let mut s2b_ov = zg_app::CompactRenderOverrides::default();
        s2b_ov.item_max_source_bytes.insert((0, 0), 28);
        let mut s2b_probe = super::search_format::format_search_result_with_overrides(
            &atomic_reply,
            super::SearchPreview::Full,
            None,
            Some(&s2b_ov),
            true,
        );
        super::append_budget_notice(&mut s2b_probe, 0, 999);
        let cap_2b = serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(
            s2b_probe,
        )]))
        .expect("json")
        .len()
            + 2;
        let res_2b = super::search_result_to_tool_result_with_budget(
            &atomic_reply,
            super::SearchPreview::Full,
            cap_2b,
        );
        assert!(serde_json::to_vec(&res_2b).expect("json").len() <= cap_2b);
        let out_2b = extract_text(&res_2b);
        assert!(out_2b.contains("AtomicCrossPageSingleLine"), "{out_2b}");
        assert!(!out_2b.contains("TrailingPayload"), "{out_2b}");
        assert!(
            out_2b.contains("preview_pages: evidence:8,9\n"),
            "S07/S08: proper sub-span of atomic multi-page line MUST downgrade to evidence:8,9:\n{out_2b}"
        );

        // 3. Multi-window (`content_windows`) item: Window 0 on page 2, omitted page 5 gap,
        //    Window 1 spanning pages 9 & 10.
        let win0 = "WindowZeroPageTwoContent";
        let gap5 = "MiddleOmittedPageFiveBodyGapText";
        let win1_p9 = "WindowOnePageNineFirstHalf";
        let win1_p10 = format!(
            "WindowOnePageTenSecondHalfMuchLongerPayloadText {}",
            "window_one_page_ten_tail ".repeat(10)
        );
        let win_content = format!("{win0}\n{gap5}\n{win1_p9} {win1_p10}");
        let w0_start = 0;
        let w0_end = win0.len();
        let g5_start = w0_end + 1;
        let g5_end = g5_start + gap5.len();
        let w1_start = g5_end + 1;
        let w1_p9_end = w1_start + win1_p9.len();
        let w1_p10_start = w1_p9_end + 1;
        let w1_end = win_content.len();
        let multi_win_item = make_word_item(
            1,
            "windows.docx",
            vec![2, 5, 9, 10],
            win_content,
            vec![
                ContextPageSpan {
                    start_byte: w0_start,
                    end_byte: w0_end,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![2],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: g5_start,
                    end_byte: g5_end,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![5],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: w1_start,
                    end_byte: w1_p9_end,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![9],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: w1_p10_start,
                    end_byte: w1_end,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![10],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            ],
            vec![
                ContentRange::Word {
                    verified_pages: vec![2],
                    coarse_evidence_pages: Vec::new(),
                    completeness: WordPageCompleteness::Complete,
                    unavailable_reasons: Vec::new(),
                    start_byte_offset: w0_start,
                    end_byte_offset: w0_end,
                },
                ContentRange::Word {
                    verified_pages: vec![9, 10],
                    coarse_evidence_pages: Vec::new(),
                    completeness: WordPageCompleteness::Complete,
                    unavailable_reasons: Vec::new(),
                    start_byte_offset: w1_start,
                    end_byte_offset: w1_end,
                },
            ],
            Vec::new(),
        );
        let multi_win_reply = wrap_reply(vec![multi_win_item]);

        // 3a. Budget cuts right before Window 1 -> only Window 0 visible, `preview_pages: 2`!
        let mut w0_only_ov = zg_app::CompactRenderOverrides::default();
        w0_only_ov.item_max_source_bytes.insert((0, 0), win0.len());
        let mut w0_probe = super::search_format::format_search_result_with_overrides(
            &multi_win_reply,
            super::SearchPreview::Full,
            None,
            Some(&w0_only_ov),
            true,
        );
        super::append_budget_notice(&mut w0_probe, 0, 999);
        let cap_w0 =
            serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(w0_probe)]))
                .expect("json")
                .len();
        let res_w0 = super::search_result_to_tool_result_with_budget(
            &multi_win_reply,
            super::SearchPreview::Full,
            cap_w0,
        );
        assert!(serde_json::to_vec(&res_w0).expect("json").len() <= cap_w0);
        let out_w0 = extract_text(&res_w0);
        assert!(out_w0.contains("WindowZeroPageTwoContent"), "{out_w0}");
        assert!(!out_w0.contains("WindowOnePageNine"), "{out_w0}");
        assert!(
            out_w0.contains("preview_pages: 2\n"),
            "S07/S08: budget dropping 2nd window MUST recompute preview_pages: 2:\n{out_w0}"
        );

        // 3b. Budget cuts mid-Window 1 (inside page-9 half) -> `preview_pages: 2,9` (NEVER 10)!
        let mut w1_half_ov = zg_app::CompactRenderOverrides::default();
        w1_half_ov
            .item_max_source_bytes
            .insert((0, 0), win0.len() + win1_p9.len() - 4);
        let mut w1_probe = super::search_format::format_search_result_with_overrides(
            &multi_win_reply,
            super::SearchPreview::Full,
            None,
            Some(&w1_half_ov),
            true,
        );
        super::append_budget_notice(&mut w1_probe, 0, 999);
        let cap_w1_half =
            serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(w1_probe)]))
                .expect("json")
                .len();
        let res_w1_half = super::search_result_to_tool_result_with_budget(
            &multi_win_reply,
            super::SearchPreview::Full,
            cap_w1_half,
        );
        assert!(serde_json::to_vec(&res_w1_half).expect("json").len() <= cap_w1_half);
        let out_w1_half = extract_text(&res_w1_half);
        assert!(
            out_w1_half.contains("WindowZeroPageTwoContent"),
            "{out_w1_half}"
        );
        assert!(out_w1_half.contains("WindowOnePageNine"), "{out_w1_half}");
        assert!(!out_w1_half.contains("WindowOnePageTen"), "{out_w1_half}");
        assert!(
            out_w1_half.contains("preview_pages: 2,9\n"),
            "S07/S08: budget mid-2nd-window MUST recompute preview_pages: 2,9 (never 10):\n{out_w1_half}"
        );

        // 4. Budget falling in the MIDDLE of a media handle MUST drop the whole media record
        //    rather than truncating mid-handle!
        let handle1 = format!("zgmv1.alpha_handle_token_{}_end", "1".repeat(80));
        let handle2 = format!("zgmv1.beta_handle_token_{}_end", "2".repeat(80));
        let mk_media =
            |occ: &str, caption: &str, handle: &str, sha_char: char, page: u32| ContextMediaItem {
                occurrence_id: occ.to_owned(),
                kind: WordMediaKind::Image,
                handle: Some(handle.to_owned()),
                workspace_root: Some(PathBuf::from("/ws")),
                blob_sha256: Some(sha_char.to_string().repeat(64)),
                mime: Some("image/png".to_owned()),
                width: Some(64),
                height: Some(64),
                byte_size: Some(512),
                alt_text: None,
                title: None,
                caption: Some(caption.to_owned()),
                formula_linear: None,
                formula_label: None,
                location: MediaLocation::Word(LocalPageLocation::VerifiedSpan {
                    pages: vec![page],
                    method: WordPageLocatorMethod::DirectLayout,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
            };
        let handle_item = make_word_item(
            1,
            "handles.docx",
            vec![4],
            "Short body text referencing two figures.".to_owned(),
            vec![ContextPageSpan {
                start_byte: 0,
                end_byte: "Short body text referencing two figures.".len(),
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![4],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            }],
            Vec::new(),
            vec![
                mk_media("doc_occ:0", "Figure 1", &handle1, 'a', 4),
                mk_media("doc_occ:1", "Figure 2", &handle2, 'b', 4),
            ],
        );
        let handle_reply = wrap_reply(vec![handle_item]);
        let full_handle_res = super::search_result_to_tool_result_with_budget(
            &handle_reply,
            super::SearchPreview::Full,
            usize::MAX,
        );
        let full_handle_len = serde_json::to_vec(&full_handle_res).expect("json").len();
        // Place budget squarely inside handle2 (e.g. 20 bytes shorter than full response).
        let cap_mid_handle2 = full_handle_len - 20;
        let res_mid_h2 = super::search_result_to_tool_result_with_budget(
            &handle_reply,
            super::SearchPreview::Full,
            cap_mid_handle2,
        );
        assert!(serde_json::to_vec(&res_mid_h2).expect("json").len() <= cap_mid_handle2);
        let out_mid_h2 = extract_text(&res_mid_h2);
        assert!(
            out_mid_h2.contains(&handle1),
            "S08: intact 1st media handle must remain complete:\n{out_mid_h2}"
        );
        assert!(
            !out_mid_h2.contains("zgmv1.beta"),
            "S08: 2nd media record MUST be omitted wholesale, NEVER split mid-handle:\n{out_mid_h2}"
        );
        assert!(
            out_mid_h2.contains("1 media entry omitted to fit serialized response budget"),
            "{out_mid_h2}"
        );

        // Place budget inside handle1 -> BOTH media omitted wholesale, zero half-handles!
        let mut zero_media_ov = zg_app::CompactRenderOverrides::default();
        zero_media_ov.item_max_media.insert((0, 0), 0);
        let mut zero_media_probe = super::search_format::format_search_result_with_overrides(
            &handle_reply,
            super::SearchPreview::Full,
            None,
            Some(&zero_media_ov),
            true,
        );
        super::append_budget_notice(&mut zero_media_probe, 0, 999);
        let cap_mid_handle1 =
            serde_json::to_vec(&CallToolResult::success(vec![ContentBlock::text(
                zero_media_probe,
            )]))
            .expect("json")
            .len()
                + 20;
        let res_mid_h1 = super::search_result_to_tool_result_with_budget(
            &handle_reply,
            super::SearchPreview::Full,
            cap_mid_handle1,
        );
        assert!(serde_json::to_vec(&res_mid_h1).expect("json").len() <= cap_mid_handle1);
        let out_mid_h1 = extract_text(&res_mid_h1);
        assert!(!out_mid_h1.contains("zgmv1.alpha"), "{out_mid_h1}");
        assert!(!out_mid_h1.contains("zgmv1.beta"), "{out_mid_h1}");
        assert!(
            out_mid_h1.contains("2 media entries omitted to fit serialized response budget"),
            "{out_mid_h1}"
        );
        assert!(
            out_mid_h1.contains("Short body text referencing two figures."),
            "{out_mid_h1}"
        );

        // 5. Multi-item reply prioritizes dropping complete trailing result items wholesale.
        let item1 = make_word_item(
            1,
            "first.docx",
            vec![3],
            "First hit concise summary on page three.".to_owned(),
            vec![ContextPageSpan {
                start_byte: 0,
                end_byte: "First hit concise summary on page three.".len(),
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![3],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            }],
            Vec::new(),
            Vec::new(),
        );
        let mut item2 = multi_line_item;
        item2.rank = 2;
        let two_item_reply = wrap_reply(vec![item1, item2]);
        let two_full_len = serde_json::to_vec(&super::search_result_to_tool_result_with_budget(
            &two_item_reply,
            super::SearchPreview::Full,
            usize::MAX,
        ))
        .expect("json")
        .len();
        let cap_one_item = two_full_len - 40;
        let res_one_item = super::search_result_to_tool_result_with_budget(
            &two_item_reply,
            super::SearchPreview::Full,
            cap_one_item,
        );
        assert!(serde_json::to_vec(&res_one_item).expect("json").len() <= cap_one_item);
        let out_one_item = extract_text(&res_one_item);
        assert!(out_one_item.contains("first.docx"), "{out_one_item}");
        assert!(
            out_one_item.contains("First hit concise summary"),
            "{out_one_item}"
        );
        assert!(!out_one_item.contains("report.docx"), "{out_one_item}");
        assert!(
            out_one_item.contains("1 additional result omitted"),
            "S08: trailing result must be omitted wholesale with explicit count:\n{out_one_item}"
        );
    }
}

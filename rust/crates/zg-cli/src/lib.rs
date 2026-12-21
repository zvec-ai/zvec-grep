//! Command-line parsing, validation, request construction, and terminal rendering.

mod authorization;
mod diagnostics;
mod embedding;
mod highlight;
mod install;
mod jsonc;
mod managed_rg;
mod management;
mod messages;
mod path_lookup;
mod paths;
pub mod preview;
mod progress;
mod render;
mod setup;
mod status;
mod stdio;
mod terminal;
mod theme;
pub use diagnostics::{diagnostic_color_for_args, exit_parse_error, format_error_report};
pub use management::{
    drop_cleanup_notice, write_authorization_revoke_result,
    write_authorization_revoke_with_options, write_authorization_status, write_config_result,
    write_index_drop_result, write_index_drop_with_options, write_index_result,
    write_index_with_options,
};
pub use messages::{MessageKind, write_error_message, write_error_report, write_message};
pub use paths::output_path;
pub use progress::IndexProgressDisplay;
pub use render::{rg_path_heading, rg_warnings};
pub use setup::{
    IndexCancellation, ModelSelection, SetupAuthorizationDecision, missing_image_index_error,
    prompt_setup_authorization, prompt_setup_credential,
};
pub use status::{write_info_result, write_info_with_options};
pub use stdio::stdout;
pub use terminal::{stderr_supports_ansi, stdout_supports_ansi};

use std::{
    ffi::{OsStr, OsString},
    io::IsTerminal,
    path::{Path, PathBuf},
    str::FromStr,
};

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use thiserror::Error;
use zg_engine::api::{
    context::{
        ContextOptions,
        options::{
            CollectionKind, ContextRoute, ContextRouteMode, FileCategory, FileFormat, QueryFilter,
            QueryImage, RgGlob, SymbolType,
        },
    },
    files::FilesOptions,
    index::{
        IndexOptions,
        options::{Device, EmbeddingModelSpec, GlobRule, ScanRulesUpdate},
    },
    info::InfoOptions,
    relationships::RelationshipOptions,
};

pub use authorization::{
    AuthorizationDecision, QueryAuthorizationDecision, prompt_index_authorization,
    prompt_query_authorization, use_fts_only,
};

pub use install::{
    InstallError, InstallOutcome, IntegrationLaunch, IntegrationUpgradeEntry,
    IntegrationUpgradeEntryKind, IntegrationUpgradeReport, IntegrationUpgradeSummary,
    execute_install, execute_uninstall, execute_upgrade_installed, resolve_server_listen,
    resolve_server_url, upgrade_installed, write_integration_upgrade_entry,
    write_integration_upgrade_summary,
};
pub use managed_rg::{
    ManagedRgArgumentError, ParsedRgArgs, files_options, parse_managed_rg_args, parse_rg_args,
};
pub use path_lookup::{write_path_lookup_result, write_path_lookup_with_terminals};
pub use render::{
    HelpTopicError, help_text, print_help, write_context_result, write_context_status,
    write_context_status_with_options, write_context_with_options, write_file_paths,
    write_index_incompatible_error, write_relationships, write_warning,
};

#[derive(Debug, Parser)]
#[command(
    name = "zg",
    about = "Agent-friendly workspace search",
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<CommandLine>,
}

#[derive(Debug, Subcommand)]
pub enum CommandLine {
    /// Search indexed context or run managed ripgrep.
    Query(QueryArgs),
    /// Show persisted incoming call sites for a symbol.
    Callers(RelationshipArgs),
    /// Show persisted outgoing call sites for a symbol.
    Callees(RelationshipArgs),
    /// Build, rebuild, or drop the workspace index.
    Index(IndexArgs),
    /// Show workspace and index status.
    Status(StatusArgs),
    /// Manage the resident MCP daemon.
    Server(ServerArgs),
    /// Configure provider credentials, model defaults, and full-text analysis.
    Config(ConfigArgs),
    /// Manage workspace Remote Embedding authorization.
    Auth(AuthArgs),
    /// Install agent integrations.
    Install(InstallArgs),
    /// Activate a verified standalone bundle (used by the installation scripts).
    #[command(hide = true)]
    Standalone(StandaloneArgs),
    /// Remove agent integrations.
    Uninstall(UninstallArgs),
    /// Show help for a command or topic.
    Help(HelpArgs),
    /// Print the installed version.
    Version,
}

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub action: AuthAction,
    #[arg(global = true)]
    pub root: Option<PathBuf>,
    #[arg(long, global = true)]
    pub embedding: Option<String>,
    #[arg(long, global = true)]
    pub endpoint: Option<String>,
    #[arg(long, global = true, value_enum)]
    pub color: Option<ColorMode>,
}

#[derive(Debug, Subcommand)]
pub enum AuthAction {
    Grant {
        #[arg(long, value_parser = ["embedding"], required = true)]
        capability: String,
        #[arg(long, value_parser = ["workspace"], required = true)]
        scope: String,
    },
    Status,
    Revoke,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    /// Configure full-text analysis defaults for new workspace indexes.
    Fts {
        #[command(subcommand)]
        action: FtsAction,
    },
    Provider {
        #[command(subcommand)]
        action: ProviderAction,
    },
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProviderAction {
    Set {
        reference: String,
        #[arg(long)]
        api_key: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelAction {
    Set {
        reference: String,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long, value_enum, ignore_case = true)]
        device: Option<DeviceArg>,
        #[arg(long = "default")]
        default_model: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum FtsAction {
    Set(FtsArgs),
    /// List effective language presets and their sources.
    Langs,
}

#[derive(Debug, Default, Args)]
pub struct FtsArgs {
    /// Expand a built-in or user-defined FTS language preset before explicit overrides.
    #[arg(long = "fts-lang", value_name = "NAME")]
    pub lang: Option<String>,
    #[arg(long = "fts-tokenizer", value_name = "NAME")]
    pub tokenizer: Option<String>,
    /// Ordered comma-separated filters; an empty string clears the base list.
    #[arg(long = "fts-filter", value_name = "FILTERS")]
    pub filters: Option<String>,
    /// JSON object replacing all extra analysis parameters; {} clears them.
    /// Jieba dictionary paths must be absolute.
    #[arg(long = "fts-extra-params", value_name = "JSON", value_parser = parse_fts_extra_params)]
    pub extra_params: Option<serde_json::Map<String, serde_json::Value>>,
}

impl FtsArgs {
    fn is_empty(&self) -> bool {
        self.lang.is_none()
            && self.tokenizer.is_none()
            && self.filters.is_none()
            && self.extra_params.is_none()
    }

    /// Resolves presets on the CLI host before selecting an indexing transport.
    /// # Errors
    /// Returns preset loading or analysis validation errors.
    pub fn into_update(
        self,
    ) -> Result<Option<zg_engine::api::index::FtsConfigUpdate>, zg_engine::EngineError> {
        zg_engine::config::fts_languages::resolve(
            self.lang.as_deref(),
            self.tokenizer,
            self.filters.map(|filters| {
                if filters.is_empty() {
                    Vec::new()
                } else {
                    filters
                        .split(',')
                        .map(|value| value.trim().to_owned())
                        .collect()
                }
            }),
            self.extra_params,
        )
    }
}

fn parse_fts_extra_params(
    value: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("--fts-extra-params must be a JSON object: {error}"))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum McpInstallTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Clone, Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // CLI switches are constrained by clap conflicts and dependencies.
pub struct InstallArgs {
    #[arg(long, conflicts_with_all = ["targets", "positional_targets", "yes", "force", "transport", "mcp_toolset", "mcp_tool_timeout_seconds", "mcp_token_env"])]
    pub upgrade_installed: bool,
    #[arg(long, requires = "upgrade_installed")]
    pub dry_run: bool,
    #[arg(long, requires = "upgrade_installed")]
    pub launcher: Option<PathBuf>,
    #[arg(long = "target", value_name = "AGENT", action = clap::ArgAction::Append)]
    pub targets: Vec<String>,
    #[arg(long = "mcp-transport", value_enum)]
    pub transport: Option<McpInstallTransport>,
    #[arg(long = "mcp-toolset", value_enum)]
    pub mcp_toolset: Option<McpToolset>,
    #[arg(
        long = "mcp-tool-timeout",
        value_name = "SECONDS",
        default_value_t = 600,
        value_parser = parse_positive_u64
    )]
    pub mcp_tool_timeout_seconds: u64,
    #[arg(long = "mcp-token-env", value_name = "NAME", value_parser = parse_environment_variable)]
    pub mcp_token_env: Option<String>,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub force: bool,
    #[arg(value_name = "AGENT")]
    pub positional_targets: Vec<String>,
}

#[derive(Clone, Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // Independent installer options map directly to CLI switches.
pub struct StandaloneArgs {
    #[arg(long)]
    pub install_dir: PathBuf,
    #[arg(long)]
    pub launcher: Option<PathBuf>,
    #[arg(long, conflicts_with = "remove")]
    pub activate: Option<String>,
    #[arg(long, value_parser = ["auto", "cpu", "cuda"], default_value = "auto")]
    pub accelerator: String,
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long)]
    pub token_file: Option<PathBuf>,
    #[arg(long)]
    pub skip_agent_upgrade: bool,
    #[arg(long)]
    pub no_modify_path: bool,
    #[arg(long)]
    pub path_managed: bool,
    #[arg(long, default_value = "zvec-ai/zvec-grep")]
    pub repository: String,
    #[arg(long)]
    pub remove: bool,
}

#[derive(Clone, Debug, Args)]
pub struct UninstallArgs {
    #[arg(long = "target", value_name = "AGENT", action = clap::ArgAction::Append)]
    pub targets: Vec<String>,
    #[arg(long)]
    pub yes: bool,
    #[arg(value_name = "AGENT")]
    pub positional_targets: Vec<String>,
}

#[derive(Debug, Args)]
pub struct HelpArgs {
    pub topic: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ClientMode {
    Direct,
    Server,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum McpToolset {
    #[default]
    Agent,
    Full,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ColorMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum PreviewMode {
    None,
    #[default]
    Short,
    Full,
    Detail,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum RefreshMode {
    Background,
    Wait,
    #[default]
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum DeviceArg {
    Auto,
    Cpu,
    Metal,
    Vulkan,
    Cuda,
}

impl From<DeviceArg> for Device {
    fn from(value: DeviceArg) -> Self {
        match value {
            DeviceArg::Auto => Self::Auto,
            DeviceArg::Cpu => Self::Cpu,
            DeviceArg::Metal => Self::Metal,
            DeviceArg::Vulkan => Self::Vulkan,
            DeviceArg::Cuda => Self::Cuda,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum SymbolTypeArg {
    Alias,
    Class,
    Enum,
    Function,
    Interface,
    Module,
    Value,
}

impl From<SymbolTypeArg> for SymbolType {
    fn from(value: SymbolTypeArg) -> Self {
        match value {
            SymbolTypeArg::Alias => Self::Alias,
            SymbolTypeArg::Class => Self::Class,
            SymbolTypeArg::Enum => Self::Enum,
            SymbolTypeArg::Function => Self::Function,
            SymbolTypeArg::Interface => Self::Interface,
            SymbolTypeArg::Module => Self::Module,
            SymbolTypeArg::Value => Self::Value,
        }
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct ScanArgs {
    #[arg(short = 'g', long = "glob", value_name = "GLOB")]
    pub globs: Vec<String>,
    #[arg(long = "iglob", value_name = "GLOB")]
    pub insensitive_globs: Vec<String>,
    #[arg(skip)]
    pub glob_rules: Vec<GlobRule>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub hidden: Option<bool>,
    #[arg(long = "no-ignore", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub no_ignore: Option<bool>,
    #[arg(long = "nested-git", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub nested_git: Option<bool>,
    #[arg(long = "ignore-file", value_name = "PATH")]
    pub ignore_files: Vec<PathBuf>,
    #[arg(long = "max-depth", value_parser = parse_non_negative_usize)]
    pub max_depth: Option<usize>,
    #[arg(long = "max-filesize", value_parser = parse_byte_size)]
    pub max_file_size_bytes: Option<u64>,
    #[arg(short = 'L', long = "follow", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub follow_symlinks: Option<bool>,
}

impl ScanArgs {
    fn update(&self) -> ScanRulesUpdate {
        ScanRulesUpdate {
            globs: (!self.glob_rules.is_empty()).then(|| self.glob_rules.clone()),
            include_hidden: self.hidden,
            use_default_ignores: self.no_ignore.map(|value| !value),
            nested_git: self.nested_git,
            ignore_files: (!self.ignore_files.is_empty()).then(|| self.ignore_files.clone()),
            max_depth: self.max_depth.map(Some),
            max_file_size_bytes: self.max_file_size_bytes.map(Some),
            follow_symlinks: self.follow_symlinks,
            ..ScanRulesUpdate::default()
        }
    }

    fn has_scan_options(&self) -> bool {
        self.hidden.is_some()
            || self.no_ignore.is_some()
            || self.nested_git.is_some()
            || self.follow_symlinks.is_some()
            || !self.ignore_files.is_empty()
            || self.max_depth.is_some()
            || self.max_file_size_bytes.is_some()
    }

    fn is_empty(&self) -> bool {
        self.globs.is_empty() && self.insensitive_globs.is_empty() && !self.has_scan_options()
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct QueryFileArgs {
    #[command(flatten)]
    pub scan: ScanArgs,
    /// Include formats inferred from file names; rg mode uses its native type definitions.
    #[arg(short = 't', long = "type", value_name = "FORMAT")]
    pub file_types: Vec<String>,
    /// Exclude formats inferred from file names; rg mode uses its native type definitions.
    #[arg(short = 'T', long = "type-not", value_name = "FORMAT")]
    pub excluded_file_types: Vec<String>,
    /// Search a content collection enabled in the workspace. Repeat to select several.
    #[arg(long = "kind", value_name = "KIND", value_parser = parse_kind)]
    pub kinds: Vec<CollectionKind>,
    /// Include categories inferred from indexed file names.
    #[arg(long = "category", value_name = "CATEGORY")]
    pub categories: Vec<String>,
    /// Exclude categories inferred from indexed file names.
    #[arg(long = "category-not", value_name = "CATEGORY")]
    pub excluded_categories: Vec<String>,
}

impl QueryFileArgs {
    fn apply_context(&self, request: &mut ContextOptions) -> Result<(), CliError> {
        let scan = &self.scan;
        if scan.nested_git.is_some() {
            return Err(CliError::NestedGitRequiresIndex);
        }
        if request.rg {
            if !self.kinds.is_empty()
                || !self.categories.is_empty()
                || !self.excluded_categories.is_empty()
            {
                return Err(CliError::RgWithIndexedOptions);
            }
            // Keep the CLI's mixed -g/--iglob order before native parser rules.
            let mut rules = scan
                .glob_rules
                .iter()
                .map(|rule| RgGlob {
                    pattern: rule.pattern.clone(),
                    case_insensitive: rule.case_insensitive,
                })
                .collect::<Vec<_>>();
            rules.append(&mut request.rg_options.glob_rules);
            request.rg_options.glob_rules = rules;
            request.file_types.extend(self.file_types.iter().cloned());
            request
                .excluded_file_types
                .extend(self.excluded_file_types.iter().cloned());
            if let Some(value) = scan.hidden {
                request.hidden = value;
            }
            if let Some(value) = scan.no_ignore {
                request.no_ignore = value;
            }
            if let Some(value) = scan.follow_symlinks {
                request.follow = value;
            }
            request
                .ignore_files
                .extend(scan.ignore_files.iter().cloned());
            request.max_depth = scan.max_depth.or(request.max_depth);
            request.max_file_size_bytes = scan.max_file_size_bytes.or(request.max_file_size_bytes);
        } else {
            if scan.has_scan_options() {
                return Err(CliError::IndexedScanOptions);
            }
            request.target_kinds.clone_from(&self.kinds);
            request.filter.globs.clone_from(&scan.glob_rules);
            request.filter.included_formats = parse_formats(&self.file_types)?;
            request.filter.excluded_formats = parse_formats(&self.excluded_file_types)?;
            request.filter.categories = parse_categories(&self.categories)?;
            request.filter.excluded_categories = parse_categories(&self.excluded_categories)?;
        }
        Ok(())
    }
}

fn parse_formats(values: &[String]) -> Result<Vec<FileFormat>, CliError> {
    values
        .iter()
        .map(|value| {
            FileFormat::parse(value).ok_or_else(|| CliError::InvalidFileFormat(value.clone()))
        })
        .collect()
}

fn parse_categories(values: &[String]) -> Result<Vec<FileCategory>, CliError> {
    values
        .iter()
        .map(|value| {
            FileCategory::parse(value).ok_or_else(|| CliError::InvalidFileCategory(value.clone()))
        })
        .collect()
}

fn ordered_glob_rules(matches: &clap::ArgMatches) -> Vec<GlobRule> {
    let mut rules = Vec::new();
    for (name, case_insensitive) in [("globs", false), ("insensitive_globs", true)] {
        if let (Some(indices), Some(patterns)) =
            (matches.indices_of(name), matches.get_many::<String>(name))
        {
            rules.extend(indices.zip(patterns).map(|(index, pattern)| {
                (
                    index,
                    GlobRule {
                        pattern: pattern.clone(),
                        case_insensitive,
                    },
                )
            }));
        }
    }
    rules.sort_by_key(|(index, _)| *index);
    rules.into_iter().map(|(_, rule)| rule).collect()
}

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct QueryArgs {
    #[arg(long)]
    pub mode: Option<ClientMode>,
    #[arg(long = "force-direct")]
    pub force_direct: bool,
    #[arg(long)]
    pub rg: bool,
    #[arg(long = "rev", value_name = "REV", requires = "rg", value_parser = parse_revision)]
    pub revision: Option<String>,
    #[arg(long)]
    pub debug: bool,
    #[arg(long)]
    pub trace: bool,
    #[arg(long, value_enum)]
    pub preview: Option<PreviewMode>,
    #[arg(long, value_enum)]
    pub color: Option<ColorMode>,
    #[arg(long, value_parser = parse_positive_usize)]
    pub limit: Option<usize>,
    /// Use a PNG, JPEG or static WebP file as the vector query.
    #[arg(long, value_name = "PATH")]
    pub input: Option<PathBuf>,
    #[arg(long = "hybrid", value_name = "QUERY")]
    pub hybrid_queries: Vec<String>,
    #[arg(long, value_name = "QUERY")]
    pub fts: Vec<String>,
    #[arg(long, value_name = "QUERY")]
    pub vector: Vec<String>,
    #[arg(long)]
    pub fuse: bool,
    #[arg(long, value_enum)]
    pub refresh: Option<RefreshMode>,
    /// Report workspace freshness from a direct scan or the connected daemon's watcher.
    #[arg(long)]
    pub check_workspace: bool,
    #[arg(long = "prefer-symbol")]
    pub prefer_symbol: bool,
    #[arg(long = "symbol-type", value_enum)]
    pub symbol_types: Vec<SymbolTypeArg>,
    #[arg(long = "modified-after", value_parser = parse_modified_time)]
    pub modified_after: Option<u64>,
    #[arg(long = "modified-before", value_parser = parse_modified_time)]
    pub modified_before: Option<u64>,
    #[arg(long, env = "ZVEC_GREP_HOME")]
    pub home: Option<PathBuf>,
    #[arg(long = "api-key")]
    pub api_key: Option<String>,
    #[arg(long = "model-cache")]
    pub model_cache: Option<PathBuf>,
    #[arg(long, value_enum, ignore_case = true)]
    pub device: Option<DeviceArg>,
    #[arg(long = "allow-remote")]
    pub allow_remote: bool,
    #[command(flatten)]
    pub files: QueryFileArgs,
    #[arg(value_name = "QUERY", allow_hyphen_values = true)]
    pub values: Vec<String>,
    #[arg(skip)]
    pub literal_value_count: usize,
}

impl QueryArgs {
    fn parse_rg_query(&mut self) -> Result<ParsedRgArgs, CliError> {
        if self.literal_value_count > 0 {
            self.values
                .insert(self.values.len() - self.literal_value_count, "--".into());
        }
        let parsed = managed_rg::parse_rg_args(&self.values, true)?;
        if parsed.files && self.revision.is_some() {
            return Err(CliError::FilesWithRevision);
        }
        Ok(parsed)
    }

    fn positional_query_parts(&self) -> impl Iterator<Item = &str> {
        self.values
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    fn output_options(&self) -> OutputOptions {
        OutputOptions {
            debug: self.debug,
            trace: self.trace,
            preview: self.preview.unwrap_or_default(),
            color: self.color.unwrap_or_default(),
            workspace_status: if self.check_workspace {
                WorkspaceStatus::Check
            } else {
                WorkspaceStatus::Hidden
            },
        }
    }
}

#[derive(Debug, Args)]
pub struct RelationshipArgs {
    /// Exact or scope-qualified symbol name, such as `Class::method`.
    pub symbol: String,
    /// Workspace root; defaults to the current directory.
    pub root: Option<PathBuf>,
    #[arg(short = 'g', long = "glob", value_name = "GLOB")]
    pub globs: Vec<String>,
    #[arg(long = "iglob", value_name = "GLOB")]
    pub insensitive_globs: Vec<String>,
    #[arg(skip)]
    pub glob_rules: Vec<GlobRule>,
    #[arg(long)]
    pub limit: Option<usize>,
    #[arg(long, value_enum)]
    pub color: Option<ColorMode>,
    #[arg(long, env = "ZVEC_GREP_MODE", default_value = "auto")]
    pub mode: ClientMode,
    #[arg(long, env = "ZVEC_GREP_HOME")]
    pub home: Option<PathBuf>,
}

pub use zg_engine::api::relationships::Direction;

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct IndexArgs {
    #[command(flatten)]
    pub fts: FtsArgs,
    /// Keep the requested filters unchanged even in code-dominant workspaces.
    #[arg(long)]
    pub no_auto_code_filter: bool,
    /// Persist graph indexing; changing an existing index requires --rebuild.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub graph: Option<bool>,
    pub root: Option<PathBuf>,
    /// Save the full workspace storage directory; later commands only need root.
    #[arg(long, value_name = "DIR")]
    pub index_dir: Option<PathBuf>,
    #[arg(long)]
    pub mode: Option<ClientMode>,
    #[arg(long)]
    pub rebuild: bool,
    #[arg(long)]
    pub drop: bool,
    #[arg(long = "reset-paths")]
    pub reset_paths: bool,
    #[arg(long)]
    pub debug: bool,
    #[arg(long, value_enum)]
    pub color: Option<ColorMode>,
    #[arg(long, env = "ZVEC_GREP_HOME")]
    pub home: Option<PathBuf>,
    /// Default model or per-collection override. Repeat once per setting.
    #[arg(long, value_name = "MODEL|text=MODEL|image=MODEL")]
    pub embedding: Vec<String>,
    #[arg(long = "model-cache")]
    pub model_cache: Option<PathBuf>,
    #[arg(long, value_enum, ignore_case = true)]
    pub device: Option<DeviceArg>,
    #[arg(long = "api-key")]
    pub api_key: Option<String>,
    #[arg(long)]
    pub endpoint: Option<String>,
    #[arg(long = "embedding-concurrency", value_parser = parse_positive_usize)]
    pub embedding_concurrency: Option<usize>,
    #[arg(long = "allow-remote")]
    pub allow_remote: bool,
    #[command(flatten)]
    pub files: ScanArgs,
    /// Include formats inferred from file names, using the same catalog as indexed queries.
    #[arg(short = 't', long = "type", value_name = "FORMAT")]
    pub file_types: Vec<String>,
    /// Exclude formats inferred from file names, taking precedence over included formats.
    #[arg(short = 'T', long = "type-not", value_name = "FORMAT")]
    pub excluded_file_types: Vec<String>,
}

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct StatusArgs {
    pub root: Option<PathBuf>,
    #[arg(long)]
    pub mode: Option<ClientMode>,
    #[arg(long = "check-ready")]
    pub check_ready: bool,
    #[arg(long)]
    pub debug: bool,
    #[arg(long, value_enum)]
    pub color: Option<ColorMode>,
    #[arg(long, env = "ZVEC_GREP_HOME")]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ServerArgs {
    #[arg(long)]
    pub stdio: bool,
    #[arg(long, value_name = "ADDRESS")]
    pub listen: Option<String>,
    #[arg(long, env = "ZVEC_GREP_HOME")]
    pub home: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub mcp_toolset: Option<McpToolset>,
    #[arg(long = "token-file", env = "ZVEC_GREP_SERVER_TOKEN_FILE")]
    pub token_file: Option<PathBuf>,
    #[command(subcommand)]
    pub action: Option<ServerAction>,
}

#[derive(Debug, Subcommand)]
pub enum ServerAction {
    On(ServerStartArgs),
    Off(ServerStopArgs),
    Status(ServerStatusArgs),
    #[command(hide = true)]
    Run(ServerStartArgs),
}

#[derive(Clone, Debug, Args)]
pub struct ServerStartArgs {
    #[arg(long)]
    pub listen: Option<String>,
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long, env = "ZVEC_GREP_MCP_TOOLSET", value_enum)]
    pub mcp_toolset: Option<McpToolset>,
    #[arg(long = "token-file")]
    pub token_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct ServerStopArgs {
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long = "token-file")]
    pub token_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct ServerStatusArgs {
    #[arg(long)]
    pub home: Option<PathBuf>,
    #[arg(long = "check-ready")]
    pub check_ready: bool,
}

#[derive(Debug)]
pub enum CliPlan {
    Files {
        request: Box<FilesOptions>,
        null: bool,
    },
    Relationships {
        direction: Direction,
        color: ColorMode,
        mode: ClientMode,
        home: Option<PathBuf>,
        request: RelationshipOptions,
    },
    Query {
        mode: ClientMode,
        home: Option<PathBuf>,
        request: Box<ContextOptions>,
        path_lookup: bool,
        /// A missing index may lead to interactive model selection and a build.
        prompt_for_missing_index: bool,
        output: OutputOptions,
    },
    Index {
        mode: ClientMode,
        home: Option<PathBuf>,
        operation: IndexOperation,
        output: OutputOptions,
    },
    Status {
        mode: ClientMode,
        home: Option<PathBuf>,
        request: InfoOptions,
        check_ready: bool,
        output: OutputOptions,
    },
    Auth(AuthArgs),
    Config(ConfigArgs),
    Server(ServerPlan),
    Install(InstallArgs),
    Standalone(StandaloneArgs),
    Uninstall(UninstallArgs),
    Help(Option<String>),
    Version,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OutputOptions {
    pub debug: bool,
    pub trace: bool,
    pub preview: PreviewMode,
    pub color: ColorMode,
    pub workspace_status: WorkspaceStatus,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WorkspaceStatus {
    /// Show the existing diagnostics and hit labels for shared renderers.
    #[default]
    Automatic,
    /// Omit workspace freshness diagnostics and indexed hit status from CLI queries.
    Hidden,
    /// Report the workspace status even when the index is fresh.
    Check,
}

#[derive(Debug)]
pub enum IndexOperation {
    Build(Box<IndexOptions>),
    Drop(InfoOptions),
}

#[derive(Debug)]
pub enum ServerPlan {
    Stdio(ServerStartArgs),
    On(ServerStartArgs),
    Off(ServerStopArgs),
    Status(ServerStatusArgs),
    Run(ServerStartArgs),
}

#[derive(Debug, Error)]
pub enum CliError {
    #[error("--rev cannot be combined with --rg --files")]
    FilesWithRevision,
    #[error(
        "--limit cannot be combined with --rg --files; use glob or type filters to narrow the file list"
    )]
    FilesWithLimit,
    #[error(
        "zg requires text, --input, or --hybrid/--fts/--vector routes; use zg --help search for examples"
    )]
    MissingQuery,
    #[error(
        "--input cannot be combined with text queries, --rg, --hybrid, --fts, --vector, --fuse, or --prefer-symbol"
    )]
    InputWithQuery,
    #[error("--rg cannot be combined with --hybrid, --fts, --vector, or --fuse")]
    RgWithIndexedRoutes,
    #[error("--rg cannot use --kind, category, preview, trace, refresh, or symbol options")]
    RgWithIndexedOptions,
    #[error("--check-workspace applies only to indexed queries and cannot be combined with --rg")]
    WorkspaceCheckWithRg,
    #[error(
        "filesystem scanning options apply to --index or --rg; use --index to change saved scanning settings"
    )]
    IndexedScanOptions,
    #[error("--nested-git can only be used with zg --index")]
    NestedGitRequiresIndex,
    #[error("unknown indexed file format: {0}")]
    InvalidFileFormat(String),
    #[error("unknown indexed file category: {0}")]
    InvalidFileCategory(String),
    #[error("invalid --embedding assignment: {0}")]
    InvalidEmbedding(String),
    #[error("--force-direct requires --mode direct")]
    ForceDirectMode,
    #[error("--json is not supported; use --preview none, short, full, or detail for text output")]
    RemovedJson,
    #[error("--human has been removed; use --preview detail for detailed output")]
    RemovedHuman,
    #[error("--compact has been removed; use --preview none, short, or full")]
    RemovedCompact,
    #[error("unknown option: {0}")]
    UnknownQueryOption(String),
    #[error("--modified-after must not be later than --modified-before")]
    InvalidModifiedRange,
    #[error("zg --index --drop cannot be combined with indexing options")]
    DropWithIndexOptions,
    #[error("use `zg --server --stdio` or choose one of: on, off, status, run")]
    MissingServerAction,
    #[error("--stdio cannot be combined with a server action")]
    StdioWithServerAction,
    #[error("ZVEC_GREP_MCP_TOOLSET must be agent or full")]
    InvalidToolsetEnvironment,
    #[error("ZVEC_GREP_MODE must be direct, server, or auto")]
    InvalidModeEnvironment,
    #[error("--mcp-token-env requires --mcp-transport http")]
    InstallTokenRequiresHttp,
    #[error(transparent)]
    ManagedRg(#[from] ManagedRgArgumentError),
    #[error(transparent)]
    Config(#[from] zg_engine::EngineError),
}

impl Cli {
    /// Presentation options are available before plan validation, including on errors.
    #[must_use]
    pub fn output_options(&self) -> OutputOptions {
        let (debug, color) = match self.command.as_ref() {
            Some(CommandLine::Query(args)) => (args.debug, args.color),
            Some(CommandLine::Index(args)) => (args.debug, args.color),
            Some(CommandLine::Status(args)) => (args.debug, args.color),
            Some(CommandLine::Auth(args)) => (false, args.color),
            Some(CommandLine::Callers(args) | CommandLine::Callees(args)) => (false, args.color),
            _ => (false, None),
        };
        OutputOptions {
            debug,
            color: color.unwrap_or_default(),
            ..Default::default()
        }
    }
    /// Parses process arguments after normalizing the TS CLI's option-anywhere
    /// query syntax for clap.
    #[must_use]
    pub fn parse() -> Self {
        let arguments = std::env::args_os().collect::<Vec<_>>();
        let color = diagnostic_color_for_args(&arguments[1..]);
        match Self::try_parse_from(arguments) {
            Ok(cli) => cli,
            Err(error) => exit_parse_error(&error, color),
        }
    }

    /// Parses an explicit argument iterator with TS-compatible query ordering.
    ///
    /// # Errors
    ///
    /// Returns clap's structured parse error for invalid command syntax.
    pub fn try_parse_from<I, T>(arguments: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
        let arguments = normalize_command(arguments)?;
        let (arguments, literal_value_count) = normalize_query_argument_order(arguments);
        let command = arguments
            .get(1)
            .and_then(|value| value.to_str())
            .unwrap_or("help")
            .to_owned();
        let matches = Self::command()
            .bin_name("zg")
            .try_get_matches_from(arguments)
            .map_err(|mut error| {
                use clap::error::{ContextKind, ContextValue};
                if let Some(ContextValue::StyledStr(usage)) = error.get(ContextKind::Usage) {
                    let public_name = if command == "query" {
                        "zg".to_owned()
                    } else {
                        format!("zg --{command}")
                    };
                    let usage =
                        usage
                            .to_string()
                            .replacen(&format!("zg {command}"), &public_name, 1);
                    error.insert(ContextKind::Usage, ContextValue::StyledStr(usage.into()));
                }
                error
            })?;
        let mut cli = Self::from_arg_matches(&matches)?;
        match (&mut cli.command, matches.subcommand()) {
            (Some(CommandLine::Index(args)), Some((_, submatches))) => {
                args.files.glob_rules = ordered_glob_rules(submatches);
            }
            (Some(CommandLine::Query(args)), Some((_, submatches))) => {
                args.files.scan.glob_rules = ordered_glob_rules(submatches);
                args.literal_value_count = literal_value_count;
            }
            (
                Some(CommandLine::Callers(args) | CommandLine::Callees(args)),
                Some((_, submatches)),
            ) => {
                args.glob_rules = ordered_glob_rules(submatches);
            }
            _ => {}
        }
        Ok(cli)
    }

    /// Warns when multiple positional arguments include a phrase that may have
    /// been intended as a separate query. Shell quote characters are unavailable.
    #[must_use]
    pub fn positional_query_warning(&self) -> Option<String> {
        let Some(CommandLine::Query(args)) = &self.command else {
            return None;
        };
        if args.rg {
            return None;
        }
        let parts = args.positional_query_parts().collect::<Vec<_>>();
        if parts.len() < 2 || !parts.iter().any(|part| part.contains(char::is_whitespace)) {
            return None;
        }
        Some(format!(
            "Warning: positional query arguments are merged into one query: {:?}. For separate queries, use repeated --hybrid flags, e.g. zg --hybrid \"connection pool\" --hybrid \"socket timeout\".",
            parts.join(" ")
        ))
    }

    /// Converts terminal arguments into a transport-independent execution plan.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when options are incompatible.
    pub fn into_plan(self, current_dir: PathBuf) -> Result<CliPlan, CliError> {
        let Some(command) = self.command else {
            return Ok(CliPlan::Help(None));
        };
        match command {
            CommandLine::Callers(args) => relationship_plan(args, &current_dir, Direction::In),
            CommandLine::Callees(args) => relationship_plan(args, &current_dir, Direction::Out),
            CommandLine::Query(args) => query_plan(args, current_dir),
            CommandLine::Index(args) => index_plan(args, &current_dir),
            CommandLine::Status(args) => Ok(CliPlan::Status {
                mode: resolve_client_mode(args.mode)?,
                home: args.home,
                request: InfoOptions {
                    root: Some(resolve_from(&current_dir, args.root.as_deref())),
                    include_status: true,
                    include_counts: args.debug,
                },
                check_ready: args.check_ready,
                output: OutputOptions {
                    debug: args.debug,
                    color: args.color.unwrap_or_default(),
                    ..OutputOptions::default()
                },
            }),
            CommandLine::Server(args) => server_plan(args).map(CliPlan::Server),
            CommandLine::Help(args) => Ok(CliPlan::Help(args.topic)),
            CommandLine::Version => Ok(CliPlan::Version),
            CommandLine::Config(args) => Ok(CliPlan::Config(args)),
            CommandLine::Auth(mut args) => {
                args.root = Some(resolve_from(&current_dir, args.root.as_deref()));
                Ok(CliPlan::Auth(args))
            }
            CommandLine::Install(args) => {
                if args.mcp_token_env.is_some() && args.transport != Some(McpInstallTransport::Http)
                {
                    return Err(CliError::InstallTokenRequiresHttp);
                }
                Ok(CliPlan::Install(args))
            }
            CommandLine::Uninstall(args) => Ok(CliPlan::Uninstall(args)),
            CommandLine::Standalone(args) => Ok(CliPlan::Standalone(args)),
        }
    }
}

fn action_for_flag(value: &OsStr) -> Option<&'static str> {
    match value.to_str()? {
        "--index" => Some("index"),
        "--callers" => Some("callers"),
        "--callees" => Some("callees"),
        "--status" => Some("status"),
        "--install" => Some("install"),
        "--standalone" => Some("standalone"),
        "--uninstall" => Some("uninstall"),
        "--config" => Some("config"),
        "--auth" => Some("auth"),
        "--server" => Some("server"),
        _ => None,
    }
}

#[must_use]
pub fn compatibility_warning_for_args(arguments: &[OsString]) -> Option<String> {
    let first = arguments.first()?.to_str()?;
    let purpose = match first {
        "query" | "search" => None,
        "index" => Some("To build the index"),
        "status" => Some("To show workspace and index status"),
        "install" => Some("To install agent integrations"),
        "uninstall" => Some("To remove agent integrations"),
        "config" => Some("To manage configuration"),
        "auth" => Some("To manage workspace authorization"),
        "server" => Some("To manage the server"),
        "help" => Some("To display help"),
        "version" => Some("To display the CLI version"),
        _ => return None,
    };
    let parsed =
        Cli::try_parse_from(std::iter::once(OsString::from("zg")).chain(arguments.iter().cloned()));
    if let Ok(cli) = &parsed
        && !matches!(&cli.command, Some(CommandLine::Query(_)))
    {
        return None;
    }
    let parts = parsed
        .ok()
        .and_then(|cli| {
            let Some(CommandLine::Query(args)) = cli.command else {
                return None;
            };
            validate_query(&args, resolve_query_mode(&args).ok()?).ok()?;
            // Managed-rg positional arguments include paths, not additional search words.
            (!args.rg).then(|| {
                args.positional_query_parts()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
        })
        .unwrap_or_else(|| vec![first.to_owned()]);
    let text = parts.join(" ");
    let remaining = parts[1..].join(" ");
    let full = if purpose.is_none() && !remaining.is_empty() {
        "full "
    } else {
        ""
    };
    let warning =
        format!("Warning: `{first}` is not a subcommand; the {full}search text is {text:?}.");
    Some(if let Some(purpose) = purpose {
        format!("{warning}\n         {purpose}, use `zg --{first}`.")
    } else if !remaining.is_empty() {
        format!("{warning}\n         To search for {remaining:?} only, use `zg -- {remaining}`.")
    } else {
        warning
    })
}

fn index_concurrency_flag(text: &str) -> bool {
    text == "--embedding-concurrency" || text.starts_with("--embedding-concurrency=")
}

fn validate_index_concurrency_scope(
    requested: bool,
    action: Option<(usize, &str)>,
) -> Result<(), clap::Error> {
    if requested && !matches!(action, Some((_, "index"))) {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            "--embedding-concurrency can only be used with zg --index",
        ));
    }
    Ok(())
}

fn management_option_with_value(text: &str) -> bool {
    matches!(
        text,
        "--embedding"
            | "--index-dir"
            | "--fts-lang"
            | "--fts-tokenizer"
            | "--fts-filter"
            | "--fts-extra-params"
            | "--endpoint"
            | "--embedding-concurrency"
            | "--listen"
            | "--token-file"
            | "--mcp-toolset"
            | "--target"
            | "--mcp-transport"
            | "--mcp-tool-timeout"
            | "--mcp-token-env"
            | "--capability"
            | "--scope"
            | "--launcher"
            | "--install-dir"
            | "--accelerator"
            | "--repository"
    )
}

fn normalize_command(mut arguments: Vec<OsString>) -> Result<Vec<OsString>, clap::Error> {
    let Some(first) = arguments.get(1).cloned() else {
        return Ok(arguments);
    };
    match first.to_str() {
        Some("-h" | "--help") => {
            if arguments.len() > 3 {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::TooManyValues,
                    format!("{} accepts at most one topic", first.to_string_lossy()),
                ));
            }
            arguments[1] = "help".into();
            return Ok(arguments);
        }
        Some(value) if value.starts_with("--help=") => {
            let topic = &value[7..];
            if arguments.len() > 2 || topic.is_empty() {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::InvalidValue,
                    "--help=<topic> requires one non-empty topic and no extra arguments",
                ));
            }
            arguments[1] = "help".into();
            arguments.push(topic.into());
            return Ok(arguments);
        }
        Some("-v" | "--version") => {
            if arguments.len() != 2 {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::TooManyValues,
                    format!("{} does not accept arguments", first.to_string_lossy()),
                ));
            }
            arguments[1] = "version".into();
            return Ok(arguments);
        }
        _ => {}
    }
    let mut action = None;
    let mut help_requested = false;
    let mut positional_indices = Vec::new();
    let mut index_concurrency_requested = false;
    let mut index = 1;
    while let Some(argument) = arguments.get(index) {
        if argument == OsStr::new("--") {
            positional_indices.extend(index + 1..arguments.len());
            break;
        }
        if let Some(command) = action_for_flag(argument)
            && action.replace((index, command)).is_some()
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "Only one management action can be used at a time",
            ));
        }
        help_requested |= matches!(argument.to_str(), Some("-h" | "--help"));
        let text = argument.to_string_lossy();
        if text == "--no-color" || text.starts_with("--no-color=") {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::UnknownArgument,
                "--no-color is no longer supported; use --color never instead",
            ));
        }
        index_concurrency_requested |= index_concurrency_flag(&text);
        if !text.starts_with('-') || text == "-" {
            positional_indices.push(index);
        }
        index += if query_option_with_value(&text)
            || managed_rg::takes_separate_value(&text)
            || management_option_with_value(&text)
        {
            2
        } else {
            1
        };
    }
    validate_index_concurrency_scope(index_concurrency_requested, action)?;
    if help_requested {
        let topic = if let Some((_, command)) = action {
            command
        } else {
            positional_help_topic(&arguments, &positional_indices).unwrap_or("search")
        }
        .to_owned();
        arguments.truncate(1);
        arguments.push("help".into());
        arguments.push(topic.into());
    } else {
        let command = if let Some((index, command)) = action {
            arguments.remove(index);
            command
        } else {
            "query"
        };
        arguments.insert(1, command.into());
    }
    Ok(arguments)
}

fn positional_help_topic<'a>(
    arguments: &'a [OsString],
    positional_indices: &[usize],
) -> Option<&'a str> {
    let [index] = positional_indices else {
        return None;
    };
    arguments[*index]
        .to_str()
        .filter(|topic| help_text(Some(topic)).is_ok())
}

fn normalize_query_argument_order(arguments: Vec<OsString>) -> (Vec<OsString>, usize) {
    if arguments.get(1).and_then(|value| value.to_str()) != Some("query") {
        return (arguments, 0);
    }
    let mut prefix = arguments[..2].to_vec();
    let mut options = Vec::new();
    let mut values = Vec::new();
    let mut literal = Vec::new();
    let mut index = 2;
    let mut after_separator = false;
    while index < arguments.len() {
        let argument = &arguments[index];
        if after_separator {
            literal.push(argument.clone());
            index += 1;
            continue;
        }
        if argument == OsStr::new("--") {
            after_separator = true;
            index += 1;
            continue;
        }
        let text = argument.to_string_lossy();
        if let Some(text) = argument
            .to_str()
            .filter(|text| query_attached_option(text) && !text.starts_with("--"))
        {
            options.push(text[..2].into());
            options.push(text[2..].into());
        } else if query_option_without_value(&text) || query_attached_option(&text) {
            options.push(argument.clone());
        } else if query_option_with_value(&text) {
            options.push(argument.clone());
            if let Some(value) = arguments.get(index + 1) {
                options.push(value.clone());
                index += 1;
            }
        } else {
            values.push(argument.clone());
            if managed_rg::takes_separate_value(&text)
                && let Some(value) = arguments.get(index + 1)
            {
                values.push(value.clone());
                index += 1;
            }
        }
        index += 1;
    }
    prefix.extend(options);
    if !values.is_empty() || after_separator {
        // Keep clap from consuming a literal `--` inside a managed-rg option value.
        prefix.push("--".into());
    }
    prefix.extend(values);
    let literal_value_count = literal.len();
    prefix.extend(literal);
    (prefix, literal_value_count)
}

fn query_option_without_value(value: &str) -> bool {
    matches!(
        value,
        "--force-direct"
            | "--rg"
            | "--debug"
            | "--trace"
            | "--fuse"
            | "--check-workspace"
            | "--prefer-symbol"
            | "--allow-remote"
            | "--hidden"
            | "--no-ignore"
            | "--nested-git"
            | "--follow"
            | "-L"
    )
}

fn query_option_with_value(value: &str) -> bool {
    matches!(
        value,
        "--mode"
            | "--rev"
            | "--preview"
            | "--color"
            | "--limit"
            | "--hybrid"
            | "--input"
            | "--fts"
            | "--vector"
            | "--refresh"
            | "--symbol-type"
            | "--modified-after"
            | "--modified-before"
            | "--home"
            | "--api-key"
            | "--model-cache"
            | "--device"
            | "--glob"
            | "-g"
            | "--iglob"
            | "--type"
            | "-t"
            | "--type-not"
            | "--kind"
            | "--category"
            | "--category-not"
            | "-T"
            | "--ignore-file"
            | "--max-depth"
            | "--max-filesize"
    )
}

fn query_attached_option(value: &str) -> bool {
    value.starts_with("--mode=")
        || value.starts_with("--rev=")
        || value.starts_with("--preview=")
        || value.starts_with("--color=")
        || value.starts_with("--limit=")
        || value.starts_with("--hybrid=")
        || value.starts_with("--input=")
        || value.starts_with("--fts=")
        || value.starts_with("--vector=")
        || value.starts_with("--refresh=")
        || value.starts_with("--symbol-type=")
        || value.starts_with("--modified-after=")
        || value.starts_with("--modified-before=")
        || value.starts_with("--home=")
        || value.starts_with("--api-key=")
        || value.starts_with("--model-cache=")
        || value.starts_with("--device=")
        || value.starts_with("--glob=")
        || value.starts_with("--iglob=")
        || value.starts_with("--type=")
        || value.starts_with("--type-not=")
        || value.starts_with("--kind=")
        || value.starts_with("--category=")
        || value.starts_with("--category-not=")
        || value.starts_with("--hidden=")
        || value.starts_with("--no-ignore=")
        || value.starts_with("--nested-git=")
        || value.starts_with("--follow=")
        || value.starts_with("--ignore-file=")
        || value.starts_with("--max-depth=")
        || value.starts_with("--max-filesize=")
        || (value.starts_with("-g") && value.len() > 2)
        || (value.starts_with("-t") && value.len() > 2)
        || (value.starts_with("-T") && value.len() > 2)
}

/// Applies refresh semantics after automatic transport selection.
pub fn finalize_refresh(request: &mut ContextOptions, server: bool) {
    use zg_engine::api::context::options::RefreshPolicy;
    if !server && request.refresh == Some(RefreshPolicy::Background) {
        request.refresh = Some(RefreshPolicy::Off);
        request.auto_update = false;
    }
}

fn resolve_client_mode(explicit: Option<ClientMode>) -> Result<ClientMode, CliError> {
    if let Some(mode) = explicit {
        return Ok(mode);
    }
    if let Some(value) = std::env::var_os("ZVEC_GREP_MODE").filter(|value| !value.is_empty()) {
        return match value.to_str() {
            Some("direct") => Ok(ClientMode::Direct),
            Some("server") => Ok(ClientMode::Server),
            Some("auto") => Ok(ClientMode::Auto),
            _ => Err(CliError::InvalidModeEnvironment),
        };
    }
    match zg_engine::config::client_mode()?.as_deref() {
        Some("direct") => Ok(ClientMode::Direct),
        Some("server") => Ok(ClientMode::Server),
        Some("auto") | None => Ok(ClientMode::Auto),
        _ => unreachable!("global client mode is validated when read"),
    }
}

fn resolve_query_mode(args: &QueryArgs) -> Result<ClientMode, CliError> {
    if args.rg {
        Ok(ClientMode::Direct)
    } else {
        resolve_client_mode(args.mode)
    }
}

fn context_refresh_policy(
    mode: ClientMode,
    refresh: Option<RefreshMode>,
) -> zg_engine::api::context::options::RefreshPolicy {
    use zg_engine::api::context::options::RefreshPolicy;
    if mode == ClientMode::Direct && matches!(refresh, Some(RefreshMode::Background)) {
        eprintln!(
            "Warning: --refresh background is unavailable in direct mode; falling back to off"
        );
    }
    match (mode, refresh) {
        (_, Some(RefreshMode::Wait)) => RefreshPolicy::Wait,
        (ClientMode::Direct, _) | (_, Some(RefreshMode::Off)) => RefreshPolicy::Off,
        _ => RefreshPolicy::Background,
    }
}

fn validate_query(args: &QueryArgs, mode: ClientMode) -> Result<(), CliError> {
    if args.input.is_some()
        && (args.rg
            || !args.values.is_empty()
            || !args.hybrid_queries.is_empty()
            || !args.fts.is_empty()
            || !args.vector.is_empty()
            || args.fuse
            || args.prefer_symbol)
    {
        return Err(CliError::InputWithQuery);
    }
    if args.check_workspace && args.rg {
        return Err(CliError::WorkspaceCheckWithRg);
    }
    if args.force_direct && mode != ClientMode::Direct {
        return Err(CliError::ForceDirectMode);
    }
    if args.rg
        && (!args.hybrid_queries.is_empty()
            || !args.fts.is_empty()
            || !args.vector.is_empty()
            || args.fuse)
    {
        return Err(CliError::RgWithIndexedRoutes);
    }
    if args.rg
        && (args.preview.is_some()
            || args.trace
            || args.refresh.is_some()
            || args.prefer_symbol
            || !args.symbol_types.is_empty())
    {
        return Err(CliError::RgWithIndexedOptions);
    }
    let values = &args.values[..args.values.len() - args.literal_value_count];
    let mut index = 0;
    while let Some(value) = values.get(index) {
        if value == "--human" {
            return Err(CliError::RemovedHuman);
        }
        if value == "--compact" {
            return Err(CliError::RemovedCompact);
        }
        index += if args.rg && managed_rg::takes_separate_value(value) {
            2
        } else {
            1
        };
    }
    if !args.rg {
        if values.iter().any(|value| value == "--json") {
            return Err(CliError::RemovedJson);
        }
        if let Some(option) = values
            .iter()
            .find(|value| value.starts_with('-') && *value != "-")
        {
            return Err(CliError::UnknownQueryOption(option.clone()));
        }
    }
    Ok(())
}

fn relationship_plan(
    args: RelationshipArgs,
    current_dir: &Path,
    direction: Direction,
) -> Result<CliPlan, CliError> {
    let request = RelationshipOptions {
        root: Some(resolve_from(current_dir, args.root.as_deref())),
        symbol: args.symbol,
        kinds: Some(vec![zg_engine::api::relationships::GraphEdgeKind::Calls]),
        globs: args.glob_rules,
        limit: args.limit,
        ..RelationshipOptions::default()
    };
    request.validate()?;
    Ok(CliPlan::Relationships {
        direction,
        color: args.color.unwrap_or_default(),
        mode: args.mode,
        home: args.home,
        request,
    })
}

fn query_plan(mut args: QueryArgs, current_dir: PathBuf) -> Result<CliPlan, CliError> {
    let mode = resolve_query_mode(&args)?;
    validate_query(&args, mode)?;
    let path_lookup = uses_path_lookup(&args);
    let home = args.home.clone();
    let output = args.output_options();
    let mut files = false;
    let mut null = false;
    let mut request = if args.rg {
        let parsed = args.parse_rg_query()?;
        files = parsed.files;
        null = parsed.null;
        parsed.request
    } else {
        let positional_query = args.positional_query_parts().collect::<Vec<_>>().join(" ");
        let queries = std::iter::once(positional_query)
            .chain(args.hybrid_queries)
            .map(|query| query.trim().to_owned())
            .filter(|query| !query.is_empty())
            .collect::<Vec<_>>();
        let routes = args
            .fts
            .into_iter()
            .map(|query| ContextRoute {
                mode: ContextRouteMode::Fts,
                query,
            })
            .chain(args.vector.into_iter().map(|query| ContextRoute {
                mode: ContextRouteMode::Vector,
                query,
            }))
            .collect::<Vec<_>>();
        if queries.is_empty() && routes.is_empty() && args.input.is_none() {
            return Err(CliError::MissingQuery);
        }
        ContextOptions {
            query_image: args.input.map(|path| QueryImage::Path {
                path: resolve_from(&current_dir, Some(&path)),
            }),
            queries,
            routes,
            fuse: args.fuse,
            refresh: Some(context_refresh_policy(mode, args.refresh)),
            auto_update: !matches!(args.refresh, Some(RefreshMode::Off))
                && (mode != ClientMode::Direct || matches!(args.refresh, Some(RefreshMode::Wait))),
            trace: args.trace,
            prefer_symbol: args.prefer_symbol,
            filter: QueryFilter {
                symbol_types: args.symbol_types.into_iter().map(Into::into).collect(),
                modified_after_epoch_ms: args.modified_after,
                modified_before_epoch_ms: args.modified_before,
                ..QueryFilter::default()
            },
            ..ContextOptions::default()
        }
    };
    request.allow_remote = args.allow_remote;
    request.api_key = args.api_key;
    request.device = args.device.map(Into::into);
    request.model_cache = args
        .model_cache
        .map(|path| resolve_from(&current_dir, Some(&path)));
    request.limit = args.limit;
    if request.rg {
        request.revision = args.revision;
        request.rg_options.modified_after_epoch_ms = args.modified_after;
        request.rg_options.modified_before_epoch_ms = args.modified_before;
    }
    if args
        .modified_after
        .zip(args.modified_before)
        .is_some_and(|(after, before)| after > before)
    {
        return Err(CliError::InvalidModifiedRange);
    }
    request.root = Some(current_dir);
    args.files.apply_context(&mut request)?;
    request.ignore_files = request
        .ignore_files
        .into_iter()
        .map(|path| resolve_from(request.root.as_deref().expect("query root"), Some(&path)))
        .collect();
    if files {
        if args.limit.is_some() {
            return Err(CliError::FilesWithLimit);
        }
        return Ok(CliPlan::Files {
            request: Box::new(managed_rg::files_options(request)),
            null,
        });
    }
    Ok(CliPlan::Query {
        mode,
        home,
        request: Box::new(request),
        path_lookup,
        prompt_for_missing_index: std::io::stdin().is_terminal() && stderr_supports_ansi(),
        output,
    })
}

fn uses_path_lookup(args: &QueryArgs) -> bool {
    !args.rg
        && args.hybrid_queries.is_empty()
        && args.fts.is_empty()
        && args.vector.is_empty()
        && !args.fuse
        && !args.prefer_symbol
        && !args.trace
        && args.refresh.is_none()
        && !args.check_workspace
        && args.symbol_types.is_empty()
        && args.files.kinds.is_empty()
        && args.values.len() == 1
        && is_path_query(&args.values[0])
}

fn is_path_query(query: &str) -> bool {
    let query = query.trim();
    !query.is_empty()
        && !query.chars().any(char::is_whitespace)
        && !query.contains("://")
        && !query.contains(['?', '*', '<', '>', '|'])
        && (query.contains(['/', '\\'])
            || query.rsplit_once('.').is_some_and(|(_, extension)| {
                (1..=12).contains(&extension.len())
                    && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }))
}

fn parse_kind(value: &str) -> Result<CollectionKind, String> {
    match value {
        "text" => Ok(CollectionKind::Text),
        "image" => Ok(CollectionKind::Image),
        _ => Err("expected text or image (use --category code for source code)".into()),
    }
}

fn parse_revision(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.starts_with('-') {
        return Err("expected a Git revision".into());
    }
    Ok(value.to_owned())
}

#[derive(Default)]
struct EmbeddingModels {
    default: Option<String>,
    text: Option<String>,
    image: Option<String>,
}

fn embedding_models(values: Vec<String>) -> Result<EmbeddingModels, CliError> {
    let mut models = EmbeddingModels::default();
    for value in values {
        let (target, model) = match value.split_once('=') {
            None => (&mut models.default, value.as_str()),
            Some(("text", model)) if model.trim() != "off" => (&mut models.text, model),
            Some(("image", model)) => (&mut models.image, model),
            Some(_) => {
                return Err(CliError::InvalidEmbedding(
                    "expected MODEL, text=MODEL|default or image=MODEL|default|off".into(),
                ));
            }
        };
        if model.trim().is_empty() || model.contains('=') {
            return Err(CliError::InvalidEmbedding(
                "expected a non-empty model name".into(),
            ));
        }
        if target.replace(model.trim().to_owned()).is_some() {
            return Err(CliError::InvalidEmbedding(
                "set the default and each collection's model at most once".into(),
            ));
        }
    }
    Ok(models)
}

fn index_plan(mut args: IndexArgs, current_dir: &Path) -> Result<CliPlan, CliError> {
    args.model_cache = args
        .model_cache
        .map(|path| resolve_from(current_dir, Some(&path)));
    let root = resolve_from(current_dir, args.root.as_deref());
    let mode = resolve_client_mode(args.mode)?;
    let home = args.home.clone();
    let output = OutputOptions {
        debug: args.debug,
        color: args.color.unwrap_or_default(),
        ..OutputOptions::default()
    };
    if args.drop {
        if args.rebuild
            || args.index_dir.is_some()
            || args.graph.is_some()
            || args.no_auto_code_filter
            || args.reset_paths
            || !args.embedding.is_empty()
            || !args.fts.is_empty()
            || args.model_cache.is_some()
            || args.device.is_some()
            || args.api_key.is_some()
            || args.endpoint.is_some()
            || args.embedding_concurrency.is_some()
            || args.allow_remote
            || args.debug
            || !args.files.is_empty()
            || !args.file_types.is_empty()
            || !args.excluded_file_types.is_empty()
        {
            return Err(CliError::DropWithIndexOptions);
        }
        return Ok(CliPlan::Index {
            mode,
            home,
            operation: IndexOperation::Drop(InfoOptions {
                root: Some(root),
                include_status: false,
                include_counts: false,
            }),
            output,
        });
    }
    let mut scan = args.files.update();
    if !args.file_types.is_empty() {
        scan.included_formats = Some(parse_formats(&args.file_types)?);
    }
    if !args.excluded_file_types.is_empty() {
        scan.excluded_formats = Some(parse_formats(&args.excluded_file_types)?);
    }
    scan.ignore_files = scan.ignore_files.map(|paths| {
        paths
            .into_iter()
            .map(|path| resolve_from(current_dir, Some(&path)))
            .collect()
    });
    let models = embedding_models(args.embedding)?;
    let embedding = models.default.map(|reference| EmbeddingModelSpec {
        reference,
        revision: None,
        cache_dir: args.model_cache.clone(),
        endpoint: args.endpoint.clone(),
        device: args.device.unwrap_or(DeviceArg::Auto).into(),
    });
    Ok(CliPlan::Index {
        mode,
        home,
        operation: IndexOperation::Build(Box::new(IndexOptions {
            root: Some(root),
            index_dir: args
                .index_dir
                .as_deref()
                .map(|path| resolve_from(current_dir, Some(path))),
            rebuild: args.rebuild,
            graph_indexing: args.graph,
            fts: args.fts.into_update()?,
            auto_code_filter: args.no_auto_code_filter.then_some(false),
            reset_paths: args.reset_paths,
            scan,
            embedding,
            text_embedding: models.text,
            image_embedding: models.image,
            allow_remote: args.allow_remote,
            api_key: args.api_key,
            endpoint: args.endpoint.clone(),
            device: args.device.map(Into::into),
            model_cache: args.model_cache,
            embedding_concurrency: args.embedding_concurrency,
            ..IndexOptions::default()
        })),
        output,
    })
}

fn server_plan(args: ServerArgs) -> Result<ServerPlan, CliError> {
    if args.stdio {
        if args.action.is_some() {
            return Err(CliError::StdioWithServerAction);
        }
        return Ok(ServerPlan::Stdio(ServerStartArgs {
            listen: args.listen,
            home: args.home,
            mcp_toolset: match args.mcp_toolset {
                Some(toolset) => Some(toolset),
                None => std::env::var("ZVEC_GREP_MCP_TOOLSET")
                    .ok()
                    .map(|value| {
                        <McpToolset as ValueEnum>::from_str(&value, false)
                            .map_err(|_| CliError::InvalidToolsetEnvironment)
                    })
                    .transpose()?,
            },
            token_file: args.token_file,
        }));
    }
    let action = args.action.ok_or(CliError::MissingServerAction)?;
    let run = matches!(action, ServerAction::Run(_));
    match action {
        ServerAction::On(mut child) | ServerAction::Run(mut child) => {
            child.home = child.home.or(args.home);
            child.token_file = child.token_file.or(args.token_file);
            if let Some(listen) = args.listen {
                child.listen = Some(listen);
            }
            if let Some(toolset) = args.mcp_toolset {
                child.mcp_toolset = Some(toolset);
            }
            Ok(if run {
                ServerPlan::Run(child)
            } else {
                ServerPlan::On(child)
            })
        }
        ServerAction::Off(mut child) => {
            if args.listen.is_some() || args.mcp_toolset.is_some() {
                return Err(CliError::MissingServerAction);
            }
            child.home = child.home.or(args.home);
            child.token_file = child.token_file.or(args.token_file);
            Ok(ServerPlan::Off(child))
        }
        ServerAction::Status(mut child) => {
            if args.listen.is_some() || args.mcp_toolset.is_some() || args.token_file.is_some() {
                return Err(CliError::MissingServerAction);
            }
            child.home = child.home.or(args.home);
            Ok(ServerPlan::Status(child))
        }
    }
}

fn resolve_from(current_dir: &Path, value: Option<&Path>) -> PathBuf {
    let path = value.unwrap_or(current_dir);
    if path.is_absolute() {
        path.to_owned()
    } else {
        current_dir.join(path)
    }
}

fn parse_positive_usize(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "requires a positive integer".to_owned())
}

fn parse_positive_u64(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "requires a positive integer".to_owned())
}

fn parse_environment_variable(value: &str) -> Result<String, String> {
    let mut characters = value.chars();
    let valid_first = characters
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic());
    if valid_first
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
    {
        Ok(value.to_owned())
    } else {
        Err("requires an environment variable name".to_owned())
    }
}

fn parse_non_negative_usize(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| "requires a non-negative integer".to_owned())
}

/// Parses the TS CLI's integer byte sizes and binary K/M/G/T suffixes.
///
/// # Errors
///
/// Returns an error for malformed or overflowing values.
pub fn parse_byte_size(value: &str) -> Result<u64, String> {
    let normalized = value.trim();
    let split = normalized
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit())
        .map_or(normalized.len(), |(index, _)| index);
    let (amount, suffix) = normalized.split_at(split);
    let amount = u64::from_str(amount)
        .map_err(|_| "requires bytes or an integer K/M/G/T size".to_owned())?;
    let multiplier = match suffix.to_ascii_uppercase().as_str() {
        "" => 1,
        "K" => 1024,
        "M" => 1024_u64.pow(2),
        "G" => 1024_u64.pow(3),
        "T" => 1024_u64.pow(4),
        _ => return Err("requires bytes or an integer K/M/G/T size".to_owned()),
    };
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| "size is too large".to_owned())
}

/// Parses epoch milliseconds, local `YYYY-MM-DD`, or RFC 3339 timestamps.
///
/// # Errors
///
/// Returns an error when the value is not a supported time representation.
pub fn parse_modified_time(value: &str) -> Result<u64, String> {
    if value.chars().all(|character| character.is_ascii_digit()) {
        return value
            .parse()
            .map_err(|_| "requires epoch milliseconds or a parseable date".to_owned());
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let local = date
            .and_hms_opt(0, 0, 0)
            .and_then(|time| Local.from_local_datetime(&time).single())
            .ok_or_else(|| "requires epoch milliseconds or a parseable date".to_owned())?;
        return u64::try_from(local.timestamp_millis())
            .map_err(|_| "requires epoch milliseconds or a parseable date".to_owned());
    }
    let parsed = DateTime::parse_from_rfc3339(value)
        .map_err(|_| "requires epoch milliseconds or a parseable date".to_owned())?;
    u64::try_from(parsed.timestamp_millis())
        .map_err(|_| "requires epoch milliseconds or a parseable date".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        Cli, CliError, CliPlan, CommandLine, ConfigAction, ConfigArgs, FileFormat, FtsAction,
        IndexOperation, QueryFilter, parse_byte_size, parse_modified_time,
    };
    use std::{ffi::OsString, path::PathBuf};

    fn plan(arguments: &[&str]) -> CliPlan {
        Cli::try_parse_from(arguments.iter().copied())
            .expect("parse")
            .into_plan(std::env::temp_dir())
            .expect("plan")
    }

    #[test]
    fn rg_revision_preserves_patterns_paths_and_local_execution() {
        for mode in ["direct", "server", "auto"] {
            let CliPlan::Query {
                mode: actual_mode,
                request,
                path_lookup,
                ..
            } = plan(&[
                "zg", "--mode", mode, "--rg", "--rev", "HEAD~1", "-F", "-i", "foo.rs", "src",
            ])
            else {
                panic!("rg query")
            };
            assert_eq!(actual_mode, super::ClientMode::Direct);
            assert!(!path_lookup);
            assert!(
                request.rg && request.rg_options.fixed_strings && request.rg_options.ignore_case
            );
            assert_eq!(request.revision.as_deref(), Some("HEAD~1"));
            assert_eq!(request.query.as_deref(), Some("foo.rs"));
            assert_eq!(request.rg_paths, [PathBuf::from("src")]);
        }
        let CliPlan::Query { request, .. } = plan(&["zg", "--rg", "-e", "--rev", "--rev=main"])
        else {
            panic!("rg query")
        };
        assert_eq!(request.revision.as_deref(), Some("main"));
        assert_eq!(request.queries, ["--rev"]);
        let CliPlan::Query { request, .. } = plan(&["zg", "--rg", "--", "--rev"]) else {
            panic!("ordinary rg query")
        };
        assert!(request.revision.is_none());
        assert_eq!(request.query.as_deref(), Some("--rev"));
    }

    #[test]
    fn reject_missing_or_conflicting_rg_revision_arguments() {
        for args in [
            vec!["zg", "--rev", "HEAD", "needle"],
            vec!["zg", "--index", "--rev", "HEAD"],
            vec!["zg", "--rg", "--rev=", "needle"],
            vec!["zg", "--rg", "needle", "--rev"],
            vec!["zg", "--rg", "--rev=--help", "needle"],
            vec!["zg", "--rg", "--rev", "HEAD", "--rev", "main", "needle"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
        let cli = Cli::try_parse_from(["zg", "--rg", "--files", "--rev", "HEAD"]).expect("parse");
        assert!(matches!(
            cli.into_plan(std::env::temp_dir()),
            Err(CliError::FilesWithRevision)
        ));
    }

    #[test]
    fn managed_files_plan_uses_all_positionals_as_inputs_and_preserves_filters() {
        for arguments in [
            vec!["zg", "--rg", "--files"],
            vec!["zg", "--files", "--rg"],
            vec!["zg", "--rg", "--files", "--null"],
        ] {
            let CliPlan::Files { request, null } = plan(&arguments) else {
                panic!("file discovery plan")
            };
            assert!(request.paths.is_empty());
            assert_eq!(null, arguments.contains(&"--null"));
        }
        let CliPlan::Files { request, null } = plan(&[
            "zg",
            "--iglob",
            "*.TS",
            "--rg",
            "--files",
            "src",
            "docs",
            "-g",
            "!*.test.ts",
            "-t",
            "ts",
            "--hidden",
            "-0",
            "--max-depth",
            "2",
        ]) else {
            panic!("file discovery plan")
        };
        assert!(null);
        assert_eq!(request.paths, [PathBuf::from("src"), PathBuf::from("docs")]);
        assert_eq!(request.file_types, ["ts"]);
        assert!(request.hidden);
        assert_eq!(request.max_depth, Some(2));
        assert_eq!(request.globs.len(), 2);
        assert_eq!(request.globs[0].pattern, "*.TS");
        assert!(request.globs[0].case_insensitive);
        assert_eq!(request.globs[1].pattern, "!*.test.ts");
        assert!(!request.globs[1].case_insensitive);
    }

    #[test]
    fn managed_files_rejects_search_limits_and_requires_explicit_rg_mode() {
        for arguments in [
            vec!["zg", "--files"],
            vec!["zg", "--rg", "--files", "--limit", "1"],
            vec!["zg", "--rg", "--null", "needle"],
            vec!["zg", "--rg", "--files", "--hybrid", "query"],
            vec!["zg", "--rg", "--files", "--refresh", "wait"],
            vec!["zg", "--rg", "--files", "--check-workspace"],
            vec!["zg", "--rg", "--files", "--json"],
            vec!["zg", "--rg", "--files=true"],
        ] {
            assert!(
                Cli::try_parse_from(arguments.clone())
                    .expect("query syntax")
                    .into_plan(std::env::temp_dir())
                    .is_err(),
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn workspace_checks_reject_rg_queries() {
        let error = Cli::try_parse_from(["zg", "--check-workspace", "--rg", "needle"])
            .expect("query syntax")
            .into_plan(std::env::temp_dir())
            .expect_err("unsupported workspace check");
        assert!(matches!(error, CliError::WorkspaceCheckWithRg));
    }

    #[test]
    fn only_ordinary_single_path_queries_enable_file_lookup() {
        for query in [
            "auth.ts",
            "config.timeout",
            "v1.2",
            "src/auth.ts",
            ".\\src\\auth.ts",
            ".gitignore",
            "src/auth",
        ] {
            let CliPlan::Query { path_lookup, .. } = plan(&["zg", query]) else {
                panic!("query plan");
            };
            assert!(path_lookup, "{query}");
        }
        for args in [
            vec!["zg", "authentication"],
            vec!["zg", "find auth.ts"],
            vec!["zg", "auth.ts", "login"],
            vec!["zg", "https://example.com/auth.ts"],
            vec!["zg", "*.ts"],
            vec!["zg", "auth.ts", "--hybrid", "login"],
            vec!["zg", "--hybrid", "auth.ts"],
            vec!["zg", "--fts", "auth.ts"],
            vec!["zg", "--vector", "auth.ts"],
            vec!["zg", "auth.ts", "--fuse"],
            vec!["zg", "auth.ts", "--prefer-symbol"],
            vec!["zg", "auth.ts", "--trace"],
            vec!["zg", "auth.ts", "--refresh", "wait"],
            vec!["zg", "auth.ts", "--mode", "direct", "--check-workspace"],
            vec!["zg", "auth.ts", "--symbol-type", "function"],
            vec!["zg", "--rg", "auth.ts"],
        ] {
            let CliPlan::Query { path_lookup, .. } = plan(&args) else {
                panic!("query plan");
            };
            assert!(!path_lookup, "{args:?}");
        }
    }

    #[test]
    fn search_is_default_and_old_command_words_remain_queries() {
        for word in [
            "needle",
            "query",
            "search",
            "index",
            "status",
            "server",
            "config",
            "auth",
            "install",
            "uninstall",
            "help",
            "version",
        ] {
            let CliPlan::Query { request, .. } = plan(&["zg", word, "second", "--limit", "3"])
            else {
                panic!("{word} must not run an action")
            };
            assert_eq!(request.queries, [format!("{word} second")]);
            assert_eq!(request.limit, Some(3));
        }
    }

    #[test]
    fn long_actions_are_exclusive_and_can_follow_options_or_roots() {
        assert!(matches!(plan(&["zg", "--index"]), CliPlan::Index { .. }));
        assert!(matches!(plan(&["zg", "--status"]), CliPlan::Status { .. }));
        assert!(matches!(
            plan(&["zg", "--install", "--yes"]),
            CliPlan::Install(_)
        ));
        assert!(matches!(
            plan(&["zg", "--uninstall", "--yes"]),
            CliPlan::Uninstall(_)
        ));
        assert!(matches!(
            plan(&["zg", "--auth", "status"]),
            CliPlan::Auth(_)
        ));
        assert!(matches!(
            plan(&[
                "zg",
                "--config",
                "model",
                "set",
                "local/potion-code-16m-v2",
                "--default"
            ]),
            CliPlan::Config(_)
        ));
        assert!(matches!(
            plan(&["zg", "--server", "status"]),
            CliPlan::Server(_)
        ));
        assert!(matches!(
            plan(&["zg", "--mode", "direct", "--index", "repo"]),
            CliPlan::Index { .. }
        ));
        assert!(matches!(
            plan(&["zg", "repo", "--status"]),
            CliPlan::Status { .. }
        ));
        for arguments in [["zg", "--index", "--status"], ["zg", "--index", "--index"]] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn separator_preserves_literal_flags_and_command_words() {
        let CliPlan::Query { request, .. } = plan(&[
            "zg", "--", "query", "--index", "--status", "--help", "--human", "--json", "-v",
        ]) else {
            panic!("literal search")
        };
        assert_eq!(
            request.queries,
            ["query --index --status --help --human --json -v"]
        );
        let CliPlan::Query { request, .. } = plan(&["zg", "--rg", "--", "--index"]) else {
            panic!("literal rg")
        };
        assert!(request.rg);
        assert_eq!(request.query.as_deref(), Some("--index"));
    }

    #[test]
    fn parse_errors_show_the_public_grammar() {
        let error = Cli::try_parse_from(["zg", "--index", "--unknown"])
            .expect_err("unknown option")
            .to_string();
        assert!(error.contains("Usage: zg --index"), "{error}");
        let error = Cli::try_parse_from(["zg", "--mode", "invalid", "needle"])
            .expect_err("invalid mode")
            .to_string();
        assert!(!error.contains("zg query"), "{error}");
    }

    #[test]
    fn removed_no_color_flag_is_rejected_but_literal_search_is_preserved() {
        for arguments in [
            vec!["zg", "--no-color", "needle"],
            vec!["zg", "needle", "--no-color"],
            vec!["zg", "needle", "--no-color=true"],
            vec!["zg", "--rg", "needle", "--no-color"],
            vec!["zg", "--index", "--no-color"],
            vec!["zg", "--status", "--no-color"],
            vec!["zg", "--auth", "status", "--no-color"],
        ] {
            let error = Cli::try_parse_from(arguments.clone()).expect_err("removed color alias");
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{arguments:?}"
            );
            assert!(error.to_string().contains("--no-color"), "{error}");
        }
        for arguments in [
            vec!["zg", "--", "--no-color"],
            vec!["zg", "--rg", "--", "--no-color"],
            vec!["zg", "--rg", "-e", "--no-color"],
        ] {
            let CliPlan::Query { request, .. } = plan(&arguments) else {
                panic!("literal color alias query");
            };
            if let Some(query) = &request.query {
                assert_eq!(query, "--no-color", "{arguments:?}");
            } else {
                assert_eq!(request.queries, ["--no-color"], "{arguments:?}");
            }
        }
    }

    #[test]
    fn color_modes_apply_to_search_and_management_commands() {
        for (value, expected) in [
            ("auto", super::ColorMode::Auto),
            ("always", super::ColorMode::Always),
            ("never", super::ColorMode::Never),
        ] {
            for mut arguments in [
                vec!["zg", "needle"],
                vec!["zg", "--callers", "foo"],
                vec!["zg", "--callees", "foo"],
                vec!["zg", "--index"],
                vec!["zg", "--status"],
                vec!["zg", "--auth", "status"],
            ] {
                arguments.extend(["--color", value]);
                let cli = Cli::try_parse_from(arguments.clone()).expect("explicit color mode");
                assert_eq!(cli.output_options().color, expected, "{arguments:?}");
            }
        }
    }

    #[test]
    fn only_debug_status_requests_stored_counts() {
        for (arguments, expected) in [
            (vec!["zg", "--status"], false),
            (vec!["zg", "--status", "--check-ready"], false),
            (vec!["zg", "--status", "--debug"], true),
            (vec!["zg", "--status", "--debug", "--mode", "server"], true),
        ] {
            let CliPlan::Status { request, .. } = plan(&arguments) else {
                panic!("status plan")
            };
            assert!(request.include_status);
            assert_eq!(request.include_counts, expected, "{arguments:?}");
        }
    }

    #[test]
    fn rg_option_values_are_not_management_or_presentation_flags() {
        for option in ["-e", "-Fe", "--regexp"] {
            for pattern in [
                "--index",
                "--status",
                "--server",
                "--help",
                "--human",
                "--compact",
                "--no-color",
            ] {
                let CliPlan::Query {
                    request, output, ..
                } = plan(&["zg", "--rg", option, pattern])
                else {
                    panic!("regexp values must remain search input")
                };
                assert_eq!(request.queries, [pattern]);
                assert_eq!(output.preview, super::PreviewMode::Short);
            }
        }
    }

    #[test]
    fn rg_separator_pattern_does_not_hide_following_options_or_literal_paths() {
        for option in ["-e", "-Fe", "--regexp"] {
            for literal_path in [false, true] {
                let mut arguments = vec!["zg", "--rg", option, "--", "--limit", "3"];
                if literal_path {
                    arguments.extend(["--", "--human"]);
                }
                let CliPlan::Query {
                    request, output, ..
                } = plan(&arguments)
                else {
                    panic!("separator pattern must remain search input")
                };
                assert_eq!(request.queries, ["--"]);
                assert_eq!(request.limit, Some(3));
                assert_eq!(output.preview, super::PreviewMode::Short);
                assert_eq!(
                    request.rg_paths,
                    if literal_path {
                        vec![PathBuf::from("--human")]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }

    #[test]
    fn migration_warnings_do_not_reinterpret_or_drop_search_words() {
        for word in [
            "query",
            "search",
            "index",
            "status",
            "server",
            "config",
            "auth",
            "install",
            "uninstall",
            "help",
            "version",
        ] {
            let arguments = [word.into(), "second".into()];
            let warning =
                super::compatibility_warning_for_args(&arguments).expect("migration warning");
            assert!(warning.contains(&format!("`{word}` is not a subcommand;")));
            assert!(warning.contains(&format!("search text is \"{word} second\".")));
            if !matches!(word, "query" | "search") {
                assert!(warning.contains(&format!("`zg --{word}`")));
            }
        }
        for word in ["--", "needle", "--rg", "--index", "--help", "--version"] {
            assert!(
                super::compatibility_warning_for_args(&[word.into(), "query".into()]).is_none()
            );
        }
    }

    #[test]
    fn query_and_search_warnings_show_the_full_search_text_and_optional_hint() {
        for word in ["query", "search"] {
            for suffix in [
                vec![],
                vec![""],
                vec!["--limit", "3"],
                vec!["--rg", "source.txt"],
            ] {
                let arguments = std::iter::once(word)
                    .chain(suffix)
                    .map(OsString::from)
                    .collect::<Vec<_>>();
                assert_eq!(
                    super::compatibility_warning_for_args(&arguments).expect("migration warning"),
                    format!(
                        "Warning: `{word}` is not a subcommand; the search text is \"{word}\"."
                    )
                );
            }
            for (suffix, remaining) in [
                (vec!["server"], "server"),
                (vec!["--limit", "3", "server"], "server"),
                (vec!["server", "--color=never", "--limit", "3"], "server"),
                (vec!["", " server ", ""], "server"),
                (vec!["connection", "pool"], "connection pool"),
                (
                    vec!["connection pool", "timeout"],
                    "connection pool timeout",
                ),
                (
                    vec!["as", "--", "--index", "--drop", "--yes"],
                    "as --index --drop --yes",
                ),
            ] {
                let arguments = std::iter::once(word)
                    .chain(suffix)
                    .map(OsString::from)
                    .collect::<Vec<_>>();
                assert_eq!(
                    super::compatibility_warning_for_args(&arguments).expect("migration warning"),
                    format!(
                        "Warning: `{word}` is not a subcommand; the full search text is \"{word} {remaining}\".\n         To search for \"{remaining}\" only, use `zg -- {remaining}`."
                    )
                );
            }
        }
    }

    #[test]
    fn suggested_search_commands_preserve_literal_management_flags() {
        for word in ["query", "search"] {
            let arguments = [word, "as", "--", "--index", "--drop", "--yes"].map(OsString::from);
            let warning =
                super::compatibility_warning_for_args(&arguments).expect("migration warning");
            let command = warning.rsplit('`').nth(1).expect("suggested command");
            let arguments = command.split_whitespace().collect::<Vec<_>>();
            let CliPlan::Query { request, .. } = plan(&arguments) else {
                panic!("the suggested command must search, not run a management action")
            };
            assert_eq!(request.queries, ["as --index --drop --yes"]);
            let arguments = arguments[1..]
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            assert!(super::compatibility_warning_for_args(&arguments).is_none());
        }
    }

    #[test]
    fn index_warning_explains_how_to_build_the_index() {
        for suffix in [vec![], vec!["--limit", "3"], vec!["--drop", "--yes"]] {
            let arguments = std::iter::once("index")
                .chain(suffix)
                .map(OsString::from)
                .collect::<Vec<_>>();
            assert_eq!(
                super::compatibility_warning_for_args(&arguments).expect("migration warning"),
                "Warning: `index` is not a subcommand; the search text is \"index\".\n         To build the index, use `zg --index`."
            );
        }
    }

    #[test]
    fn management_warnings_show_the_search_text_and_specific_action() {
        for (word, purpose) in [
            ("status", "To show workspace and index status"),
            ("install", "To install agent integrations"),
            ("uninstall", "To remove agent integrations"),
            ("config", "To manage configuration"),
            ("auth", "To manage workspace authorization"),
            ("server", "To manage the server"),
            ("help", "To display help"),
            ("version", "To display the CLI version"),
        ] {
            for (suffix, tail) in [
                (vec![], ""),
                (vec!["--limit", "3"], ""),
                (vec!["second", "--limit", "3"], " second"),
                (vec!["--rg", "source.txt"], ""),
            ] {
                let arguments = std::iter::once(word)
                    .chain(suffix)
                    .map(OsString::from)
                    .collect::<Vec<_>>();
                assert_eq!(
                    super::compatibility_warning_for_args(&arguments).expect("migration warning"),
                    format!(
                        "Warning: `{word}` is not a subcommand; the search text is \"{word}{tail}\".\n         {purpose}, use `zg --{word}`."
                    )
                );
            }
        }
    }

    #[test]
    fn action_and_help_flags_do_not_warn_about_search_text() {
        for word in [
            "query",
            "search",
            "index",
            "status",
            "install",
            "uninstall",
            "config",
            "auth",
            "server",
            "help",
            "version",
        ] {
            for flag in ["--help", "--status", "--index"] {
                let arguments = [word.into(), flag.into()];
                assert!(
                    super::compatibility_warning_for_args(&arguments).is_none(),
                    "{arguments:?}"
                );
            }
        }
    }

    #[test]
    fn preview_defaults_to_short_and_accepts_all_modes() {
        let CliPlan::Query { output, .. } = plan(&["zg", "needle"]) else {
            panic!("query")
        };
        assert_eq!(output.preview, super::PreviewMode::Short);
        for (name, preview) in [
            ("none", super::PreviewMode::None),
            ("short", super::PreviewMode::Short),
            ("full", super::PreviewMode::Full),
            ("detail", super::PreviewMode::Detail),
        ] {
            let CliPlan::Query { output, .. } = plan(&["zg", "needle", "--preview", name]) else {
                panic!("query")
            };
            assert_eq!(output.preview, preview);
        }
        for arguments in [["zg", "needle", "--compact"], ["zg", "--rg", "--compact"]] {
            assert!(matches!(
                Cli::try_parse_from(arguments)
                    .expect("parse")
                    .into_plan(std::env::temp_dir()),
                Err(super::CliError::RemovedCompact)
            ));
        }
        for arguments in [
            vec!["zg", "needle", "--human"],
            vec!["zg", "--rg", "--human", "needle"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(arguments)
                    .expect("parse")
                    .into_plan(std::env::temp_dir()),
                Err(super::CliError::RemovedHuman)
            ));
        }
    }

    #[test]
    fn help_and_version_require_flags_and_respect_separator() {
        assert!(matches!(plan(&["zg"]), CliPlan::Help(None)));
        assert!(matches!(plan(&["zg", "--help"]), CliPlan::Help(None)));
        for arguments in [
            vec!["zg", "--help", "search"],
            vec!["zg", "--help=search"],
            vec!["zg", "needle", "--help"],
        ] {
            assert!(matches!(plan(&arguments), CliPlan::Help(Some(topic)) if topic == "search"));
        }
        assert!(
            matches!(plan(&["zg", "--index", "--help"]), CliPlan::Help(Some(topic)) if topic == "index")
        );
        for flag in ["--version", "-v"] {
            assert!(matches!(plan(&["zg", flag]), CliPlan::Version));
            assert!(Cli::try_parse_from(["zg", flag, "extra"]).is_err());
        }
        for arguments in [
            vec!["zg", "--help="],
            vec!["zg", "--help", "search", "extra"],
            vec!["zg", "--help=search", "extra"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn a_single_known_positional_selects_its_help_topic() {
        for topic in [
            "search",
            "index",
            "status",
            "config",
            "auth",
            "server",
            "install",
            "uninstall",
            "help",
            "models",
            "file-types",
            "environment",
            "env",
            "version",
        ] {
            for flag in ["--help", "-h"] {
                for arguments in [
                    vec!["zg", topic, flag],
                    vec!["zg", "--mode", "direct", topic, flag],
                    vec!["zg", topic, "--mode", "server", flag],
                    vec!["zg", "--limit", "3", topic, flag],
                ] {
                    assert!(
                        matches!(plan(&arguments), CliPlan::Help(Some(actual)) if actual == topic),
                        "{arguments:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn other_positional_help_requests_keep_the_search_context() {
        for arguments in [
            vec!["zg", "asdf", "afsd", "asd", "asdf", "--help"],
            vec!["zg", "server", "timeout", "--help"],
            vec!["zg", "server timeout", "--help"],
            vec!["zg", "query", "--help"],
            vec!["zg", "--mode", "server", "--help"],
            vec!["zg", "--mode=server", "--help"],
            vec!["zg", "--rg", "-e", "server", "--help"],
            vec!["zg", "--glob", "server", "--help"],
            vec!["zg", "server", "--help", "--", "timeout"],
            vec!["zg", "server", "timeout", "-h"],
        ] {
            assert!(
                matches!(plan(&arguments), CliPlan::Help(Some(topic)) if topic == "search"),
                "{arguments:?}"
            );
        }
        assert!(
            matches!(plan(&["zg", "models", "--status", "--help"]), CliPlan::Help(Some(topic)) if topic == "status")
        );
    }

    fn server_option_expected(case: &zg_testkit::ServerOptionCase) -> Option<PathBuf> {
        match case.expected_rust.as_ref().unwrap_or(&case.node_result) {
            zg_testkit::ServerOptionResult::Selected { value } => Some(value.into()),
            zg_testkit::ServerOptionResult::Unset => None,
            zg_testkit::ServerOptionResult::ParseError { message } => {
                panic!("case {} needs a difference entry: {message}", case.id)
            }
        }
    }

    fn server_option_actual(
        case: &zg_testkit::ServerOptionCase,
    ) -> Result<Option<PathBuf>, String> {
        Cli::try_parse_from(&case.argv)
            .map_err(|error| error.to_string())
            .and_then(|cli| {
                cli.into_plan(std::env::temp_dir())
                    .map_err(|error| error.to_string())
            })
            .and_then(|plan| match plan {
                CliPlan::Server(super::ServerPlan::On(args) | super::ServerPlan::Run(args)) => {
                    Ok(if case.option == "--home" {
                        args.home
                    } else {
                        args.token_file
                    })
                }
                CliPlan::Server(super::ServerPlan::Off(args)) => Ok(if case.option == "--home" {
                    args.home
                } else {
                    args.token_file
                }),
                CliPlan::Server(super::ServerPlan::Status(args)) => Ok(args.home),
                _ => Err("unexpected plan".to_owned()),
            })
    }

    fn check_server_option_child(
        output: &std::process::Output,
        cases: &[&zg_testkit::ServerOptionCase],
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some((_, json)) = line.split_once("SERVER_OPTION_CASE ") else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<serde_json::Value>(json) else {
                failures.push("invalid case record".to_owned());
                continue;
            };
            let Some(id) = record["case"].as_str() else {
                failures.push("missing case ID".to_owned());
                continue;
            };
            let Some(case) = cases.iter().find(|case| case.id == id) else {
                failures.push(format!("unexpected case: {id}"));
                continue;
            };
            if !seen.insert(id.to_owned()) {
                failures.push(format!("duplicate case: {id}"));
            }
            let expected = server_option_expected(case);
            if record["expected"] != serde_json::json!(expected)
                || record["actual"] != serde_json::json!({"Ok": expected})
                || record["passed"] != true
            {
                failures.push(format!("case failed: {id}"));
            }
        }
        for case in cases {
            if !seen.contains(&case.id) {
                failures.push(format!("missing case: {}", case.id));
            }
        }
        if !output.status.success() {
            failures.push(format!("child status: {}", output.status));
        }
        failures
    }

    fn run_server_option_children(child: &str, fixture: &zg_testkit::ServerOptionCases) {
        let executable = std::env::current_exe().expect("test executable");
        let mut failures = Vec::new();
        for condition in ["both", "home", "absent"] {
            let cases: Vec<_> = fixture
                .cases
                .iter()
                .filter(|case| case.condition == condition)
                .collect();
            assert!(!cases.is_empty(), "empty child condition: {condition}");
            assert!(cases.iter().all(|case| case.env == cases[0].env));
            let output = std::process::Command::new(&executable)
                .args([
                    "--exact",
                    "tests::server_option_precedence_is_independent_of_environment",
                    "--nocapture",
                ])
                .env(child, condition)
                .env_remove("ZVEC_GREP_HOME")
                .env_remove("ZVEC_GREP_SERVER_TOKEN_FILE")
                .envs(&cases[0].env)
                .output();
            match output {
                Ok(output) => {
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                    eprint!("{}", String::from_utf8_lossy(&output.stderr));
                    failures.extend(check_server_option_child(&output, &cases));
                }
                Err(error) => failures.push(format!("{condition}: {error}")),
            }
        }
        assert!(failures.is_empty(), "child failures: {failures:?}");
    }

    #[test]
    fn server_option_precedence_is_independent_of_environment() {
        const CHILD: &str = "ZG_TEST_SERVER_OPTION_PRECEDENCE_CHILD";
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../compat/cli/server-option-precedence.json");
        let fixture = zg_testkit::load_server_option_cases(&path).expect("server option fixture");
        assert_eq!(fixture.cases.len(), 56);
        let ids: std::collections::BTreeSet<_> =
            fixture.cases.iter().map(|case| &case.id).collect();
        assert_eq!(ids.len(), fixture.cases.len());
        let Ok(condition) = std::env::var(CHILD) else {
            run_server_option_children(CHILD, &fixture);
            return;
        };
        assert!(matches!(condition.as_str(), "both" | "home" | "absent"));
        let mut failures = Vec::new();
        for case in fixture
            .cases
            .iter()
            .filter(|case| case.condition == condition)
        {
            let expected = server_option_expected(case);
            let actual = server_option_actual(case);
            let passed = actual.as_ref() == Ok(&expected);
            println!(
                "SERVER_OPTION_CASE {}",
                serde_json::json!({
                    "case": case.id, "expected": expected, "actual": actual, "passed": passed,
                })
            );
            if !passed {
                failures.push(&case.id);
            }
        }
        assert!(failures.is_empty(), "case failures: {failures:?}");
    }

    #[test]
    fn relationship_commands_preserve_direction_root_and_edge_limit() {
        for (command, expected) in [
            ("--callers", super::Direction::In),
            ("--callees", super::Direction::Out),
        ] {
            let directory = tempfile::tempdir().expect("workspace parent");
            let cwd = directory.path().canonicalize().expect("cwd");
            std::fs::create_dir_all(cwd.join("nested/.zvec-grep")).expect("workspace");
            std::fs::write(cwd.join("nested/.zvec-grep/manifest.json"), "{}").expect("manifest");
            let plan = Cli::try_parse_from([
                "zg",
                command,
                " Class::method ",
                "nested",
                "--glob",
                "src/main.rs",
                "--limit",
                "3",
                "--mode",
                "server",
                "--color",
                "never",
            ])
            .expect("parse relationship command")
            .into_plan(cwd.clone())
            .expect("relationship plan");
            let CliPlan::Relationships {
                direction,
                mode,
                color,
                request,
                ..
            } = plan
            else {
                panic!("relationship plan expected");
            };
            assert_eq!(direction, expected);
            assert_eq!(color, super::ColorMode::Never);
            assert_eq!(mode, super::ClientMode::Server);
            assert_eq!(request.root, Some(cwd.join("nested")));
            assert_eq!(request.symbol, " Class::method ");
            assert_eq!(
                request.kinds,
                Some(vec![zg_engine::api::relationships::GraphEdgeKind::Calls])
            );
            assert_eq!(request.limit, Some(3));
            assert_eq!(request.globs, vec!["src/main.rs".into()]);
            let CliPlan::Relationships { request, .. } =
                Cli::try_parse_from(["zg", command, "name"])
                    .expect("default arguments")
                    .into_plan(cwd.clone())
                    .expect("default plan")
            else {
                panic!("relationship plan expected");
            };
            assert_eq!(request.limit, None);
            assert_eq!(request.root, Some(cwd));
        }
    }

    #[test]
    fn relationship_globs_share_query_order_and_workspace_relative_patterns() {
        let directory = tempfile::tempdir().expect("directory");
        let cwd = directory.path().to_path_buf();
        let rules = [
            "-g",
            "src/**",
            "--iglob",
            "!**/TEST*",
            "--glob",
            "src/test_keep.rs",
        ];
        let mut query = vec!["zg", "needle"];
        query.extend(rules);
        let CliPlan::Query { request: query, .. } = Cli::try_parse_from(query)
            .expect("query args")
            .into_plan(cwd.clone())
            .expect("query")
        else {
            panic!("query plan")
        };
        for command in ["--callers", "--callees"] {
            let mut args = vec!["zg", command, "run"];
            args.extend(rules);
            let CliPlan::Relationships { request, .. } = Cli::try_parse_from(args)
                .expect("relationship args")
                .into_plan(cwd.clone())
                .expect("relationship")
            else {
                panic!("relationship plan")
            };
            assert_eq!(request.globs, query.filter.globs);
            assert_eq!(request.globs[0].pattern, "src/**");
            assert!(request.globs[1].case_insensitive);
            assert!(!request.globs[2].case_insensitive);
            assert!(Cli::try_parse_from(["zg", command, "run", "--path", "src"]).is_err());
            for pattern in ["", "!", "["] {
                assert!(
                    Cli::try_parse_from(["zg", command, "run", "-g", pattern])
                        .ok()
                        .and_then(|cli| cli.into_plan(cwd.clone()).ok())
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn relationship_commands_reject_invalid_values_before_execution() {
        for arguments in [
            vec!["zg", "--callees", "name", "--limit", "-1"],
            vec!["zg", "--callers", "name", "--refresh", "wait"],
            vec!["zg", "--callees"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
        for (symbol, limit, message) in [
            (" ".to_owned(), "1", "symbol must contain"),
            ("run".to_owned(), "51", "relationship limit must not exceed"),
            (
                "x".repeat(zg_engine::api::relationships::MAX_RELATIONSHIP_SYMBOL_CHARS + 1),
                "1",
                "symbol must contain",
            ),
            (
                "::".to_owned(),
                "1",
                "expected a symbol name after '::', e.g. 'Foo::bar'",
            ),
            (
                "Foo::".to_owned(),
                "1",
                "expected a symbol name after '::', e.g. 'Foo::bar'",
            ),
            (
                "target".to_owned(),
                "0",
                "relationship limit must be positive",
            ),
        ] {
            for command in ["--callers", "--callees"] {
                let cli = Cli::try_parse_from(["zg", command, &symbol, "--limit", limit])
                    .expect("parse input shape");
                let error = cli
                    .into_plan(std::env::temp_dir())
                    .expect_err("reject before execution");
                assert!(error.to_string().contains(message), "{error}");
            }
        }
    }

    #[test]
    fn server_options_before_the_action_reach_execution() {
        let plan = Cli::try_parse_from([
            "zg",
            "--server",
            "--home",
            "state",
            "--listen",
            "127.0.0.1:8123",
            "--mcp-toolset",
            "full",
            "--token-file",
            "token",
            "run",
        ])
        .expect("parse")
        .into_plan(std::env::temp_dir())
        .expect("plan");
        let CliPlan::Server(super::ServerPlan::Run(args)) = plan else {
            panic!("server run")
        };
        assert_eq!(args.listen.as_deref(), Some("127.0.0.1:8123"));
        assert_eq!(args.home, Some("state".into()));
        assert_eq!(args.token_file, Some("token".into()));
        assert_eq!(args.mcp_toolset, Some(super::McpToolset::Full));
    }

    #[test]
    fn automatic_direct_fallback_uses_explicit_direct_refresh_semantics() {
        for refresh in [None, Some("background"), Some("wait"), Some("off")] {
            let make = |mode| {
                let mut args = vec!["zg", "--mode", mode, "needle"];
                if let Some(refresh) = refresh {
                    args.extend(["--refresh", refresh]);
                }
                let plan = Cli::try_parse_from(args)
                    .expect("parse")
                    .into_plan(std::env::temp_dir())
                    .expect("plan");
                let CliPlan::Query { mut request, .. } = plan else {
                    panic!("query")
                };
                super::finalize_refresh(&mut request, false);
                request
            };
            let direct = make("direct");
            let automatic = make("auto");
            assert_eq!(direct.refresh, automatic.refresh);
            assert_eq!(direct.auto_update, automatic.auto_update);
        }
    }

    #[test]
    fn runtime_overrides_survive_planning_and_wire_serialization() {
        let cwd = std::env::temp_dir().join("cli-runtime");
        for command in [None, Some("--index")] {
            let mut args = vec!["zg"];
            args.extend(command);
            args.extend([
                "--api-key",
                "test-key",
                "--device",
                "cpu",
                "--model-cache",
                "cache",
                "--allow-remote",
            ]);
            if command.is_none() {
                args.extend(["--preview=full", "needle"]);
            }
            let plan = Cli::try_parse_from(args)
                .expect("parse")
                .into_plan(cwd.clone())
                .expect("plan");
            let value = match plan {
                CliPlan::Query {
                    request, output, ..
                } => {
                    assert_eq!(output.preview, super::PreviewMode::Full);
                    serde_json::to_value(request).expect("serialize query")
                }
                CliPlan::Index {
                    operation: IndexOperation::Build(request),
                    ..
                } => {
                    assert!(request.embedding.is_none());
                    serde_json::to_value(request).expect("serialize index")
                }
                _ => panic!("expected executable request"),
            };
            assert_eq!(value["api_key"], "test-key");
            assert_eq!(value["device"], "cpu");
            assert_eq!(value["allow_remote"], true);
            assert_eq!(value["model_cache"], serde_json::json!(cwd.join("cache")));
        }
    }

    #[test]
    fn refresh_plans_preserve_server_wait_and_background() {
        use zg_engine::api::context::options::RefreshPolicy;
        for (flag, expected) in [
            ("wait", RefreshPolicy::Wait),
            ("background", RefreshPolicy::Background),
            ("off", RefreshPolicy::Off),
        ] {
            let plan = Cli::try_parse_from(["zg", "--mode", "server", "--refresh", flag, "needle"])
                .expect("parse")
                .into_plan(std::env::temp_dir())
                .expect("plan");
            let CliPlan::Query { request, .. } = plan else {
                panic!("query")
            };
            assert_eq!(request.refresh, Some(expected));
        }
    }

    #[test]
    fn indexed_filters_keep_mixed_glob_order_and_parse_engine_formats() {
        let CliPlan::Query { request, .. } = Cli::try_parse_from([
            "zg",
            "needle",
            "--iglob",
            "*.RS",
            "-g",
            "!test.rs",
            "-g",
            " notes/** ",
            "--type",
            "rust",
            "--category",
            "code",
        ])
        .expect("valid test fixture")
        .into_plan(PathBuf::from("/workspace"))
        .expect("valid test fixture") else {
            panic!("query");
        };
        assert_eq!(
            request
                .filter
                .globs
                .iter()
                .map(|rule| (rule.pattern.as_str(), rule.case_insensitive))
                .collect::<Vec<_>>(),
            [("*.RS", true), ("!test.rs", false), (" notes/** ", false)]
        );
        assert_eq!(request.filter.included_formats[0].as_str(), "rust");
        assert_eq!(request.filter.categories[0].as_str(), "code");
        assert!(request.globs.is_empty() && request.file_types.is_empty());
    }

    #[test]
    fn index_rejects_query_category_options() {
        for (option, value) in [("--category", "code"), ("--category-not", "code")] {
            assert!(
                Cli::try_parse_from(["zg", "--index", option, value]).is_err(),
                "index must reject query option {option}"
            );
        }
    }

    #[test]
    fn index_type_filters_use_query_formats_in_direct_and_server_requests() {
        for (mode, expected_mode) in [
            ("direct", super::ClientMode::Direct),
            ("server", super::ClientMode::Server),
        ] {
            let CliPlan::Index {
                mode: actual_mode,
                operation: IndexOperation::Build(request),
                ..
            } = Cli::try_parse_from([
                "zg",
                "--index",
                "--mode",
                mode,
                "-t",
                "rust",
                "--type=typescript",
                "-T",
                "json",
                "--type-not=markdown",
                "-g",
                "src/**",
            ])
            .expect("index type arguments")
            .into_plan(std::env::temp_dir())
            .expect("index plan")
            else {
                panic!("index build");
            };
            assert_eq!(actual_mode, expected_mode);
            assert_eq!(
                request.scan.included_formats,
                Some(vec![FileFormat::Rust, FileFormat::TypeScript])
            );
            assert_eq!(
                request.scan.excluded_formats,
                Some(vec![FileFormat::Json, FileFormat::Markdown])
            );
            assert_eq!(request.scan.globs, Some(vec!["src/**".into()]));
            let wire = serde_json::to_value(&request).expect("serialize index request");
            assert_eq!(
                wire["scan"]["included_formats"],
                serde_json::json!(["rust", "typescript"])
            );
            assert_eq!(
                wire["scan"]["excluded_formats"],
                serde_json::json!(["json", "markdown"])
            );
            let restored: zg_engine::api::index::IndexOptions =
                serde_json::from_value(wire).expect("deserialize index request");
            assert_eq!(restored.scan, request.scan);
        }
    }

    #[test]
    fn index_type_filters_preserve_omission_and_reject_unknown_formats_and_drop() {
        let CliPlan::Index {
            operation: IndexOperation::Build(request),
            ..
        } = Cli::try_parse_from(["zg", "--index"])
            .expect("index arguments")
            .into_plan(std::env::temp_dir())
            .expect("index plan")
        else {
            panic!("index build");
        };
        assert_eq!(request.scan.included_formats, None);
        assert_eq!(request.scan.excluded_formats, None);
        let wire = serde_json::to_value(request).expect("serialize index request");
        assert!(wire["scan"].get("included_formats").is_none());
        assert!(wire["scan"].get("excluded_formats").is_none());

        for option in ["-t", "--type", "-T", "--type-not"] {
            assert!(matches!(
                Cli::try_parse_from(["zg", "--index", option, "not-a-format"])
                    .expect("index type syntax")
                    .into_plan(std::env::temp_dir()),
                Err(super::CliError::InvalidFileFormat(_))
            ));
            assert!(matches!(
                Cli::try_parse_from(["zg", "--index", "--drop", option, "rust"])
                    .expect("index drop syntax")
                    .into_plan(std::env::temp_dir()),
                Err(super::CliError::DropWithIndexOptions)
            ));
        }
    }

    #[test]
    fn modification_bounds_belong_to_the_selected_query_mode() {
        for rg in [false, true] {
            let mut args = vec![
                "zg",
                "--modified-after",
                "1000",
                "--modified-before",
                "2000",
            ];
            if rg {
                args.push("--rg");
            }
            args.push("needle");
            let CliPlan::Query { request, .. } = Cli::try_parse_from(args)
                .expect("query syntax")
                .into_plan(PathBuf::from("/workspace"))
                .expect("query plan")
            else {
                panic!("query");
            };
            if rg {
                assert_eq!(request.filter, QueryFilter::default());
                assert_eq!(request.rg_options.modified_after_epoch_ms, Some(1000));
                assert_eq!(request.rg_options.modified_before_epoch_ms, Some(2000));
            } else {
                assert_eq!(request.filter.modified_after_epoch_ms, Some(1000));
                assert_eq!(request.filter.modified_before_epoch_ms, Some(2000));
                assert_eq!(request.rg_options.modified_after_epoch_ms, None);
                assert_eq!(request.rg_options.modified_before_epoch_ms, None);
            }
        }
    }

    #[test]
    fn nested_git_is_an_index_only_option_with_explicit_false_and_omission() {
        let cases: &[(&[&str], Option<bool>)] = &[
            (&[], None),
            (&["--nested-git"], Some(true)),
            (&["--nested-git=false"], Some(false)),
        ];
        for (flags, expected) in cases {
            let args = ["zg", "--index"].into_iter().chain(flags.iter().copied());
            let CliPlan::Index {
                operation: IndexOperation::Build(request),
                ..
            } = Cli::try_parse_from(args)
                .expect("index arguments")
                .into_plan(PathBuf::from("/workspace"))
                .expect("index plan")
            else {
                panic!("index");
            };
            assert_eq!(request.scan.nested_git, *expected);
        }
        for args in [
            vec!["zg", "needle", "--nested-git"],
            vec!["zg", "--rg", "needle", "--nested-git=false"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args)
                    .expect("query syntax")
                    .into_plan(PathBuf::from("/workspace")),
                Err(super::CliError::NestedGitRequiresIndex)
            ));
        }
    }

    #[test]
    fn index_scan_flags_distinguish_false_from_omission() {
        for (ignore_args, expected) in [
            (vec![], None),
            (vec!["--no-ignore"], Some(false)),
            (vec!["--no-ignore=false"], Some(true)),
        ] {
            let mut args = vec!["zg", "--index", "--hidden=false", "--follow=false"];
            args.extend(ignore_args);
            let CliPlan::Index {
                operation: IndexOperation::Build(request),
                ..
            } = Cli::try_parse_from(args)
                .expect("valid test fixture")
                .into_plan(PathBuf::from("/workspace"))
                .expect("valid test fixture")
            else {
                panic!("index");
            };
            assert_eq!(request.scan.include_hidden, Some(false));
            assert_eq!(request.scan.follow_symlinks, Some(false));
            assert_eq!(request.scan.use_default_ignores, expected);
            assert_eq!(request.scan.globs, None);
            assert_eq!(request.scan.ignore_files, None);
            assert_eq!(request.scan.max_depth, None);
        }
    }

    #[test]
    fn indexed_query_rejects_scan_options_and_unknown_formats() {
        for options in [["--hidden", "needle"], ["--type", "not-a-format"]] {
            assert!(
                Cli::try_parse_from(["zg", "needle", options[0], options[1]])
                    .expect("valid test fixture")
                    .into_plan(PathBuf::from("/workspace"))
                    .is_err()
            );
        }
    }

    #[test]
    fn config_builds_an_executable_plan() {
        let plan = Cli::try_parse_from([
            "zg",
            "--config",
            "model",
            "set",
            "local/potion-code-16m-v2",
            "--default",
        ])
        .expect("parse")
        .into_plan(std::env::temp_dir());
        assert!(
            plan.is_ok(),
            "config must have an executable handler: {plan:?}"
        );
    }

    #[test]
    fn refresh_policy_preserves_mode_defaults_and_explicit_wait() {
        use zg_engine::api::context::options::RefreshPolicy;
        let current_dir = std::env::current_dir().expect("current directory should resolve");
        for (mode, flag, expected) in [
            ("server", None, RefreshPolicy::Background),
            ("auto", None, RefreshPolicy::Background),
            ("direct", None, RefreshPolicy::Off),
            ("direct", Some("background"), RefreshPolicy::Off),
            ("direct", Some("wait"), RefreshPolicy::Wait),
            ("server", Some("wait"), RefreshPolicy::Wait),
            ("server", Some("off"), RefreshPolicy::Off),
        ] {
            let mut args = vec!["zg", "example", "--mode", mode];
            if let Some(flag) = flag {
                args.extend(["--refresh", flag]);
            }
            let CliPlan::Query { request, .. } = Cli::try_parse_from(args)
                .expect("parse")
                .into_plan(current_dir.clone())
                .expect("plan")
            else {
                panic!("query")
            };
            assert_eq!(request.refresh, Some(expected));
        }
    }

    #[test]
    fn index_accepts_one_default_and_one_override_per_collection() {
        for models in [
            ["one", "two"],
            ["text=one", "text=default"],
            ["image=one", "image=off"],
            ["one", "code=two"],
            ["one", "text=off"],
            ["one", "text="],
            ["one", "image="],
        ] {
            let cli = Cli::try_parse_from([
                "zg",
                "--index",
                "--embedding",
                models[0],
                "--embedding",
                models[1],
            ])
            .expect("parse");
            assert!(cli.into_plan(PathBuf::from("/workspace")).is_err());
        }
        for args in [
            vec!["zg", "--index", "--embedding-route", "text=one"],
            vec!["zg", "--config", "model", "set", "one", "--content", "text"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        let CliPlan::Index {
            operation: IndexOperation::Build(request),
            ..
        } = Cli::try_parse_from([
            "zg",
            "--index",
            "--embedding",
            "local/potion-code-16m-v2",
            "--embedding",
            "text=local/bekko-256-int8",
            "--embedding",
            "image=qwen/qwen3-vl-embedding",
            "--device",
            "cpu",
        ])
        .expect("parse models")
        .into_plan(PathBuf::from("/workspace"))
        .expect("text and image model plan")
        else {
            panic!("index");
        };
        assert_eq!(
            request.text_embedding.as_deref(),
            Some("local/bekko-256-int8")
        );
        assert_eq!(
            request.image_embedding.as_deref(),
            Some("qwen/qwen3-vl-embedding")
        );
        let model = request.embedding.expect("selected model");
        assert_eq!(model.reference, "local/potion-code-16m-v2");
        assert_eq!(model.device, super::Device::Cpu);
    }

    #[test]
    fn cli_glob_list_replaces_saved_insensitive_rules() {
        let rules = vec![
            super::GlobRule::from("secret/**"),
            super::GlobRule {
                pattern: "*.MD".to_owned(),
                case_insensitive: true,
            },
        ];
        let args = super::ScanArgs {
            glob_rules: rules.clone(),
            ..Default::default()
        };
        let scan = zg_engine::api::index::options::ScanRulesUpdate {
            globs: Some(vec![super::GlobRule {
                pattern: "!secret/**".to_owned(),
                case_insensitive: true,
            }]),
            ..Default::default()
        }
        .apply(&zg_engine::api::index::options::ScanRules::default())
        .expect("saved scan rules");
        let scan = args.update().apply(&scan).expect("updated scan rules");
        assert_eq!(scan.globs(), rules);
    }

    #[test]
    fn embedding_concurrency_is_forwarded_in_all_index_modes() {
        for mode in ["direct", "server", "auto"] {
            for value in [1, 4, usize::MAX] {
                let number = value.to_string();
                let inline = format!("--embedding-concurrency={value}");
                for options in [
                    vec!["--index", "--embedding-concurrency", &number],
                    vec!["--embedding-concurrency", &number, "--index"],
                    vec!["--index", &inline],
                    vec![&inline, "--index"],
                ] {
                    let cli =
                        Cli::try_parse_from(["zg", "--mode", mode].into_iter().chain(options))
                            .expect("index override");
                    let current_dir = std::env::current_dir().expect("working directory");
                    let CliPlan::Index {
                        operation: IndexOperation::Build(request),
                        ..
                    } = cli.into_plan(current_dir).expect("index plan")
                    else {
                        panic!("index")
                    };
                    assert_eq!(request.embedding_concurrency, Some(value));
                }
            }
        }
    }

    #[test]
    fn fts_index_options_preserve_empty_overrides_in_all_modes() {
        for mode in ["direct", "server", "auto"] {
            let cli = Cli::try_parse_from([
                "zg",
                "--fts-tokenizer",
                "native-tokenizer",
                "--index",
                "--no-auto-code-filter",
                "--mode",
                mode,
                "--fts-filter",
                "",
                "--fts-extra-params",
                "{}",
            ])
            .expect("FTS arguments before and after index");
            let CliPlan::Index {
                operation: IndexOperation::Build(request),
                ..
            } = cli
                .into_plan(std::env::current_dir().expect("working directory"))
                .expect("plan")
            else {
                panic!("index");
            };
            assert_eq!(
                serde_json::to_value(&request.fts).expect("FTS update"),
                serde_json::json!({"tokenizer":"native-tokenizer","filters":[],"extraParams":{}})
            );
            assert_eq!(request.auto_code_filter, Some(false));
        }
        for flags in [vec!["--fts-filter", ""], vec!["--no-auto-code-filter"]] {
            let cli = Cli::try_parse_from([vec!["zg", "--index", "--drop"], flags].concat())
                .expect("drop syntax");
            assert!(
                cli.into_plan(std::env::current_dir().expect("working directory"))
                    .is_err()
            );
        }
        for query in [vec!["query"], vec!["--rg", "query"]] {
            for (option, value) in [
                ("--fts-lang", "ru"),
                ("--fts-tokenizer", "standard"),
                ("--fts-filter", ""),
                ("--fts-extra-params", "{}"),
            ] {
                let error =
                    Cli::try_parse_from([vec!["zg"], query.clone(), vec![option, value]].concat())
                        .expect("query arguments")
                        .into_plan(std::env::current_dir().expect("working directory"))
                        .expect_err("index options cannot change query analysis");
                assert!(error.to_string().contains(option), "{error}");
            }
        }
    }

    #[test]
    fn fts_language_arguments_keep_names_until_plan_resolution_and_reject_drop() {
        let cli = Cli::try_parse_from([
            "zg",
            "--fts-lang",
            "ru-docs",
            "--index",
            "--fts-filter",
            "lowercase",
        ])
        .expect("preset before management action");
        let Some(CommandLine::Index(args)) = cli.command else {
            panic!("index");
        };
        assert_eq!(args.fts.lang.as_deref(), Some("ru-docs"));
        assert_eq!(args.fts.filters.as_deref(), Some("lowercase"));
        let cli = Cli::try_parse_from(["zg", "--index", "--drop", "--fts-lang", "unknown"])
            .expect("drop syntax");
        assert!(matches!(
            cli.into_plan(std::env::current_dir().expect("working directory")),
            Err(CliError::DropWithIndexOptions)
        ));
        let cli = Cli::try_parse_from(["zg", "--config", "fts", "langs"]).expect("list presets");
        assert!(matches!(
            cli.command,
            Some(CommandLine::Config(ConfigArgs {
                action: ConfigAction::Fts {
                    action: FtsAction::Langs
                }
            }))
        ));
    }

    #[test]
    fn embedding_concurrency_reports_index_scope_before_parsing_its_value() {
        for command in [
            vec![],
            vec!["query"],
            vec!["--query"],
            vec!["--vector", "needle"],
            vec!["--refresh", "wait", "needle"],
            vec!["--rg", "needle"],
            vec!["--status"],
            vec!["--server", "on"],
            vec!["--config", "model", "set"],
            vec!["--auth", "status"],
            vec!["--install"],
            vec!["--uninstall"],
        ] {
            for option in [
                vec!["--embedding-concurrency", "4"],
                vec!["--embedding-concurrency=4"],
                vec!["--embedding-concurrency"],
                vec!["--embedding-concurrency", "invalid"],
            ] {
                let args = [vec!["zg"], command.clone(), option].concat();
                let error = Cli::try_parse_from(args.clone()).expect_err("index-only option");
                assert_eq!(
                    error.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}"
                );
                assert!(
                    error
                        .to_string()
                        .contains("--embedding-concurrency can only be used with zg --index"),
                    "{args:?}: {error}"
                );
            }
        }
    }

    #[test]
    fn embedding_concurrency_rejects_invalid_index_values() {
        for value in ["0", "-1", "1.5", "invalid", "999999999999999999999999999"] {
            for option in [
                vec!["--embedding-concurrency".to_owned(), value.to_owned()],
                vec![format!("--embedding-concurrency={value}")],
            ] {
                assert!(
                    Cli::try_parse_from(
                        ["zg".to_owned(), "--index".to_owned()]
                            .into_iter()
                            .chain(option)
                    )
                    .is_err(),
                    "{value}"
                );
            }
        }
        assert!(Cli::try_parse_from(["zg", "--index", "--embedding-concurrency"]).is_err());
    }

    #[test]
    fn old_index_concurrency_spelling_is_an_unknown_option() {
        for command in ["--index", "--status"] {
            for option in [
                "--index-embedding-concurrency",
                "--index-embedding-concurrency=4",
            ] {
                let error =
                    Cli::try_parse_from(["zg", command, option]).expect_err("unknown option");
                assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
            }
        }
        for command in [vec!["query"], vec!["--rg", "query"]] {
            for option in [
                "--index-embedding-concurrency",
                "--index-embedding-concurrency=4",
            ] {
                let args = [vec!["zg"], command.clone(), vec![option]].concat();
                let error = Cli::try_parse_from(args)
                    .expect("query arguments")
                    .into_plan(PathBuf::from("/workspace"))
                    .expect_err("unknown query option");
                let message = error.to_string();
                assert!(message.contains(option), "{message}");
                assert!(
                    message.starts_with("unknown option:")
                        || message.starts_with("unsupported --rg option:"),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn embedding_concurrency_spelling_is_allowed_as_literal_search_text() {
        for option in ["--embedding-concurrency", "--index-embedding-concurrency"] {
            assert!(Cli::try_parse_from(["zg", "--", option]).is_ok());
            assert!(Cli::try_parse_from(["zg", "--rg", "-e", option]).is_ok());
        }
    }

    #[test]
    fn graph_indexing_preserves_explicit_values_and_omission() {
        for (flags, expected) in [
            (vec![], None),
            (vec!["--graph"], Some(true)),
            (vec!["--graph=true"], Some(true)),
            (vec!["--graph=false"], Some(false)),
        ] {
            let cli = Cli::try_parse_from(["zg", "--index"].into_iter().chain(flags))
                .expect("graph setting");
            let CliPlan::Index {
                operation: IndexOperation::Build(options),
                ..
            } = cli.into_plan(std::env::temp_dir()).expect("index plan")
            else {
                panic!("index");
            };
            assert_eq!(options.graph_indexing, expected);
        }
        let cli = Cli::try_parse_from(["zg", "--index", "--drop", "--graph=false"])
            .expect("argument shape");
        assert!(cli.into_plan(std::env::temp_dir()).is_err());
    }

    #[test]
    fn parses_index_options_into_engine_request() {
        let cli = Cli::try_parse_from([
            "zg",
            "--index",
            "repo",
            "--mode",
            "server",
            "--embedding",
            "local/potion-code-16m-v2",
            "--device",
            "CPU",
            "--model-cache",
            "/models",
            "--embedding-concurrency",
            "4",
            "-g",
            "src/**",
            "--max-filesize",
            "2M",
        ])
        .expect("CLI should parse");
        let CliPlan::Index {
            operation: IndexOperation::Build(request),
            ..
        } = cli.into_plan(PathBuf::from("/workspace")).expect("plan")
        else {
            panic!("index build")
        };
        assert_eq!(request.root, Some(PathBuf::from("/workspace/repo")));
        assert_eq!(request.embedding_concurrency, Some(4));
        assert_eq!(
            request.scan.globs.as_ref().expect("valid test fixture")[0].pattern,
            "src/**"
        );
        assert_eq!(
            request.scan.max_file_size_bytes,
            Some(Some(2 * 1024 * 1024))
        );
    }

    #[test]
    fn index_is_addressed_by_root_and_rejects_obsolete_names() {
        let CliPlan::Index {
            operation: IndexOperation::Build(request),
            ..
        } = Cli::try_parse_from(["zg", "--index", "repo"])
            .expect("CLI should parse")
            .into_plan(PathBuf::from("/workspace"))
            .expect("index plan")
        else {
            panic!("index build");
        };
        assert_eq!(request.root, Some(PathBuf::from("/workspace/repo")));
        assert!(Cli::try_parse_from(["zg", "--index", "repo", "--name", "docs"]).is_err());
    }

    #[test]
    fn image_queries_resolve_the_input_on_the_caller_and_preserve_target_filters() {
        for mode in ["direct", "server"] {
            let CliPlan::Query {
                request,
                path_lookup,
                ..
            } = plan(&[
                "zg",
                "--input",
                "photos/bike.png",
                "--mode",
                mode,
                "--kind",
                "image",
                "-g",
                "*.jpg",
            ])
            else {
                panic!("image query plan");
            };
            assert!(!path_lookup);
            assert_eq!(
                request.query_image,
                Some(super::QueryImage::Path {
                    path: std::env::temp_dir().join("photos/bike.png"),
                })
            );
            assert_eq!(request.target_kinds, [super::CollectionKind::Image]);
            assert_eq!(request.filter.globs[0].pattern, "*.jpg");
        }
        let CliPlan::Query { request, .. } = plan(&["zg", "--input=bike.png"]) else {
            panic!("image query plan");
        };
        assert!(request.query_image.is_some());
        assert!(request.target_kinds.is_empty());

        let CliPlan::Query {
            request,
            path_lookup,
            ..
        } = plan(&["zg", "bike.png"])
        else {
            panic!("path lookup plan");
        };
        assert!(request.query_image.is_none());
        assert!(path_lookup);
    }

    #[test]
    fn index_distinguishes_default_model_from_collection_updates() {
        let parse = |model| {
            let CliPlan::Index {
                operation: IndexOperation::Build(request),
                ..
            } = plan(&["zg", "--index", "--embedding", model])
            else {
                panic!("index plan");
            };
            request
        };
        let default = parse("qwen/qwen3-vl-embedding");
        assert_eq!(
            default.embedding.expect("default").reference,
            "qwen/qwen3-vl-embedding"
        );
        assert!(default.text_embedding.is_none());
        assert!(default.image_embedding.is_none());

        let text = parse("text=qwen/qwen3-vl-embedding");
        assert!(text.embedding.is_none());
        assert_eq!(
            text.text_embedding.as_deref(),
            Some("qwen/qwen3-vl-embedding")
        );
        assert!(text.image_embedding.is_none());
        assert_eq!(
            parse("text=default").text_embedding.as_deref(),
            Some("default")
        );
        assert_eq!(
            parse("image=default").image_embedding.as_deref(),
            Some("default")
        );
        assert_eq!(parse("image=off").image_embedding.as_deref(), Some("off"));
    }

    #[test]
    fn code_is_a_category_in_the_text_collection() {
        let CliPlan::Query { request, .. } =
            plan(&["zg", "--kind", "text", "--category", "code", "search terms"])
        else {
            panic!("text query");
        };
        assert_eq!(request.target_kinds, [super::CollectionKind::Text]);
        assert_eq!(request.filter.categories, [super::FileCategory::Code]);
        assert!(Cli::try_parse_from(["zg", "--kind", "code", "search terms"]).is_err());
    }

    #[test]
    fn image_input_rejects_text_routes_and_text_only_modes() {
        for args in [
            vec!["--input", "sample.png", "words"],
            vec!["--fts", "words", "--input", "sample.png"],
            vec!["--vector", "words", "--input", "sample.png"],
            vec!["--hybrid", "words", "--input", "sample.png"],
            vec!["--input", "sample.png", "--rg"],
            vec!["--input", "sample.png", "--fuse"],
            vec!["--input", "sample.png", "--prefer-symbol"],
        ] {
            let error = Cli::try_parse_from(std::iter::once("zg").chain(args.iter().copied()))
                .expect("valid flags")
                .into_plan(std::env::temp_dir())
                .expect_err("conflicting image flags");
            assert!(matches!(error, super::CliError::InputWithQuery), "{args:?}");
        }
    }

    #[test]
    fn parses_indexed_query_routes_and_filters() {
        let cli = Cli::try_parse_from([
            "zg",
            "--trace",
            "--limit",
            "7",
            "--hybrid",
            "zero",
            "--fts",
            "one",
            "--vector",
            "two",
            "--symbol-type",
            "class",
            "query text",
        ])
        .expect("CLI should parse");
        let CliPlan::Query {
            request, output, ..
        } = cli
            .into_plan(PathBuf::from("/workspace"))
            .expect("query plan")
        else {
            panic!("query")
        };
        assert_eq!(request.queries, ["query text", "zero"]);
        assert_eq!(request.routes.len(), 2);
        assert_eq!(request.limit, Some(7));
        assert_eq!(output.preview, super::PreviewMode::Short);
        assert!(output.trace);
    }

    #[test]
    fn parses_all_symbol_type_filters() {
        let types = [
            "alias",
            "class",
            "enum",
            "function",
            "interface",
            "module",
            "value",
        ];
        let mut args = vec!["zg", "needle"];
        for symbol_type in types {
            args.extend(["--symbol-type", symbol_type]);
        }
        let CliPlan::Query { request, .. } = Cli::try_parse_from(args)
            .expect("all symbol types should parse")
            .into_plan(PathBuf::from("/workspace"))
            .expect("query plan")
        else {
            panic!("query")
        };
        assert_eq!(
            serde_json::json!(request.filter.symbol_types),
            serde_json::json!(types)
        );
    }

    #[test]
    fn positional_words_form_one_query_in_every_client_mode() {
        for mode in ["direct", "server", "auto"] {
            for (words, expected, warns) in [
                (
                    vec!["connection", "pool", "timeout"],
                    "connection pool timeout",
                    false,
                ),
                (
                    vec!["connection pool timeout"],
                    "connection pool timeout",
                    false,
                ),
                (
                    vec!["connection pool", "timeout"],
                    "connection pool timeout",
                    true,
                ),
                (
                    vec!["connection pool", "socket timeout"],
                    "connection pool socket timeout",
                    true,
                ),
                (
                    vec!["connection", "pool timeout"],
                    "connection pool timeout",
                    true,
                ),
                (
                    vec!["", " connection ", " ", "pool", "timeout "],
                    "connection pool timeout",
                    false,
                ),
                (
                    vec![" connection  pool ", " timeout "],
                    "connection  pool timeout",
                    true,
                ),
                (vec!["连接\t池", "超时"], "连接\t池 超时", true),
                (vec!["连接\u{3000}池", "超时"], "连接\u{3000}池 超时", true),
                (vec!["", "connection pool", " "], "connection pool", false),
            ] {
                let mut arguments = vec!["zg", "--mode", mode];
                arguments.extend(words);
                let cli = Cli::try_parse_from(arguments).expect("query syntax");
                let warning = cli.positional_query_warning();
                assert_eq!(warning.is_some(), warns, "{expected}");
                if let Some(warning) = warning {
                    assert!(warning.contains(&format!("{expected:?}")), "{warning}");
                    assert!(
                        warning.contains(
                            "zg --hybrid \"connection pool\" --hybrid \"socket timeout\""
                        ),
                        "{warning}"
                    );
                }
                let CliPlan::Query { request, .. } =
                    cli.into_plan(std::env::temp_dir()).expect("query plan")
                else {
                    panic!("query")
                };
                assert_eq!(request.queries, [expected]);
            }
        }
    }

    #[test]
    fn positional_merge_preserves_explicit_routes_options_and_literal_separator() {
        let CliPlan::Query { request, .. } = plan(&[
            "zg",
            "connection",
            "--hybrid",
            "first query",
            "pool",
            "--limit=3",
            "--hybrid=second query",
            "--fts",
            "exact phrase",
            "--fts=another phrase",
            "--vector",
            "semantic intent",
            "--vector=another intent",
            "--fuse",
            "--",
            "--timeout",
            "literal words",
        ]) else {
            panic!("query")
        };
        assert_eq!(
            request.queries,
            [
                "connection pool --timeout literal words",
                "first query",
                "second query"
            ]
        );
        assert_eq!(request.limit, Some(3));
        assert!(request.fuse);
        assert_eq!(
            request
                .routes
                .iter()
                .map(|route| (route.mode, route.query.as_str()))
                .collect::<Vec<_>>(),
            [
                (super::ContextRouteMode::Fts, "exact phrase"),
                (super::ContextRouteMode::Fts, "another phrase"),
                (super::ContextRouteMode::Vector, "semantic intent"),
                (super::ContextRouteMode::Vector, "another intent"),
            ]
        );
    }

    #[test]
    fn explicit_queries_and_non_query_arguments_do_not_trigger_merge_warning() {
        for arguments in [
            vec![
                "zg",
                "--hybrid",
                "connection pool",
                "--hybrid",
                "socket timeout",
            ],
            vec![
                "zg",
                "--fts",
                "connection pool",
                "--vector",
                "socket timeout",
            ],
            vec!["zg", "connection", "--hybrid", "socket timeout"],
            vec!["zg", "connection", "pool", "--glob", "path with spaces/**"],
            vec!["zg", "--rg", "connection pool", "path with spaces"],
            vec!["zg", "--help", "search"],
            vec!["zg", "--index", "path with spaces"],
        ] {
            let cli = Cli::try_parse_from(arguments).expect("syntax");
            assert!(cli.positional_query_warning().is_none());
        }
        let CliPlan::Query { request, .. } = plan(&[
            "zg",
            "",
            " ",
            "--hybrid",
            "connection pool",
            "--hybrid",
            "socket timeout",
        ]) else {
            panic!("query")
        };
        assert_eq!(request.queries, ["connection pool", "socket timeout"]);
        let error = Cli::try_parse_from(["zg", "--mode", "direct", "", " "])
            .expect("empty query syntax")
            .into_plan(std::env::temp_dir())
            .expect_err("empty query rejected");
        assert!(matches!(error, super::CliError::MissingQuery));
    }

    #[test]
    fn query_options_can_follow_positionals_like_typescript() {
        let cli = Cli::try_parse_from(["zg", "query text", "--limit", "3", "--fts=exact"])
            .expect("option-anywhere syntax should parse");
        let CliPlan::Query { request, .. } = cli
            .into_plan(PathBuf::from("/workspace"))
            .expect("query plan")
        else {
            panic!("query")
        };
        assert_eq!(request.queries, ["query text"]);
        assert_eq!(request.limit, Some(3));
        assert_eq!(request.routes.len(), 1);

        let removed = Cli::try_parse_from(["zg", "--json", "query"])
            .expect("shape validation follows syntax parsing")
            .into_plan(PathBuf::from("/workspace"));
        assert!(removed.is_err());
    }

    #[test]
    fn parses_managed_rg_short_groups() {
        let cli = Cli::try_parse_from([
            "zg",
            "--rg",
            "-nHFiwSsuvxUL",
            "-einline",
            "-g*.js",
            "-tts",
            "-T",
            "json",
            "-A2",
            "-B",
            "3",
            "-C4",
            "needle",
        ])
        .expect("CLI should collect rg args");
        let CliPlan::Query { request, .. } =
            cli.into_plan(PathBuf::from("/workspace")).expect("rg plan")
        else {
            panic!("query")
        };
        assert!(request.rg);
        assert_eq!(request.queries, ["inline"]);
        assert_eq!(request.rg_options.before_context, 4);
        assert_eq!(request.rg_options.after_context, 4);
        assert!(request.follow);
    }

    #[test]
    fn typescript_size_and_time_forms() {
        assert_eq!(parse_byte_size("0").expect("size"), 0);
        assert_eq!(parse_byte_size("2M").expect("size"), 2 * 1024 * 1024);
        assert_eq!(
            parse_modified_time("1700000000000").expect("epoch"),
            1_700_000_000_000
        );
        assert!(parse_modified_time("2026-13-40").is_err());
    }
}

use std::io::Write;

use thiserror::Error;

#[derive(Debug, Error)]
#[error("Unknown help topic: {0}")]
pub struct HelpTopicError(String);

/// Returns the stable CLI help text for a command or topic.
///
/// # Errors
///
/// Returns an error when `topic` is not part of the public help surface.
pub fn help_text(topic: Option<&str>) -> Result<String, HelpTopicError> {
    let text = match topic {
        None => return Ok(main_help()),
        Some("search") => SEARCH_HELP,
        Some("find-definition") => DEFINITION_HELP,
        Some("callers" | "callees") => RELATIONSHIP_HELP,
        Some("index") => INDEX_HELP,
        Some("status") => STATUS_HELP,
        Some("config") => CONFIG_HELP,
        Some("auth") => AUTH_HELP,
        Some("server") => SERVER_HELP,
        Some("install") => INSTALL_HELP,
        Some("uninstall") => UNINSTALL_HELP,
        Some("help") => HELP_HELP,
        Some("models") => MODELS_HELP,
        Some("file-types") => FILE_TYPES_HELP,
        Some("environment" | "env") => ENVIRONMENT_HELP,
        Some("version") => VERSION_HELP,
        Some(topic) => return Err(HelpTopicError(topic.to_owned())),
    };
    Ok(text.to_owned())
}

/// Prints the stable CLI help text.
///
/// # Errors
///
/// Returns an error when `topic` is not part of the public help surface or
/// stdout fails for a reason other than a closed pipe.
pub fn print_help(topic: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    writeln!(crate::stdout(), "{}", help_text(topic)?)?;
    Ok(())
}

fn main_help() -> String {
    format!(
        "zvec-grep {}\n\n{MAIN_HELP_BODY}",
        env!("CARGO_PKG_VERSION")
    )
}

const MAIN_HELP_BODY: &str = r#"Usage:
  zg <query> [options]
  zg --input <path> [options]
  zg --<management-command> [options]

Search:
  <query>        Search indexed context (no command prefix)
  --input        Search with an image file
  --rg           Run embedded ripgrep on working files or a Git revision

Relationships:
  --find-definition  Find symbol definitions in the index or source files
  --callers          Show incoming call sites for a symbol
  --callees          Show outgoing call sites for a symbol

Management:
  --index        Build, rebuild, or drop the workspace index
  --status       Show workspace and index status
  --config       Configure provider credentials, embedding models, and FTS defaults
  --auth         Manage Workspace Remote Embedding authorization
  --server       Start, stop, inspect, or run the shared MCP server
  --install      Install agent integrations
  --uninstall    Remove agent integrations
  --help [topic] Show help for search, a management command, or a topic
  --version      Print the installed version

Bare words such as query, index, and help are literal search text.
Positional words are joined into one query; repeat --hybrid for separate queries.
Terminal, redirected, and piped output all default to --preview short.
Use --preview detail for detailed metadata, file grouping, and full previews.

Examples:
  zg "where authentication is validated"
  zg --fts "AuthService"
  zg --rg -F "AuthService" src
  zg --rg --rev HEAD -Fi "AuthService" src
  zg --rg --files src -g '*.ts'
  zg --index --embedding local/potion-code-16m-v2
  zg --status
  zg --auth status
  zg --server on
  zg --config model set local/potion-code-16m-v2 --device metal
  zg --install

Environment:
  ZVEC_GREP_HOME        Runtime and daemon state directory; Workspace indexes default to <root>/.zvec-grep unless --index-dir is set
  ZVEC_GREP_MODE        Default client mode: direct, server, or auto
  ZVEC_GREP_EMBEDDING   Default model for new indexes
  ZVEC_GREP_API_KEY     Embedding provider credential fallback
  ZVEC_GREP_SERVER_URL  MCP server URL used by CLI clients

Run zg --help models or zg --help file-types for supported indexing capabilities.
Run zg --help environment for all variables, scopes, aliases, and precedence.
Run zg --help search or zg --help <topic> for specific help.
Use zg -h/--help for this page and zg -v/--version for the version."#;

const DEFINITION_HELP: &str = r"Usage:
  zg --find-definition <symbol> [root] [-g GLOB] [--iglob GLOB] [--limit N]
                       [--preview none|short|full] [--mode direct|server|auto]

Use name, scope::name, scope.name, or ::name for top-level definitions.
Reads an existing index without graph access or refresh. With no index, uses
embedded grep and parses up to 128 matching code files (2 MiB each).
An incomplete scan is marked. A miss does not prove absence.
Returns up to 10 locations by default (maximum 50) and marks omitted matches.
Narrow with a scope or a workspace-relative glob.
Preview: short (default) shares 24 lines and 3 KiB across up to two definitions.
Use none for signatures only or full for complete entities within 16 KiB total.
Indexed source reflects the stored snapshot.";

const RELATIONSHIP_HELP: &str = r"Usage:
  zg --callers <symbol> [root] [options]
  zg --callees <symbol> [root] [options]

Options:
  -g, --glob <GLOB>                Workspace-relative glob; prefix ! to exclude; repeatable
  --iglob <GLOB>                   Case-insensitive glob; repeatable
  --limit <N>                      Maximum call sites per matching symbol (default: 20, max: 50)
  --color <auto|always|never>       Control ANSI colors (default: auto)
  --mode <direct|server|auto>       Select the execution mode (default: auto)

Globs follow the same ordered rules as ordinary search and filter definitions
and suggestions, not call-site files.
Names may be scope-qualified, such as Class::method. Same-name definitions are
shown separately, with each related definition and its call-site location.
Call-site locations always refer to the caller file, including calls without
symbol metadata. Text line and byte-column numbers are one-based.
A truncation notice indicates additional visible call sites beyond the limit.
Unresolved references are excluded, so empty results do not prove that a relationship is absent.
Output is readable text, shared with MCP text content.
Requires graph indexing enabled with zg --index --graph; add --rebuild for an existing index.
A query does not refresh or build the index.";

const SEARCH_HELP: &str = r#"Usage:
  zg <query> [options]
  zg --hybrid <query> --fts <query> --vector <query> [--fuse]
  zg --input <path> [--kind image]
  zg --rg [rg-options] <pattern> [path...]
  zg --rg --rev <rev> [rg-options] <pattern> [path...]
  zg --rg --files [discovery-options] [path...]

Search routes:
  positional words                  File paths use current files and literal text; other words form one hybrid query
  --hybrid <query>                  Add an explicit hybrid query
  --fts <query>                     Add an exact/lexical query
  --vector <query>                  Add a semantic/vector query
  --input <path>                    Use a PNG, JPEG or static WebP image as the vector query
  --fuse                            Fuse all query groups into one ranked list
  --rg                              Run embedded ripgrep locally

Positional arguments are joined with spaces, even if separately quoted:
  zg connection pool timeout                 One query: connection pool timeout
  zg "connection pool" "timeout"             The same query, with a warning
  zg "connection pool" "socket timeout"      One query, with a warning
  zg --hybrid "connection pool" --hybrid "socket timeout"
                                            Two explicit queries
The warning is written to stderr when multiple nonempty positional arguments
include one with internal whitespace. Shell quote characters are not available.
--hybrid, --fts, and --vector remain separate, repeatable queries.
For example, zg --vector "a red bicycle" --kind image searches indexed images
by description. zg --input bicycle.jpg --kind image searches by visual similarity.
Use --input on its own with optional result filters. A bare bicycle.jpg keeps
the usual path lookup behavior.
Without --kind, searches target every enabled collection that accepts the input.
Images use vector search only. Results from the same model share a ranking.
Different models have separate rankings and each gets its own --limit.
The --rg route keeps its pattern and path arguments separate.
An ordinary single path-shaped query such as auth.ts first matches current file
names without reading contents. If no name matches, current source is searched
literally. A complete miss returns No matches., including with a warm index.
Automatic path lookup prints a warning on stderr; use --hybrid to force
hybrid search. Explicit query routes, trace, refresh, workspace checks and symbol options bypass it.
With --files, every positional argument is an input file or directory; no pattern
is required. Use -g 'auth.ts' to select files by name.

Result options:
  --limit <n>                       Maximum results per group (default: 7)
  --preview <none|short|full|detail> Indexed output detail (default: short)
  --export-media <dir>              Save embedded images and rendered formulas from Word hits
  --color <auto|always|never>       Color output (default: auto)
  --debug                           Print diagnostics to stderr
  --trace                           Include per-hit indexed search trace
  --refresh <background|wait|off>   Refresh policy (defaults: server=background, direct=off)
                                    In direct mode, background warns and falls back to off
  --check-workspace                 Report workspace freshness on stderr (default: off)
                                    Direct scans the workspace. Server uses watcher coverage and index health.
                                    With --refresh off, recent changes may still be buffered by the watcher.
                                    Auto uses the daemon when online and scans directly when offline.
  --mode <direct|server|auto>       Select indexed query transport (default: auto)

Preview modes: none keeps one source line; short uses compact bounded source;
full shows each complete indexed entity; detail adds metadata, outlines, and file grouping.
Full previews do not expand beyond the matched entity.
Word previews show [image:M1] and [formula:M2] at visible anchors. Numbers are
local to the search. --export-media writes each distinct image once and reports
its number and path on stderr. Use zg --media <handle> -o <path> with a signed
MCP handle and --rendition preview (default) or persisted. Existing files are
never overwritten. The section field shows the heading path when available.
The location field identifies the document part and range.
For example, "location: body paragraphs=68-72 page_approx=4" refers to paragraphs
68 through 72 near page 4. Verified pages use page=4.
Image hits show one ranked path per line by default. Supported terminals make
the path clickable. Use --preview detail for image format and byte count.
Multi-query results start each nonempty group with its original query and position.
Plain output uses -- query i/n: text --; colored output adds a dim separator rule.
Auto colors terminal output and leaves pipes plain; NO_COLOR disables auto color.
Use --color always to retain color in pipes, or --color never to disable it.

All preview modes preserve result order, ranks, and matched content.
A result appears in each matching group; only --fuse combines groups.

Embedding runtime:
  --api-key <key>                   Embedding provider API key
  --model-cache <path>              Local model cache directory
  --device <device>                 auto, cpu, metal, vulkan, cuda
  --allow-remote                    Allow Remote Embedding for this command only

Device and model-cache overrides apply to this query and its refresh only;
they do not change saved workspace settings.

File filters:
  -g, --glob <glob>                 Include paths; prefix with ! to exclude; repeatable
  --iglob <glob>                    Case-insensitive path glob; repeatable
  -t, --type <format>               Include an engine format, e.g. rust or markdown
  -T, --type-not <format>           Exclude an engine format; repeatable
  --kind <text|image>               Select a collection. Text includes code. Repeatable
  --category <category>             Include an engine category, e.g. code or document
  --category-not <category>         Exclude a file category; repeatable
  --modified-after <time>           Only files modified after a date or epoch milliseconds
  --modified-before <time>          Only files modified before a date or epoch milliseconds
  --symbol-type <type>              alias, class, enum, function, interface, module, value
  --prefer-symbol                   Prefer exact indexed symbols

Use zg --rg --help for ripgrep's full flag list, including -P (PCRE2),
--json, --count and --files. All client modes run ripgrep locally.
With no path, ripgrep searches piped input or the current directory.
Use -e for a pattern beginning with a dash and -- before literal paths.
For file listings, use -0/--null for NUL separators or --sort path for
sorted output. Recursive discovery skips workspace storage.
Ripgrep treats .git as hidden. Use --hidden to include hidden paths
or -uu to also disable ignore rules.
Exit codes are 0 for matches, 1 for no matches and 2 for errors.

In a Git worktree, use --rev <rev> to search files tracked at a local commit.
Searches start at the current directory. Use paths, globs and file types to
narrow the search. Use --rev with --files to list paths as REV:path.
Use --modified-after and --modified-before for working files only.
Use -m/--max-count to limit matches per file.

Environment:
  ZVEC_GREP_MODE         Default client mode: direct, server, or auto
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda

See zg --help environment for precedence and Server-mode scope."#;

const INDEX_HELP: &str = r"Usage:
  zg --index [root] [options]
  zg --index [root] --rebuild [options]
  zg --index [root] --drop

Index options:
  --index-dir <DIR>                 Save the full workspace storage directory
  --rebuild                         Rebuild the existing index
  --graph[=true|false]               Enable or disable graph indexing; omitted keeps saved setting
  --fts-lang <name>                  Expand an FTS language preset; explicit FTS fields override it
  --fts-tokenizer <name>             Native tokenizer name for this workspace
  --fts-filter <filters>             Ordered comma-separated native filters before auto detection
  --no-auto-code-filter              Skip automatic insertion of the code filter
  --fts-extra-params <json>           JSON object of analysis parameters; {} clears
  --drop                            Permanently remove the workspace index
  --debug                           Print skipped-file diagnostics to stderr
  --mode <direct|server|auto>       Select indexing transport
  --color <auto|always|never>       Color output (default: auto)

Graph indexing defaults to disabled for new indexes. Changing it on an existing
index requires --rebuild, for example: zg --index --rebuild --graph.

Dropping an index runs immediately without a confirmation prompt.

An explicit --index-dir is remembered in the user's config.json. Later commands
and MCP tools only need the workspace root. Index data, locks, and temporary files
stay in that directory. Existing data is not moved: drop the old index before
changing a registered location. Dropping an index also removes its location setting,
including when the original source directory was renamed or deleted.

FTS settings apply to the whole workspace index. Without FTS options or global
FTS defaults, a new workspace uses standard + lowercase with no extra parameters.
Explicit fields override the selected preset and global defaults. Setting only
filters or extra parameters inherits the global tokenizer, which defaults to standard.
Rebuilds of compatible indexes start from the saved analysis.
Initial builds and rebuilds prepend code to the resolved filters in code-dominant
workspaces unless code is already present or --no-auto-code-filter is set.
Use --fts-filter '' --no-auto-code-filter to disable all filters. Refreshes reuse
the saved analysis.
Changing any saved setting requires --rebuild. Supplied filters and
extra parameters replace the complete list/object. Indexing and querying use the
same saved analysis; zg --status reports the effective configuration.

Language presets: zh uses jieba + lowercase; other built-in languages, including
en/de/fr/es/pt/ru, use standard + lowercase and the corresponding stemmer.
List effective presets with zg --config fts langs.
~/.zvec-grep/fts-languages.json can replace or add complete presets. CLI presets
are expanded before direct/server dispatch. Editing mappings does not change
saved analysis; use --rebuild --fts-lang <name> to apply an updated preset.

Embedding options:
  --embedding <model>               Default model for all supported collections
  --embedding text=<model|default>  Override the shared text and code model
  --embedding image=<model|default> Override the image model
  --image[=auto|true|false]         Save the image indexing policy (bare --image means true)
  --api-key <key>                   Embedding provider API key
  --endpoint <url>                  Embedding provider endpoint
  --model-cache <path>              Local model cache directory
  --device <device>                 auto, cpu, metal, vulkan, cuda
  --embedding-concurrency <n>        Embedding execution budget (index only)
  --allow-remote                    Allow Remote Embedding for this command only

Explicit --device and --model-cache values are saved after successful indexing;
omitted options keep their saved values. Changes do not require --rebuild.
Precedence: CLI > Environment > Workspace > Global config > Backend default.

Index embedding concurrency:
  Applies only to index construction and updates, including automatic indexing
  and refresh; query-vector inference keeps its own defaults. The CLI option
  is accepted only with --index and is never saved in workspace settings.
  llama.cpp: C is concurrent contexts on CPU/Metal/CUDA, default 1.
    Direct pools use the operation's C. Server execution across all llama.cpp
    models/devices is capped by ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM (default 1).
    Client C limits its own operation and cannot enlarge Server capacity.
    ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT fixes CPU threads per context in both
    Direct and Server mode. Default:
    max(1, floor(available logical CPUs / 2 / pool capacity)). GPU contexts
    use one CPU helper thread. Server capacity and thread settings require
    restart; client C changes neither. Batch packing is managed internally.
  Transformers/ORT: C controls CPU/CUDA session count in direct mode (default 1),
    capped by available hardware concurrency. Server pools use the startup
    ZVEC_GREP_EMBEDDING_CONCURRENCY value; client C only limits execution within
    the pool. Requests above capacity warn and are capped; omitted C uses capacity.
    ZVEC_GREP_ORT_THREAD_BUDGET configures one global CPU intra-op pool shared by
    all ORT models; defaults to half the available logical threads, rounded up.
    Client C never resizes Server pools or changes their thread configuration.
    Batch and prefetch limits are independent of the client's C.
    Values must be positive; requests above server pool capacity are capped.
  Bekko: CPU batch tasks; defaults to 1, capped at 8.
  Potion/model2vec: concurrent batch tasks; defaults to 2, with an independent
    CPU worker-pool capacity. No cap of 8 is applied.
  Remote: concurrent requests; adaptive scheduling may reduce the limit after
    failures or rate limits. No cap of 8 is applied.
  Precedence: CLI/API override, ZVEC_GREP_EMBEDDING_CONCURRENCY, legacy
    ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM for llama.cpp indexing, then defaults.
  Explicit CLI overrides work without restarting the Server. Environment
    changes require restarting the Server so it inherits the new value.

Scan rules:
  -g, --glob <glob>                 Include paths; prefix with ! to exclude; repeatable
  --iglob <glob>                    Case-insensitive path glob; repeatable
  -t, --type <format>               Include an engine format, e.g. rust or markdown; repeatable
  -T, --type-not <format>           Exclude an engine format; repeatable
  --hidden[=true|false]              Include hidden paths except .git and .zvec-grep
  --no-ignore[=true|false]           Do not apply default or .gitignore rules
  --nested-git[=true|false]          Scan nested Git repositories and submodules
  --ignore-file <path>              Add an explicit ignore file; repeatable
  --max-depth <n>                   Maximum directory depth
  --max-filesize <size>             Maximum bytes or K/M/G/T size
  -L, --follow[=true|false]          Follow symbolic links safely
  --reset-paths                     Clear inherited scanning settings

Type filters use the same file-name rules as indexed queries and intersect
with path globs. Scan rules are saved; omitted options keep their saved values.

When indexing needs to send data, choose to allow once, allow for this workspace,
or cancel. Non-interactive uploads require --allow-remote or a workspace grant.

Workspaces are identified by their root paths; different roots may share a directory name.

Text and code share the text collection. Repeat --embedding to override
either collection. Use text=default or image=default to resume inheritance.
If you omit an override or --image, zg keeps the saved setting.

New indexes use --image=auto. Images get a separate collection when the default
model supports images (e.g. local/embeddinggemma-2 or qwen/qwen3-vl-embedding)
or you specify an image model with --embedding image=<model>.
Use --image to require an image-capable model. Use --image=false to skip
workspace images and clear any saved image model override. You can still use
--input to search text and code with a multimodal text model. To set an image
model after disabling indexing, pass --image=auto or --image with the model.
Adding or removing a collection requires --rebuild.
Remote image embedding sends the image file to the provider. Configure credentials
and endpoints per model when using two different remote models.
For a new index, zg --index uses --embedding, then ZVEC_GREP_EMBEDDING, then
the configured default, then a workspace recommendation: local/potion-code-16m-v2
for code or local/bekko-256-int8 for text. Analysis uses index scan rules and
file sizes capped at 64 KiB per file. Data/configuration and ambiguous formats
do not affect the code/text ratio. Ties or insufficient evidence use Potion Code.
When --embedding is omitted, stderr explains the analysis and selected model.
Interactive searches prompt to select an embedding model before creating a
missing index and display the same workspace analysis. Local and remote models
have separate tabs; the configured preference and recommendation appear before
other downloaded local or configured remote models. Use arrows or Tab to switch,
Enter to confirm, and Esc to exit. Remote models require data authorization.
CLI searches wait for the complete index, including in --mode server.
Non-interactive searches never create an index; run zg --index first.
Model changes require --rebuild. Failed files are recorded; successful files
remain searchable after a rebuild. Rebuilding a compatible index keeps saved
settings unless you override them. After an index version mismatch, run
zg --index --rebuild with the options you want. It uses new-index defaults
for omitted settings.

Environment:
  ZVEC_GREP_MODE         Default client mode: direct, server, or auto
  ZVEC_GREP_EMBEDDING    Default model for new indexes
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda

Index-only embedding concurrency:
  ZVEC_GREP_EMBEDDING_CONCURRENCY  Index/update execution concurrency override
  Applies to automatic indexing and refresh, never query-vector inference.
  Explicit CLI/API index settings take precedence. Invalid values warn and use
  automatic selection. Server mode reads the Server process environment;
  restart the Server after changing it. Overrides are not persisted.

See zg --help environment for precedence and Server-mode scope.";

const STATUS_HELP: &str = r"Usage:
  zg --status [root] [--mode <direct|server|auto>] [--check-ready]

Shows Coverage and Index dir for the nearest workspace.
Text lists the embedding model and FTS settings shared by documents and code.
Image lists its embedding model when image indexing is enabled.
Image also shows the saved policy for --image=true or --image=false.
Coverage includes file counts and any non-ready state. Missing statistics
appear as Unavailable with the current state.

--check-ready preserves the normal output and exits non-zero unless the
Workspace index is ready.

Output:
  --color <auto|always|never>       Color output (default: auto)";

const CONFIG_HELP: &str = r"Usage:
  zg --config provider set <provider> --api-key <key>
  zg --config model set <model> [--endpoint <url> | --device <device>] [--default]
  zg --config fts set [--fts-lang <name>] [--fts-tokenizer <name>] [--fts-filter <filters>] [--fts-extra-params <json>]
  zg --config fts langs

Provider options:
  --api-key <key>                   Default API key for the provider

Model options:
  --endpoint <url>                  Endpoint for a remote embedding model
  --device <device>                 Local device: auto, cpu, metal, vulkan, cuda
  --default                         Use this model for new indexes

Remote models support --endpoint; local models support --device. At least one
model option is required. --default may be used alone or with a runtime option.
The default model applies to text and code, and to images if supported
unless you disable image indexing with zg --index --image=false.
Override individual collections with zg --index --embedding text=<model>
or --embedding image=<model>. Use default as the value to resume inheritance.

FTS options:
  --fts-lang <name>                  Built-in language or user-defined preset; list with fts langs
  --fts-tokenizer <name>             Native tokenizer name for new workspaces
  --fts-filter <filters>             Ordered comma-separated native filter names; empty clears
  --fts-extra-params <json>           Parameter object, e.g. stemmer_lang or cut_mode; {} clears

At least one FTS option is required. Supplied lists and parameter objects replace
the previous value; omitted fields are preserved. FTS defaults apply to new
indexes and rebuilds after a version mismatch. Compatible indexes retain their
analysis. Use zg --index --rebuild with FTS options to change it.
These defaults are saved in ~/.zvec-grep/fts.json (tokenizer, filters, extraParams).
The initial defaults are standard + lowercase. Updating only filters or extra
parameters preserves the configured tokenizer.

Language presets are expanded before explicit FTS fields are applied. zh uses
jieba + lowercase; other built-in languages, including en/de/fr/es/pt/ru, use
standard + lowercase and a language-specific stemmer.
~/.zvec-grep/fts-languages.json can replace or add complete presets.
zg --config fts langs lists effective settings and sources. Mapping edits take
effect on the next explicit --fts-lang selection; saved defaults stay unchanged.

Other global settings are stored in ~/.zvec-grep/config.json.";

const AUTH_HELP: &str = r"Usage:
  zg --auth grant [root] --capability embedding --scope workspace
  zg --auth status [root]
  zg --auth revoke [root]

A workspace grant lets all remote embedding models and endpoints receive
queries, text, code and images, including future watcher updates. This
also applies after changing models or endpoints. Granting sends no data.
Use zg --auth revoke to withdraw permission.

CLI, Server and MCP share authorization.json in the workspace index directory
(.zvec-grep by default). A grant applies to the current username and canonical
workspace root, including on other machines with a matching path and username.
Moving the workspace or changing users requires a new grant.

Use --allow-remote on zg <query> or zg --index to authorize only that command.
API credentials configure a provider but do not grant permission.

Output:
  --color <auto|always|never>       Color output (default: auto)";

const SERVER_HELP: &str = r"Usage:
  zg --server --stdio [--token-file <path>] [--mcp-toolset <agent|full>]
  zg --server on [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset <agent|full>]
  zg --server off [--token-file <path>]
  zg --server status [--check-ready]
  zg --server run [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset <agent|full>]

--stdio is the MCP client bootstrap transport. It safely starts or reuses the
shared daemon, proxies MCP over stdin/stdout, and leaves the daemon running
when the client disconnects.

The server listens on loopback. Authentication is disabled by default; pass a
token file or set ZVEC_GREP_SERVER_TOKEN to require Bearer authentication.
The public MCP endpoint defaults to the agent toolset (indexed search, definitions and callers/callees).
Use --mcp-toolset full, or ZVEC_GREP_MCP_TOOLSET=full, to expose managed rg and
the four index and status tools. The CLI runs zg --rg locally. Index and
status commands can use the daemon's internal administration endpoint.
--check-ready exits non-zero unless the server is ready.

Environment:
  ZVEC_GREP_HOME               Runtime and daemon state directory; Workspace indexes default to <root>/.zvec-grep unless --index-dir is set
  ZVEC_GREP_SERVER_URL         MCP server URL used by CLI clients
  ZVEC_GREP_SERVER_TOKEN       Server/client Bearer token
  ZVEC_GREP_SERVER_TOKEN_FILE  File containing the Server/client Bearer token
  ZVEC_GREP_MCP_TOOLSET        Server MCP surface: agent or full

See zg --help environment for daemon startup scope.";

const INSTALL_HELP: &str = r"Usage:
  zg --install [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|pi|antigravity|kiro|omp|all|auto] [--mcp-transport stdio|http] [--mcp-toolset agent|full] [--yes] [--force]
  zg --install --upgrade-installed [--dry-run]

Options:
  --target <agent>                  codex, claude, qwen, qoder, opencode, cursor, copilot, vscode, grok, pi, antigravity, kiro, omp, auto, or all; repeatable
  --mcp-transport <stdio|http>      MCP connection mode (default: stdio)
  --mcp-toolset <agent|full>        Daemon MCP toolset (default: agent)
  --mcp-tool-timeout <seconds>      MCP tool timeout where supported (default: 600)
  --mcp-token-env <name>            HTTP mode Bearer token environment variable
  --yes                             Install detected agents without prompting
  --force                           Replace conflicting unmanaged configuration
  --upgrade-installed              Migrate existing integrations without installing new ones
  --launcher PATH                  Use a stable absolute executable with --upgrade-installed
  --dry-run                        Preview migration without writing files

Upgrade scans existing entries in known user configuration files.
It preserves transport, custom settings, permissions, guidance and comments;
HTTP entries are unchanged. Unsupported launchers require manual migration.
Changed files receive a unique .zg-upgrade-*.bak backup beside the original.
No daemon is started. Reconnect agents afterwards; HTTP users run zg --server on.
Upgrade options cannot be combined with target or installation settings.

The qoder target configures Qoder CLI and Qoder IDE together.
The copilot target configures GitHub Copilot CLI and Agent Host. The vscode
target configures detected VS Code profiles and shared Copilot instructions.
The grok target configures Grok Build's user-level config.toml, global
rules file, and tool pre-approval.
The pi target configures built-in MCP in ~/.pi/agent/mcp.json and the active
global context file. PI_CODING_AGENT_DIR overrides this directory; use native
filesystem paths (file:// and Windows shell drive paths are unsupported).
New servers use direct exposure and a timeout in seconds. Reinstall preserves
user exposure/enabled settings and existing HTTP authentication when no token
option is supplied. Use /reload or a new session; replacement MCP extensions
must be disabled separately. Remote Embedding may require the user to run
zg --auth grant in their terminal before retrying.
The omp target (alias: ohmypi) configures Oh My Pi in ~/.omp/agent/mcp.json
and the adjacent AGENTS.md. Timeouts are stored in milliseconds. For HTTP,
set the variable named by --mcp-token-env in the environment that starts omp.
Use separate agent directories when installing both pi and omp.
The antigravity target (alias: agy) configures CLI and IDE integrations in
~/.gemini/config/mcp_config.json. Check the result with agy mcp list.
For authenticated HTTP, configure the header in Antigravity. Its global MCP
config does not expand --mcp-token-env from the process environment.
The kiro target (also kiro-cli or kiro-ide) configures Kiro CLI and IDE in
~/.kiro/settings/mcp.json and ~/.kiro/steering/zvec-grep.md. Set KIRO_HOME
to an absolute profile directory for a separate CLI profile. Use HTTPS for
remote servers. The IDE may ask you to approve the token environment variable.

Interactive setup detects supported agents, configures stdio by default, and
starts the shared daemon. In stdio mode an agent reconnect also starts the
daemon automatically after a reboot. HTTP users manage later daemon restarts.
Codex, Claude Code, Qwen Code, Qoder CLI, OpenCode, Copilot, VS Code,
Grok Build, Pi, Oh My Pi, Antigravity, and Kiro receive managed guidance.
Qoder IDE has no supported global Rules file, so only its MCP configuration
is managed.
Codex and Claude Code receive local tool pre-approval. Grok Build receives
pre-approval through its permission rules unless the configuration already
defines a [permission] table. Remote Embedding
authorization remains separate and is requested by zvec-grep on first remote
use. Restart the agent or open a new session after installation. This does not
install the npm package.";

const UNINSTALL_HELP: &str = r"Usage:
  zg --uninstall [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|pi|antigravity|kiro|omp|all|auto] [--yes]

Use --target agy as a shorthand for --target antigravity.
Use --target kiro to remove the managed MCP entry and steering block from
the same KIRO_HOME profile used for installation (default ~/.kiro).
Use --target omp or --target ohmypi for Oh My Pi. Keep its AGENTS.md block
until uninstall so zg can identify the managed server.

Removes zvec-grep-managed MCP configuration, agent-specific approval, and
guidance. The qoder target removes the managed Qoder CLI and IDE integration
together. The pi target removes its managed server and guidance blocks from
the effective agent directory; unrelated configuration and context are kept.";

const HELP_HELP: &str = r"Usage:
  zg --help [topic]
  zg -h [topic]
  zg <topic> --help

A single known positional topic with -h or --help selects that topic.
Other search input with -h or --help shows search help.

Topics:
  search                             Indexed search and embedded ripgrep
  index, status, config, auth         Workspace management
  server, install, uninstall          Server and agent integrations
  help, version                      Help and version output
  models                             Supported embedding models
  file-types                         Supported file types and structural parsing
  environment, env                   Environment variables and precedence";

const VERSION_HELP: &str = r"Usage:
  zg -v
  zg --version";

const MODELS_HELP: &str = r"Usage:
  zg --help models

Supported embedding models:
  MODEL                               RUNTIME  INPUT       DIMS  TOKENS  BACKEND
  ----------------------------------  -------  ----------  ----  ------  ---------------
  local/all-minilm-l6-v2              local    text         384     256  transformers
  local/bekko-256-int8                local    text         256   32768  bekko
  local/bge-small-en-v1.5             local    text         384     512  transformers
  local/embeddinggemma-2              local    text,image   768    8192  llama-cpp
  local/embeddinggemma-300m           local    text         768    2048  llama-cpp
  local/gte-modernbert-base           local    text         768    8192  transformers
  local/jina-embeddings-v2-base-code  local    text         768    2048  transformers
  local/multilingual-e5-small         local    text         384     512  transformers
  local/nomic-embed-text-v1.5         local    text         768    8192  transformers
  local/potion-code-16m-v2            local    text         256    1024  model2vec
  local/potion-multilingual-128m      local    text         256    1024  model2vec
  local/potion-retrieval-32m          local    text         512    1024  model2vec
  local/qwen3-embedding-0.6b          local    text        1024    8192  llama-cpp
  qwen/qwen3-vl-embedding             remote   text,image  2560   32000  qwen
  qwen/qwen3.7-text-embedding         remote   text        1024  128000  qwen
  qwen/qwen3.7-text-embedding-flash   remote   text        1024  128000  qwen
  qwen/text-embedding-v4              remote   text        1024    8192  qwen

Local models are downloaded to the model cache on first use.
Use --embedding local/embeddinggemma-2 for text, code and images, or
--embedding image=local/embeddinggemma-2 to set just the image model.
Add --image=false to a multimodal default to index only text and code.
The first image input downloads about 555 MB of additional vision weights.
Remote models require provider credentials and either --allow-remote or
workspace authorization.

Existing indexes keep their stored models. See zg --help environment for
new-index model selection and runtime precedence.";

const FILE_TYPES_HELP: &str = r"Usage:
  zg --help file-types

Structured code (symbols and scopes):
  TYPE        FILES
  ----------  -------------------------
  c           .c
  cpp         .cc, .cpp, .cxx, .h, .hpp
  go          .go
  java        .java
  javascript  .js, .mjs, .cjs
  jsx         .jsx
  kotlin      .kt, .kts
  php         .php, .phtml
  python      .py
  ruby        .rb, .rbw, .rake, .gemspec, Gemfile, Rakefile, config.ru, .irbrc
  rust        .rs
  tsx         .tsx
  typescript  .ts

Component code (JavaScript and TypeScript script blocks):
  TYPE    FILES
  ------  -------
  svelte  .svelte
  vue     .vue

Other code (plain-text chunks):
  TYPE        FILES
  ----------  ----------------
  bash        .sh, .bash, .zsh
  csharp      .cs
  css         .css
  dockerfile  Dockerfile
  less        .less
  makefile    Makefile
  scala       .scala
  scss        .scss
  sql         .sql
  swift       .swift

Documents and data:
  TYPE      FILES
  --------  -------------
  csv       .csv
  html      .html, .htm
  json      .json, .jsonc
  markdown  .md, .mdx
  pdf       .pdf (native text + layout; no OCR)
  rst       .rst
  text      .txt
  toml      .toml
  word      .docx (native headings, tables, formulas, images; no OCR)
  xml       .xml
  yaml      .yaml, .yml
  Markdown, PDF, and Word preserve heading structure; other formats use text chunks.
  PDF results include physical page numbers. Scanned pages require a text layer.

Images (with an image-capable model):
  TYPE   FILES
  -----  -------------------------
  jpeg   .jpg, .jpeg, .jpe, .jfif
  png    .png
  webp   .webp (static)
  Each image is indexed as one vector. Use --input <path> to query with an image.

Other text:
  Unknown non-binary extensions and extensionless files use text chunks.

Skipped binary types:
  GROUP      EXTENSIONS
  ---------  ----------------------------------------------------------
  Archives   .zip, .tar, .gz, .bz2, .xz, .7z, .rar
  Compiled   .exe, .dll, .dylib, .so, .a, .o, .obj, .wasm, .class, .jar
  Documents  .doc, .docm, .dotx, .dotm, .ppt, .pptx, .xls, .xlsx
  Media      .mp3, .mp4, .mov, .avi, .mkv
  Databases  .db, .sqlite
  Binary content in a text or code file is also skipped.

Indexing rules:
  Default size limits:
  KIND   MAX SIZE
  -----  --------
  Code   1 MiB
  Text   256 MiB
  Word   64 MiB
  Data   16 MiB
  Image  10 MiB
  Empty files are skipped. Use --max-filesize to override the scan size limit.
  Image inputs are limited to 10 MiB encoded and 40 million pixels.
  Common dependencies, build output, generated files, and lock files are
  ignored by default. .git and .zvec-grep are always skipped.";

const ENVIRONMENT_HELP: &str = r"Usage:
  zg --help environment
  zg --help env

Client and Server:
  ZVEC_GREP_MODE               Default client mode: direct, server, or auto
  ZVEC_GREP_SERVER_URL         MCP server URL used by CLI clients
  ZVEC_GREP_SERVER_TOKEN       Server/client Bearer token
  ZVEC_GREP_SERVER_TOKEN_FILE  File containing the Server/client Bearer token
  ZVEC_GREP_MCP_TOOLSET        Server MCP surface: agent or full

Embedding:
  ZVEC_GREP_EMBEDDING    Default model for new indexes
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda
  ZVEC_GREP_ORT_THREAD_BUDGET  Global ORT CPU intra-op thread configuration
    Default: half the available logical threads, rounded up; capped by hardware.
    All model/device pools share it. It is not a total process thread limit.
    Restart the Server after changing it.

Embedding concurrency:
  ZVEC_GREP_EMBEDDING_CONCURRENCY  Index/update concurrency default
    ORT: direct-mode session count, or fixed per-model/device Server pool capacity.
    CPU/CUDA default to 1. Client index overrides only limit pool execution;
    they cannot expand Server capacity. Queries share the same model pool.
    Other backends retain their index-only defaults and override precedence.
  CLI/API index setting, this variable, llama.cpp context setting, then defaults.
  Invalid values warn and use defaults. Restart the Server after environment changes.
  These settings are not persisted in workspace configuration.

Qwen credential aliases:
  DASHSCOPE_API_KEY  Qwen credential fallback after ZVEC_GREP_API_KEY
  QWEN_API_KEY       Qwen credential fallback after DASHSCOPE_API_KEY

State:
  ZVEC_GREP_HOME                    Runtime and daemon state directory; Workspace indexes default to <root>/.zvec-grep unless --index-dir is set

Advanced:
  ZVEC_GREP_METAL_KEEP_RESIDENCY       Set to 1 to keep llama.cpp Metal residency enabled (advanced)
  ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM  llama.cpp context capacity (default 1)
    Direct index fallback after ZVEC_GREP_EMBEDDING_CONCURRENCY;
    fixed Server execution limit across llama.cpp models/devices.
  ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT  CPU threads per context in Direct and Server mode
  NO_COLOR                             Disable automatic terminal colors; --color overrides it

Agent integration paths:
  CODEX_HOME            Codex configuration directory used by zg --install
  CLAUDE_CONFIG_DIR     Claude configuration directory used by zg --install
  GROK_HOME             Grok Build configuration directory used by zg --install
  KIRO_HOME             Global MCP and steering directory for Kiro CLI profiles
  PI_CODING_AGENT_DIR   Agent directory for Pi and the default Oh My Pi profile
  PI_CONFIG_DIR         Oh My Pi config directory relative to home (default: .omp)
  OMP_PROFILE           Oh My Pi profile under <config>/profiles/<name>/agent
  PI_PROFILE            Fallback when OMP_PROFILE is unset
  QWEN_HOME             Qwen Code configuration directory used by zg --install
  QODER_CONFIG_DIR      Qoder CLI configuration directory used by zg --install
  QODER_IDE_MCP_PATH    Full Qoder IDE SharedClientCache/mcp.json path used by zg --install
  QODER_IDE_EXECUTABLE  Qoder IDE executable used by automatic install-target detection
  OPENCODE_CONFIG       OpenCode configuration file used by zg --install
  CURSOR_CONFIG_DIR     Cursor configuration directory used by zg --install
  COPILOT_HOME          GitHub Copilot configuration and instructions directory
  VSCODE_USER_DIR       Complete VS Code User profile directory override
  VSCODE_PORTABLE       VS Code portable installation directory
  VSCODE_APPDATA        Base directory for VS Code release channels

Precedence:
  Remote credentials               CLI > Workspace snapshot > Global config > Environment
  Device/model cache               CLI > Environment > Workspace > Global config > Backend default
  New-index model                  --embedding > ZVEC_GREP_EMBEDDING > Global config
  Client mode                      --mode > ZVEC_GREP_MODE > Global config
  Qwen environment credential      ZVEC_GREP_API_KEY > DASHSCOPE_API_KEY > QWEN_API_KEY

Server scope:
  zg --index forwards its ZVEC_GREP_EMBEDDING default to Server and auto modes.
  Direct MCP calls use the embedding environment inherited by the daemon.
  Restart the daemon after changing its embedding runtime environment.

Explicit CLI options take priority. Help output never prints or stores
environment values.";

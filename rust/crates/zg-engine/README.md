# zg-engine

`zg-engine` is the Rust library for indexing files and retrieving source content through full-text and vector search.

## Usage

Create a `ZvecGrep` instance and reuse it across operations and workspaces. This example indexes the current directory and searches it using the default options:

```rust
use zg_engine::{
    ZvecGrep,
    api::{context::ContextOptions, index::IndexOptions},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::current_dir()?;
    let engine = ZvecGrep::new();

    engine
        .index(IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        })
        .await?;

    let results = engine
        .context(ContextOptions {
            root: Some(root),
            query: Some("where is authentication handled?".into()),
            limit: Some(5),
            ..ContextOptions::default()
        })
        .await?;

    for item in results.items {
        println!("{}", item.relative_path.display());
    }

    engine.close();
    Ok(())
}
```

## Behavior

### Workspaces

A workspace is a directory of files that zg indexes and searches as a unit, with its own scanning rules, model settings, and index. Search and status from a subdirectory discover the nearest enclosing workspace; a Git repository is not required.

### Index storage

Saved settings live in the source directory's fixed `.zvec-grep` child, with active index data in `.zvec-grep/index`. Moving or copying the source directory together with `.zvec-grep` preserves the index; downloaded models are cached separately and shared across workspaces. Sharing `.zvec-grep` also shares access to any credentials saved in it.

### File selection

Scanning respects ignore rules, excludes hidden files, does not follow symlinks, and traverses nested Git repositories by default. File formats inferred from names, path patterns, additional ignore files, depth limits, and file size limits let you adjust the scope. These rules are saved with the workspace and reused for future indexing.

### Index lifecycle

An index is created on the first indexing run and updated as files are added, changed, or removed. It can be rebuilt from scratch when needed, or deleted without removing source files or shared model caches. Indexing can complete with individual file failures, which are reported separately.

### Full-text analysis

New indexes use the defaults in `~/.zvec-grep/fts.json`. Omitted fields default
to `{"tokenizer":"standard","filters":["lowercase"],"extraParams":{}}`.
Providing only filters or extra parameters keeps the configured tokenizer.
A language preset supplies all three fields, and explicit fields override the
preset. A supplied filter list or parameter object replaces the whole field,
including an empty list or object.

For example, `zg --config fts set --fts-lang zh` saves Jieba with lowercase as
the default for new workspaces. English and other built-in stemming presets
use Standard with lowercase and a language-specific stemmer. To add a preset
or replace a built-in one, give its complete configuration in
`~/.zvec-grep/fts-languages.json`:

```json
{
  "version": 1,
  "languages": {
    "en": {"tokenizer": "standard", "filters": ["lowercase"], "extraParams": {}}
  }
}
```

`zg --config fts langs` lists the effective presets. The CLI expands a preset
on the caller before dispatch to Direct or Server mode. MCP expands `ftsLang`
using the server user's mappings. zvec validates the resolved analyzer.

On first build and rebuild, code-dominant workspaces automatically prepend
`code` to the resolved filters, including explicit lists and language presets.
Splitting identifiers before lowercasing preserves camel-case boundaries.
The same scan rules and weights apply to embedding recommendations. Code
must account for at least 60% of combined code and document bytes, capped at
64 KiB per file. An existing `code` filter keeps its position. Automatic
insertion emits a warning and leaves global defaults unchanged.
Use `--no-auto-code-filter` (MCP `autoCodeFilter: false`) to skip insertion.
To remove the filter, supply a replacement list when rebuilding, for example
`zg --index --rebuild --fts-filter lowercase --no-auto-code-filter`. An empty
list together with the opt-out disables all filters.

Indexes persist the three resolved fields. Queries and refreshes use the saved
analysis even after defaults or mappings change. Rebuilds of compatible indexes
start from the saved analysis. After an index version mismatch, a rebuild uses
the current FTS defaults.
To change an index, supply the new analysis on the rebuild request, for example
`zg --index /path/to/docs --rebuild --fts-lang en`. Use `zg --status` to see
the saved analysis.

### Search

Indexed search combines full-text and vector retrieval to return relevant source snippets. Index refresh follows the caller's policy; resident execution can schedule background refresh. Query filters narrow results without changing the workspace's scanning rules. [Direct search](src/pipelines/direct_search/README.md) reads ordinary files without an index; for PDFs, it uses saved extraction when available and otherwise searches the raw file.

In indexed search, `--trace` shows each hit's rank (`#1`, `#2`, …) and `score=`.
Code hits show the rule-ranking score. Other hits show the raw reciprocal rank
fusion (RRF) score. These scores use different scales, so use the displayed
rank for the final order. The trace's `fusion.score` gives the raw RRF score
for either kind of hit. See the [ranking guide](src/pipelines/indexed_search/ranking/README.md)
for the shared Direct, Server and MCP selection policy.

### Vector storage

Embedding vectors are stored as IEEE binary16. The engine keeps embeddings and query vectors as `f32` until they are narrowed for the FP16 field. See [index compatibility](src/workspace/README.md#key-conventions) for the current format and rebuild policy.

### Embedding models

Documents and code share the `text` collection. Images use a separate
`image` collection. Each inherits `--embedding MODEL` when the model supports
it. Without that flag, zg uses the saved default, `ZVEC_GREP_EMBEDDING`,
the configured default or an automatic local choice, in that order. The
automatic local models index only text and code.

On a new workspace, use a single model for both collections or override one.

```sh
# Index and search entirely on device
zg --index --embedding local/embeddinggemma-2
zg "red bicycle" --kind image
zg --input bike.jpg --kind text --category code

# Share a remote multimodal model
zg --index --embedding qwen/qwen3-vl-embedding

# Keep text and code local
zg --index --embedding qwen/qwen3-vl-embedding --embedding text=local/potion-code-16m-v2

# Assign a model specifically to images
zg --index --embedding local/potion-code-16m-v2 --embedding image=qwen/qwen3-vl-embedding

# Search code by screenshot without indexing workspace images
zg --index --embedding local/embeddinggemma-2 --image=false
zg --input screenshot.png --kind text --category code
```

EmbeddingGemma 2 uses the same local model for text, code and images.
Its first text or code input needs only the base weights (310 MB).
The first image input downloads an additional 555 MB of vision weights.
After that, both indexing and search work offline.

The workspace saves the image indexing policy and model overrides. Omitting a
setting keeps its saved value. Use `--embedding text=default` or
`--embedding image=default` to resume model inheritance.

| Index option | Workspace image files |
| --- | --- |
| `--image=auto` (new workspace default) | Index when the default model supports images or an image model is set. |
| `--image` or `--image=true` | Require an image-capable default or image model. If neither is available, indexing fails. |
| `--image=false` | Skip images on builds and refreshes, including watcher updates. Clear the saved image model override. |

To set an image model after disabling indexing, include `--image=auto` or
`--image` in the same command. `zg --status` shows non-default policies.
Adding or removing a collection, changing its effective model or changing
the index format requires `zg --index --rebuild`. A policy change alone
can reuse the index when the active collections and models stay the same.

For standalone PNG, JPEG and WebP files, the index stores the path, format,
byte count and embedding. The index keeps no copy of the image or its
embedded metadata. Local image embeddings respect EXIF orientation.

For supported image filenames, zg detects the format from the file contents.
Indexing skips animations and images that exceed 10 MiB encoded, 40 megapixels,
16,384 pixels per side or 256 MiB of decoded pixels. Explicit image queries
reject these inputs. Corrupt images still count as indexing failures.

The CLI lists each image hit on one line with its rank and path. Use
`--preview detail` or `--preview full` to see the format and byte count.
Search checks the source size and modification time without loading the
original image. A timestamp change alone can mark a hit as possibly stale.

Use `zg "red bicycle" --kind image` to search by description or
`zg --input bike.jpg` to search by example. Without `--kind`, vector queries
go to every compatible collection. A remote image model can receive text
queries, and a remote multimodal text model can receive reference images.
Use `--kind` to select the local collection and `--refresh off` to avoid
remote indexing during search. A shared model produces one ranking. Different
models have separate rankings and limits. Full-text search uses only `text`.
A full-text-only query rejects `--kind image` even when combined with
`--kind text`.

Local models may require an initial download. Remote models require authorization.

Model selection runs at the shared engine boundary for Direct, Server and MCP.
An existing compatible index keeps its stored model unless a replacement is
explicitly requested. Resolve the final selection after acquiring the writer
lock so an index published while a request was queued takes precedence over
the caller's default.

Runtime HTTP models use `http/<alias>` entries in the global `models`
configuration. Each entry defines the endpoint, served model, vector shape,
limits, authentication and query/document prefixes. With `bearer`
authentication, `--api-key` takes precedence over `apiKeyEnv` and follows
the workspace's encrypted indexing and temporary query credential policy.
The workspace saves the resolved descriptor and endpoint for indexing and
search, so global edits cannot silently change the index's embedding space.
Optional `headers` are sent only to the endpoint currently configured for that
model, not to a different endpoint saved with an index or given with
`--endpoint`. They are read from the global configuration on each run, are not
saved with the index, and cannot replace headers zg sets itself, such as
`Authorization` or `Content-Type`. `zg --config model set --endpoint` refuses to
move a model that has headers to another endpoint; edit both in the
configuration file.
HTTP models follow the same transfer authorization, concurrency and
cancellation rules as built-in remote models. See the
[embedding model guide](https://zvec.org/en/docs/zvec-grep/embedding-models/).

## Resource ownership

Reuse one `ZvecGrep` across requests and workspaces. The engine owns model
runtimes; compatible model configurations share loaded resources. Active leases
keep those resources alive. `close()` retires cached resources while in-flight
users retain ownership until completion.

Model preparation is lazy, cancellable and shared. Empty or unchanged indexing
work should not load models. Artifact acquisition verifies downloads before
publication and cleans up partial files. Backends use the shared runtime and
artifact layers rather than creating independent caches or schedulers.

Concurrency limits belong to the resources they protect. In a resident ORT
runtime, a request's concurrency limits its use of the existing pool; it must
not resize the pool or change the shared thread configuration. Direct execution
owns resources for one command; server settings inherited from the environment
require a daemon restart to change resident capacity.

The daemon enables cached index read sessions. In-process callers can opt in
with `enable_read_session_cache()`. Cache entries are generation-specific;
workspace metadata and effective model settings still resolve for each request.
See [workspace coordination](src/workspace/README.md#read-and-write-coordination)
for writer admission and publication rules.

`IndexOptions::on_progress` is an in-process callback. It is omitted from
serialized requests; transports carry progress events instead.

### llama.cpp concurrency

Index embedding concurrency is configured with
`zg --index --embedding-concurrency <n>`.
The option is rejected outside `--index`. For automatic indexing and
refreshes as well, set `ZVEC_GREP_EMBEDDING_CONCURRENCY=<n>`.
Explicit zero is rejected. Explicit CLI/API index settings take precedence over
this environment variable, followed by `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM` as
the llama.cpp indexing fallback, then backend defaults.
Invalid environment values warn and select the automatic default. These overrides
do not configure a separate query worker and are not persisted in workspace settings.
Direct and Server indexing use the same engine boundary; restart the Server after
changing its inherited environment, while explicit CLI overrides need no restart.

For llama.cpp, C is the concurrent context limit on CPU, Metal and CUDA:

- Direct mode sizes the context pool from the operation's C (default 1).
  Pools are local to that process; independent Direct processes do not share resources.
- Each operation admits one embedding batch at a time, independently of C. That
  batch can use up to C contexts internally. Separate operations have independent
  batch admission and can execute concurrently through the shared context pool;
  this does not serialize all Server requests.
- Server startup captures `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM` (default 1) as a
  hard limit on executing llama.cpp contexts across all models and devices in
  that Server. The general index environment and client C cannot enlarge this
  capacity. Index requests retain the CLI/API > index environment > llama.cpp
  environment > default precedence above, then are capped to the Server limit.
  The effective value is reported through progress/logging. Each operation's
  batches share its own C allowance; different C values reuse the same model/device
  runtime. Omitted index C uses the general index default when set, otherwise the
  configured llama.cpp capacity. Query concurrency keeps its own default.
- `ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT` sets **CPU threads per context** in both
  Direct and Server mode, for indexing and queries. The default is
  `max(1, floor(available_logical_cpus / 2 / pool_capacity))`.
  In Server mode, capacity is the startup limit, not an individual request's C;
  requests never change thread configuration. GPU contexts always use one native
  CPU helper thread, including when this CPU override is set. Invalid environment
  values warn and use defaults. Restart the Server to change either setting.
- The CPU compute budget is capacity times threads per context. With more contexts
  than half the available CPUs, the one-thread minimum exceeds that half-CPU target.
  This is not a limit on all process threads or an ORT-style shared compute pool.
  Resident weights/KV across models are not bounded by the execution-slot limit.
- Contexts share model weights, are created on demand, and release native buffers
  after 30 idle seconds. Qwen KV capacity follows each job's token requirements,
  preserving the catalog's maximum input length.
- CPU, Metal and CUDA process one complete input per native job. An embedding
  batch dispatches its inputs across the available contexts. Cancellation/error
  paths drain submitted work before returning its slots.

## Remote authorization

The public [authorization module](src/authorization.rs) supports consent
preflight independently of engine operations. Inspecting or granting consent
does not load models or send remote requests. Preflight may read the index
and inspect changed files. Indexing skips the prompt when there is nothing
to embed. A remote query still needs permission to send its input.

Use `--allow-remote` for one command. To let all remote embedding models and
endpoints receive this workspace's queries, text, code and original images,
including future watcher updates, run

```sh
zg --auth grant --capability embedding --scope workspace
```

Rebuild v2 indexes with `zg --index --rebuild`, supplying any custom settings
again. Previous model-specific grants do not carry over. Review scripts that
run `zg --auth grant` because they now approve all destinations. The command
no longer accepts `--embedding` or `--endpoint`.

CLI, daemon and MCP share the grant for the same workspace and user.
Use `zg --auth status` to check it or `zg --auth revoke` to withdraw it for
new operations. [API credentials](src/workspace/README.md#credentials-and-consent)
remain separate.

Single-operation consent covers that operation and its synchronous refresh,
not later watcher jobs. Background work needs consent covering its own scope.
[MCP setup and consent](../zg-transport-mcp/README.md#setup-and-consent) preserve
this boundary when setup submits a background build.

## Modules

| Module | Responsibility |
| --- | --- |
| [API](src/api/mod.rs) and [service](src/service.rs) | Public options and results; operation dispatch behind `ZvecGrep`. |
| [Domain](src/domain/README.md) | defines shared data types for workspaces, sources, content, entities, and metadata, shared with `zg-lite` through [zg-code](../zg-code/src/domain/mod.rs). |
| [File selection](src/file_selection/README.md) | Scan/watch policies and query filters. |
| [Extraction](src/extraction/mod.rs) and [pattern search](pattern/src/lib.rs) | File preparation, source-preserving extraction and direct ripgrep search; code and plain-text extraction live in [zg-code](../zg-code/src/extraction/mod.rs); [PDF](src/extraction/extractors/pdf/README.md) conversion and provenance. |
| [Symbol lookup](../zg-code/src/find/mod.rs) | Unindexed definition scans, previews, and native path mapping shared by direct search and `zg-lite`. |
| [Pipelines](src/pipelines/README.md) | Indexing, indexed retrieval, and direct search; [ranking](src/pipelines/indexed_search/ranking/README.md) combines retrieval evidence. |
| [Models](src/models/mod.rs) | Model catalogs, embedding and layout backends, downloads, and reusable runtimes. |
| [Storage](src/storage/mod.rs) and [workspace](src/workspace/README.md) | Collection schemas and operations; workspace discovery, manifests, locks, and publication. |
| [Authorization](src/authorization.rs) and [config](src/config/mod.rs) | Remote-service consent and configuration resolution. |
| [Errors](../zg-code/src/error.rs) and [utilities](src/utils/mod.rs) | Diagnostics and shared helpers; errors and the text, encoding, hashing, and base64 helpers live in [zg-code](../zg-code/src/utils/mod.rs), with filesystem and image helpers engine-owned. |

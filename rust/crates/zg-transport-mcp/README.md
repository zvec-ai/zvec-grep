# zg-transport-mcp

This crate owns MCP schemas, input validation, presentation, setup and consent.
It translates tool inputs into typed engine requests or resident workspace
operations. HTTP and stdio expose the same tool behavior; the
[daemon](../zg-daemon/README.md) owns persistent jobs and workspace resources.

## Setup and consent

Missing-index setup selects a model and obtains remote consent when needed
before submitting a background build. Acceptance returns a job ID; later
requests report progress without repeatedly asking for setup. One-operation
consent covers that build only, not a later search.

Configure remote services and credentials on the server before using MCP.
The index tool no longer accepts `apiKey`. Its `endpoint` must match the
model's locally configured or default URL. A saved workspace endpoint alone
cannot authorize a new service, even with a workspace grant.

MCP reuses workspace consent. Otherwise the host must support an explicit
user decision before remote indexing, search or refresh sends data. Unsupported
clients, cancellation, invalid responses and timeouts never grant consent.
A local-search choice disables vector retrieval and refresh.

Continuation state is opaque, bounded, expiring and single-use. It binds the
caller, tool, unchanged arguments and disclosed destinations; consent is
rechecked before execution. A daemon restart invalidates pending continuations.
The shared [authorization contract](../zg-engine/README.md#remote-authorization)
and [workspace grants](../zg-engine/src/workspace/README.md#credentials-and-consent)
define the scope for both MCP and CLI.

## Input and presentation boundaries

Search filters narrow a request; they do not rewrite persisted scan policy.
Index requests own scan-policy updates. Reject unknown inputs and preserve the
distinction between omission and an explicit reset.

On `zvec_grep_index`, a multimodal `embedding` can index both text and images.
Set `embeddingRoutes.text` or `embeddingRoutes.image` to override one collection.
Use `"default"` in a route to inherit again. Set `imageIndexing` to `"auto"`
(new workspace default), `"enabled"` (require an image model) or `"disabled"`
(skip workspace images and clear the image override). Omitted settings persist.
Disabling image indexing still allows explicit `queryImage` input.
See [embedding models](../zg-engine/README.md#embedding-models) for rebuild rules.

For `zvec_grep_search`, set `kinds` to `["image"]` to search images by description
or supply `queryImage` with an absolute path inside `root`. Paths that resolve
outside the workspace are rejected. Send external images as Base64 data.
When requesting permission to send a query image, zg shows the workspace-relative
path or identifies inline data, along with the byte count.
Image results report the path, format and byte count.

Preview changes presentation, not retrieval or ranking. Use the engine's
`content_range` and match coordinates for source numbering and highlighting;
do not infer source ranges from rendered text. Indexed full previews show the
complete stored entity by default. Freshness and diagnostics are part of the MCP
text response, whereas CLI diagnostics use stderr.

For one hybrid text query, set `pdfPages` to `true` to return individual PDF
pages. Search reranks up to 20 distinct pages from the first 40 PDF hits using
BM25 over the retrieved page text and reciprocal rank fusion. The limit counts
pages (default 10, maximum 20). Full previews show the first supporting hit's
text on that page, which can be shorter than the page.

Managed lexical commands are parsed as arguments and never executed by a shell.
Schema, presentation and accepted legacy differences are covered by
[compatibility fixtures](../../compat/mcp/README.md) and native regression tests.

## Progress and cancellation

Progress notifications describe indexing, refresh and model downloads. Their
monotonic sequence is not a percentage; completed index diagnostics require
waiting for completion rather than treating job submission as success.

Cancellation signals request-owned work and pending consent. It does not cancel
shared refreshes or background jobs owned by the daemon. Preserve cancellation
and resource ownership across transport and engine boundaries.

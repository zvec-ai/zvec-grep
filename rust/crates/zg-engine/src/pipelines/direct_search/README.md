# Direct search

The [CLI](../../pattern/cli.rs) runs `zg --rg` through embedded ripgrep.
For indexed PDFs, it searches reconstructed text from the nearest workspace.
Line numbers and byte offsets refer to that text. Matching lines include
physical pages such as `[pages: 2,3]`. JSON match records expose `data.pages`.
Context, `-o`, `--vimgrep`, `--passthru` and summary output keep their rg format.

For DOCX, `zg --rg` uses indexed text when available. Otherwise it extracts
text on demand without pagination. Use `-a` to search raw bytes in that case.

PDFs fall back to raw bytes if the index is busy or unavailable. Explicit
`--pre`, `-z` or a named encoding takes precedence over extraction. Search
never builds or refreshes an index.

The structured API serves MCP and the literal fallback after filename lookup.
It retains source locations and diagnostics for the results described below.

## Matches and limits

- Extracted hits use source mappings for page locations. Stale extraction remains
  searchable with `possibly_stale`; locations refer to the indexed version.
- Overlapping entity matches are deduplicated by source position before applying
  the per-file `-m` limit. Identical text at different positions stays distinct.
- Global output limits count matching records before entity grouping, across
  ordinary files and extracted sources. Context does not consume that limit;
  extracted context stays within its entity.

## Fallback

For PDFs in indexed workspaces, missing extraction or index access failures warn
and fall back to raw-file search, including for explicit file paths. Diagnostics
retain the failure cause and an indexing hint. Cancellation and request errors
still propagate. Raw hits have file line/byte locations, never PDF pages or boxes.

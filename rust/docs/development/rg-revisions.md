# Search a Git commit with managed grep

Run from the root of a Git worktree with the requested objects available locally.

```sh
zg --rg --rev HEAD -F -i 'SearchOptions' -- src/
zg --rg --rev HEAD~1 -g '*.rs' 'fn (open|close)'
commit=$(git rev-parse HEAD)
zg --rg --rev "$commit" -F -m 101 -e 'SearchOptions'
```

Without `--rev`, managed grep retains its working-tree behavior. With `--rev`,
it searches regular files tracked in the requested tree, including hidden and
ignored files. Symlinks and submodule entries are skipped. No checkout, index
build, model or running daemon is needed. Direct, server and auto modes all
run this search locally.

A revision is resolved once per call. Pin a full commit ID across calls when a
branch might move. gix reads local objects in process for full commit IDs.
Named revisions, abbreviations and tags use `git rev-parse` to resolve the
tree. If gix cannot open the repository, Git can supply the tree and blobs via
`ls-tree` and `cat-file`. Invalid revisions and missing objects required
for the search fail the query. A revision search never substitutes
working-tree files for Git blobs.

Use repository-relative UTF-8 paths to select files and directory prefixes.
Use managed grep globs and file types to narrow the selection. The matching
syntax and binary detection follow the embedded grep engine. Git pathspec
magic, PCRE, text conversion drivers and Git attribute overrides are outside
this interface. File discovery (`--files`), symlink traversal (`--follow`),
custom ignore files and filesystem modification times cannot be combined
with `--rev`. Pattern files supplied with `-f` are local query inputs.

The same matcher processes every selected blob, with context from the
same tree. Hits are ordered by relative path bytes and position before the
global limit is applied. Matching lines retain trailing whitespace and CR
unless `--crlf` treats CR as part of the line terminator. Use `-j` to limit
search threads and `--debug` to see the revision and object reader.

## Speed up repeated whole-tree searches

Build a local index when you plan to search the same repository many times.
These commands run locally in direct, server and auto modes.

```sh
zg --index --rg --rev HEAD~1
zg --rg --rev HEAD -F SearchOptions
zg --index --rg                       # add HEAD, reusing unchanged blobs
zg --rg --rev HEAD --debug -F SearchOptions
zg --index --rg --drop                # remove this repository's revision data
```

The target Git tree still determines names, modes and file selection. For a
whole-tree search (including `.`), zg looks up each selected blob ID in the
table for that tree (`grep-index`) or the most recently built table
(`grep-delta`). The same content can be reused after a rename or copy.
Missing blobs come from Git. Narrow paths, globs and type filters go directly
to Git. A missing, busy or damaged index also falls back to Git. Searches
never build or refresh this index. The matcher and result ordering are shared
across readers. A build requires a worktree that gix can open.

The index stores **unencrypted copies** of regular tracked blobs up to 4 MiB
each, including binary, hidden and ignored files. Keep the storage directory
private. It lives under `rg-index/` in `--home`, `ZVEC_GREP_HOME` or
`~/.zvec-grep`, in that order, keyed by the canonical repository root.
Use the same home and root for building, searching and dropping. This index
is independent of the workspace index, embedding models and Git's staging area.

Up to three distinct trees share immutable packs. A build keeps packs still
referenced by any retained table and removes unreferenced packs after
publishing the new catalog. Even one remaining blob can keep an entire
pack on disk. The tree limit is not a byte quota. To bound metadata reads,
builds reject a catalog over 4 MiB or a blob table over 128 MiB.
Use `--index --rg --drop`
and rebuild to reclaim partially used packs or to recover a damaged catalog.
No resident service is needed. Each search loads a table and reads packs in
parallel, so it still uses transient memory and the OS file cache.

## Regression tests

From the Rust workspace, run the cross-process tests in a temporary repository.

```sh
cargo test --locked -p zg --test rg_revision
```

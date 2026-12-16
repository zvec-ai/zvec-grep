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
`ls-tree` and `cat-file`. Missing objects and invalid revisions fail the
query. A revision search never substitutes working-tree files for Git blobs.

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

## Regression tests

From the Rust workspace, run the cross-process tests in a temporary repository.

```sh
cargo test --locked -p zg --test rg_revision
```

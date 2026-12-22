# Search a Git commit with embedded ripgrep

Run from the root of a Git worktree with the requested objects available locally.

```sh
zg --rg --rev HEAD -F -i 'SearchOptions' -- src/
zg --rg --rev HEAD~1 -g '*.rs' 'fn (open|close)'
commit=$(git rev-parse HEAD)
zg --rg --rev "$commit" -F -m 101 -e 'SearchOptions'
```

With `--rev`, ripgrep searches regular files tracked in the tree, including hidden and
ignored files. Symlinks and submodule entries are skipped. No checkout, index
build, model or running daemon is needed. Direct, server and auto modes all
run this search locally.

A revision is resolved once per call. Pin a full commit ID across calls when a
branch might move. gix reads local objects in process for full commit IDs.
Named revisions, abbreviations and tags use `git rev-parse` to resolve the
tree. If gix cannot open the repository, Git can supply the tree and blobs via
`ls-tree` and `cat-file`. A revision search never substitutes working-tree
files for Git blobs.

Use repository-relative paths to select files and directories. As with
`git grep <pattern> <rev> -- <paths>`, paths absent from the tree are ignored.
Search and `--files` exit with 0 for matches and 1 for no matches. Invalid
revisions, paths outside the repository and object read errors exit with 2.

Both modes label paths as `REV:path`. Use `--files -0` for NUL-delimited
paths or `--json` for structured matches. On Unix, ripgrep preserves raw
filename bytes. Other platforms report skipped unrepresentable paths.

Use ripgrep globs, file types and `-P` for PCRE2. A pattern file supplied
with `-f` is a local input. Git blobs are searched as stored, including PDFs.
Use `--encoding` for transcoding. Symlink traversal, custom ignore files,
modification times, `--pre` and compressed search require working files.
Revision searches support ascending path order. `--rev --files` does not
accept `--max-filesize`.

Matches are printed in Git path order. Use `-j` to limit search threads
and `-m` to limit matches per file.

## Regression tests

From the Rust workspace, run the cross-process tests in a temporary repository.

```sh
cargo test --locked -p zg-cli --test rg_revision
```

# Rule ranking

The shared indexed-search engine uses RRF fusion to assign result positions for
direct, server, and MCP queries. With `--prefer-symbol`, hits from an exact-symbol
recall route win RRF ties, then entity ID breaks any remaining ties.
Non-code entities keep their fusion order and raw RRF scores. They keep their
positions while distinct code candidates are available. Positions occupied by
code within the result limit are filled by ranking all recalled, loaded `ContentKind::Code`
entities, including those below the cutoff and those without symbol metadata.
The engine skips rule ranking when the visible results contain no code.

The policy normalizes RRF by the maximum possible score for the enabled routes,
adds bounded symbol/definition/path/lexical bonuses, and applies the minimum applicable path
factor. Name and definition evidence comes from entity metadata, not arbitrary mentions in
source text. Unknown metadata is neutral. Constants and aliases are not
penalized for being short.

Positive path affinity comes from the file stem and the two nearest directories,
with a maximum bonus of 0.35. Each query term contributes once, with half credit
for directory matches. Explicit file paths receive full affinity. Weak name-token
coverage uses inflection-aware token matching and shares half its lexical budget
with path affinity rather than subtracting it in full. Name-token bonuses also depend
on distinct query-token coverage; incidental Value matches receive one quarter of
the weak bonus, except explicit field or constant queries. On multi-term behavioral
queries, Value symbols also receive a mild 0.85 prior. Exact names retain their full bonus.

Pool-local lexical IDF coverage (up to 0.28) scores each candidate's path, metadata,
and highest-ranked evidence fragment (bounded to 4 KiB) using discriminative pool-local
IDF weights over informative query terms.

Definition bonuses require an exact or qualified name match and an eligible
symbol kind. High-confidence bare symbols receive 0.85; a single explicit
identifier embedded in a longer query receives 0.40; multiple identifiers
receive 0.10. Explicit symbol-kind requests must match the candidate kind.
Usage queries disable definition bonuses. Queries asking for implementations
do not boost the interface/trait declaration itself. Static name/definition/path/lexical
bonuses are capped at 1.35 in the normalized RRF scale.

Path roles use workspace-relative components and explicit filename patterns
(including Java/C#/Solidity test conventions such as `*Test`, `*Tests`, `Test*`,
`*.t.sol`, `testcases/`, and `*.tests/`). Test files carry a 0.55 prior unless
test intent (including integration tests) or narrowly targeted include globs waive it.
A common dependency penalty is neutralized when all code candidates
are dependency code. Neither `dist/` nor `.d.ts` alone implies generated code.

Code selection is greedy. The default same-file divisor starts at 1, increases
by 0.20 for each of the first two selections and by 0.45 for each subsequent
selection. There is no hard per-file cap. Selecting a nested child leaves its
strictly enclosing definition's score unchanged for that step unless the query
directly names the child. Selecting a `Value` similarly leaves non-`Value`
definitions unchanged.

A named function or class recalled by both FTS and vector search uses a divisor
of `1 + 0.10 * count` while its scoped name is distinct and its source range
is disjoint from every earlier selection in that file. Unknown ranges cannot
establish independence. A conflict restores the default divisor for the rest of
the pass, subject to the per-step exemptions above. Backfill rechecks these
conditions against the surviving results.

Explicit function matches take precedence. An independent named function keeps
its static score if the query identifies its file, enclosing scope, or qualified
method name. A path starting with `./` is relative to the workspace root.
A bare filename or normalized file stem can match in any directory. Each fused
route contributes its own explicit targets. All selections count toward
subsequent file decay. A code pool from a single file skips this selection
penalty. Context group coverage is handled outside this module.

Go method scopes contain the declared receiver type. For a receiver `Widget`
in package `demo`, `Widget.Value()` can anchor methods of that type. Matching
`demo.Widget.Value()` requires package metadata that the Go extractor does
not currently record.

If a class and its method both earn a result slot, the enclosing symbol covers
both source spans. Its short preview can show the matched method while its full
preview shows the entire class. When a route's entire query names a method,
the selector keeps that method. For example, `Parser::parse` matches the method
in `impl<'a> Parser<'a>`, `example.store.Cache.put` includes the Java package,
and `Coordinates.update()` includes the empty call parentheses. Literal names
such as `#decrypt` and `~Widget` are also supported.
The selector fills the freed slots from the remaining pool and skips symbols
whose source contains or is contained by an existing selection in the same file.
For final ranking, an enclosing symbol uses the highest static score among
itself and the shortlisted symbols it contains. The file diversity factor
applies once to that score using only retained hits. A selected method keeps
its own score when it suppresses its enclosing class.
Sibling methods can still appear together. Once distinct code hits run out,
subsequent documents can move up, and the result can be shorter than the limit.
Across query groups, group coverage and global rank determine which of two
nested group results appears in the merged list. If that merge drops a class,
methods it covered in its group's original shortlist can fill the group's
remaining slots. For example, if one group keeps `Cache.get` and another
keeps `Cache` over `Cache.put`, the merged list can return both methods.
When one slot remains, a method that adds new source takes precedence over
another match for a method already shown.
Each group's own results and stage trace still describe its original selection.

Before selection, up to three independent definitions in the same file can mutually
support each other (up to 0.15 each). Support must have name, path, or lexical
evidence, distinct scoped names, and non-overlapping source ranges. Values and
unknown ranges cannot supply support. Compact containers (`<= 16 KiB`) whose
multiple distinct matched child functions carry query evidence can receive bounded
enclosing-child support (up to 0.15).
A 1-hop in-pool seed reference boost (up to 0.25, capped at `0.95` of the citing
seed's static score) also promotes compact (`<= 24 KiB`) non-Value definitions whose
distinctive symbol name or file stem is cited by the top five diverse non-penalized
seed hits. Support and reference terms are extra terms after the static bonus cap.

For code hits, `score` is the rule selection score. In mixed results, use
`rank` for order because code and non-code scores use different scales.
Trace preserves the original `fusion` rank and score for all hits. For code hits,
`ranking` records the policy identifier, query features, name match/bonus,
definition bonus, path roles/exemptions, static score, positive `path_bonus`,
`file_support_bonus`, `file_support_count`, selected file count, diversity factor,
and group-local final rank. When a covered child raises the enclosing hit's
score, `nested_score` records the child's static score before file diversity.
`path_overrides` lists roles exempted by query/scope, including those not present
on a particular hit. Without trace, detailed explanation strings are not built.
Serialized traces may omit `ranking`. Within a ranking trace, omitted
`path_bonus`, `file_support_bonus`, and `file_support_count` fields default to zero.

The loader batches the whole candidate pool, including entity content, before
ranking and selection. Monitor both `load_results` and `ranking` timings to
account for candidate loading and scoring costs. Ranking uses already-loaded
entity metadata and bounded evidence fragments without reading source files
from disk or widening recall.

The tests exercise definition promotion before the result limit, symbol roles,
path exceptions, deterministic ties, and dynamic file diversity. Validate
weight changes by language and query intent; file-only labels can overstate
the benefit of spreading results across files.

An opt-in ignored test replays local code candidate snapshots through this same
scorer. Set `ZG_RANK_REPLAY` to the snapshot directory and explicitly run
`replay_rule_ablation` with `--ignored`. The variable is read only by the test;
production direct/server behavior cannot be changed through it. Internal policy
variants provide baseline, single-feature, and leave-one-out comparisons without
creating a separate ranking implementation.

Candidate entries in `pools.json` accept optional `language` and `signature`
fields from the indexed code metadata. Include both when capturing Go methods
from older indexes so replay can recover a generic receiver from its declaration.
Set `matched_by` to `fts+vector` for hits recalled by both routes. Older snapshots
default to `fts`. Compare `all` with `no_hybrid_discount` to isolate the effect
of the reduced same-file divisor for these hits.

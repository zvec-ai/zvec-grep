# AACR code-review searches

`aacr7` is a retrieval-only diagnostic suite of seven selected code-review
searches from four public PRs. The runner sends the pinned queries directly to
the search tool and scores File and Entity retrieval against reviewed source
evidence.

| ID | PR | Query |
| --- | --- | --- |
| Q02 | [Union #3414](https://github.com/unionlabs/union/pull/3414) | finality_update finalized_header execution timestamp |
| Q03 | [Filament #15217](https://github.com/filamentphp/filament/pull/15217) | TextColumn time method formatting |
| Q04 | Union #3414 | block_timestamp microseconds Aptos |
| Q05 | Union #3414 | EthereumConsensusState timestamp field |
| Q07 | [Timescale #8138](https://github.com/timescale/timescaledb/pull/8138) | compressed table schema creation column order |
| Q09 | Union #3414 | ExecutionPayload timestamp |
| E01 | [Elasticsearch #124403](https://github.com/elastic/elasticsearch/pull/124403) | ListenableFuture addListener implementation already completed |

`data/aacr.json` pins queries, commits, Git trees and index selection. The
source-review record documents how Q07 and E01 were decoded from JSON-shaped
tool inputs. Keep queries from the same PR in the same development/test
partition.

## Gold and scope

Q02–Q05, Q07 and E01 have sixteen File and twenty-three Entity targets. Q09 is an
exact-lookup control with one File and one Entity target, reported separately
and excluded from semantic means. Operational counts include all seven queries.
The PR comparison lists Q09 File Recall@10 and Entity Recall@10 for baseline
and candidate in each retrieval mode. In the comparison JSON, `aacr_scope`
records the query counts and each AACR mode row carries its `lookup_control`.

Gold uses the [shared authoring and matching rules](../../docs/benchmark-gold-authoring-and-matching.md):
source byte ranges, full containment and any complete accepted evidence set.
Scores average five calls per query before averaging queries. Native ranks and
duplicates remain unchanged. A File hit does not establish complete evidence.
Stage diagnostics include all twenty-four Entity targets; use task IDs to inspect
semantic coverage alone. Known retrieval misses remain diagnostic results.

`gold/aacr-review.json` records independent source-review scope and limitations.
Labels were reviewed by AI (exact model unknown), not a human; the sealed
process does not guarantee perfect blindness or exhaustive answers. Q02 covers
the local timestamp read/type chain, Q04 the Hubble conversion and import plus
the `block_timestamp` reads in both Movement modules, and Q05 one Rust type/field
declaration. External time-unit specifications and conditional ABI/protobuf
representations are not mandatory answers. Q07 covers new physical compressed
chunks. E01 covers type identity, entry/fast path, terminal dispatch, and
success/failure callback delivery. Each two-span evidence group requires both
spans. Concurrent-completion retries, wrappers, docs and tests are supplementary.

The contributor retains the sealed review archive identified by filename and
SHA-256 in that summary; obtain it to audit original findings and adjudications.
Public pinned sources suffice to reproduce retrieval. Source excerpts retain
upstream licenses and notices in `gold/aacr-source-licenses.json`; Timescale
includes its TSL terms.

## Reproduction

Use the [shared setup and native-package instructions](../README.md#run-swe-qa20-locally)
and [native build prerequisites](../../../rust/docs/development/building.md).
From the repository root, with a built native tarball:

```sh
python3.12 -m venv .cache/pdf-hr-venv
.cache/pdf-hr-venv/bin/python -m pip install -r benchmarks/zg-retrieval/pdf/hr/requirements.txt
.cache/pdf-hr-venv/bin/python benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --sources-only --cache .cache/pdf-hr-downloads
node --test benchmarks/zg-retrieval/test/*.test.mjs \
  .github/scripts/retrieval-pr-comment.test.mjs

RETRIEVAL_EMBEDDING=local node benchmarks/zg-retrieval/expansion/run.mjs \
  --suite aacr \
  --package /path/to/native-package.tgz \
  --output /path/to/new-results \
  --model-cache /path/to/model-cache \
  --candidate-commit "$(git rev-parse HEAD)" \
  --gold-stages
```

The output directory must not exist. Preparation installs the package, fetches
four pinned repositories and builds fresh indexes. It can download the CPU
`local/potion-code-16m-v2` weights; no cloud embedding API is required. Record
actual package, model and harness hashes from the output when sharing a run.
Gold and review records remain outside searchable repositories.

The shared protocol uses Hybrid, FTS and Vector, five calls each: **105 searches**
(90 semantic, 15 control), Top 10 and full preview. Native ignore rules, frozen
code extensions and the 1,000,000-byte limit remain. Index timeout is 60 minutes
per repository; search timeout is 120 seconds per call. Missing calls and failed
source/model/index identity checks are operational failures, not quality zeros.

The retrieval workflow publishes reports and raw evidence artifacts for 14 days.
A successful aggregate requires verified source audits for all four pinned
repositories and checks each query's corpus. PR comparisons use local embedding
and require matching source and model hashes across baseline and candidate.
The model hash covers the weights and tokenizer by logical filename. Identical
copies from either mirror have the same hash. A cache with conflicting complete
snapshots cannot establish a model identity.
Manual remote runs record the source audit and leave the model artifact hash
unavailable.

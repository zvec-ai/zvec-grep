# AACR code-review searches

`aacr` is a retrieval-only diagnostic suite of 10 code-review queries from seven
public PR snapshots. The runner sends these queries directly to the
search tool and scores File and Entity retrieval against reviewed source evidence.

| ID | PR | Query |
| --- | --- | --- |
| Q02 | [Union #3414](https://github.com/unionlabs/union/pull/3414) | finality_update finalized_header execution timestamp |
| Q03 | [Filament #15217](https://github.com/filamentphp/filament/pull/15217) | TextColumn time method formatting |
| Q04 | Union #3414 | block_timestamp microseconds Aptos |
| Q05 | Union #3414 | EthereumConsensusState timestamp field |
| Q07 | [Timescale #8138](https://github.com/timescale/timescaledb/pull/8138) | compressed table schema creation column order |
| Q09 | Union #3414 | ExecutionPayload timestamp |
| E01 | [Elasticsearch #124403](https://github.com/elastic/elasticsearch/pull/124403) | ListenableFuture addListener implementation already completed |
| Q100 | [GoFr #1681](https://github.com/gofr-dev/gofr/pull/1681) | GetOrDefault config implementation |
| Q42 | [Spring AI Alibaba #869](https://github.com/alibaba/spring-ai-alibaba/pull/869) | setPropertiesFromEnv constructor tool calling properties |
| Q213 | [mpv #15828](https://github.com/mpv-player/mpv/pull/15828) | mp_load_builtin_scripts implementation |

`data/aacr.json` pins queries, commits, Git trees and index selection. The
source-review record documents the recorded tool inputs for Q07, E01, Q100,
Q42 and Q213. Q42 and Q213 use the query field verbatim and take their PR
snapshots from the [AACR source-pack manifest](https://huggingface.co/datasets/osolmaz/aacr-bench-harbor/blob/74ac80e9341637e888588722540fe67ad7f080ea/source-packs/manifest.json).
The source lock and Gold digests identify each dataset revision. Use the
matching harness commit to review historical artifacts. Keep queries from the
same PR in the same development/test partition.

## Gold and scope

Eight semantic queries feed the quality means. Q09 and Q213 are reported
individually as exact-lookup controls, each with one File and one Entity target.
Operational counts include every query.
The PR comparison lists File Recall@10 and Entity Recall@10 for each control,
version and retrieval mode. In the comparison JSON, `aacr_scope` records the
query counts. Each AACR mode row stores Q09 in `lookup_control` and Q213 in
`additional_lookup_controls`.

Gold uses the [shared authoring and matching rules](../../docs/benchmark-gold-authoring-and-matching.md):
source byte ranges, full containment and any complete accepted evidence set.
Scores average five calls per query before averaging queries. Native ranks and
duplicates remain unchanged. A File hit does not establish complete evidence.
Stage diagnostics include every Entity target. Use task IDs to inspect semantic
coverage.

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
Q100 covers the production `(*EnvLoader).GetOrDefault` implementation and its
handling of environment values. The probe switch's call site was already known
when the reviewer issued the query.
Q42 covers `CommonToolCallProperties.setPropertiesFromEnv` and every direct
constructor call in the pinned Java source. Each constructor illustrates one
use of the shared method. Recall measures coverage across the ten reviewed
files and source targets. Q213 covers the complete `mp_load_builtin_scripts`
definition in `player/scripting.c`. The declaration and call site provide
context outside the Gold.

The Q42 saved-run diagnostic measures Top 10 coverage of service-specific
constructors that pass API key or secret environment variable names. The two
groups are listed in `gold/aacr-review.json`. A group hits when any member
appears in the final Top 10. File and Entity hits are counted separately over
five calls per mode. The shared method, AliTranslate's constructor with generic
names, and Bing Search's token constructor remain in the ten-target Gold.

The contributor retains the review archives identified by filename and SHA-256
in that summary. They contain the original findings and adjudications.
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

Use a new output directory. Preparation installs the package, fetches the
pinned repositories and builds fresh indexes. It can download the CPU
`local/potion-code-16m-v2` weights; no cloud embedding API is required. Record
actual package, model and harness hashes from the output when sharing a run.
Gold and review records remain outside searchable repositories.

The shared protocol uses Hybrid, FTS and Vector with five calls per query and
mode, Top 10 and full preview. Indexing uses native ignore rules, frozen code
extensions and the 1,000,000-byte limit. Index timeout is 60 minutes
per repository; search timeout is 120 seconds per call. Missing calls and failed
source/model/index identity checks are operational failures, not quality zeros.

The retrieval workflow publishes reports and raw evidence artifacts for 14 days.
A successful aggregate requires verified source audits for all pinned
repositories and checks each query's corpus. PR comparisons use local embedding
and require matching source and model hashes across baseline and candidate.
The model hash covers the weights and tokenizer by logical filename. Identical
copies from either mirror have the same hash. A cache with conflicting complete
snapshots cannot establish a model identity.
Manual remote runs record the source audit and leave the model artifact hash
unavailable.

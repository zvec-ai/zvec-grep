# Retrieval-only QA pairs: fields and scoring details

Use this reference when preparing data or writing scoring code. For the core rules, see the [authoring and matching guidelines](benchmark-gold-authoring-and-matching.md).

## Authoring and review

- The annotator and reviewer each read the question and source first, then use reference answers to check for gaps.
- Record the annotation sources, their versions, the scope covered, and the generation method, including LLM use.
- Check target relevance and reconcile the Gold with all known labels in those sources. Record known omissions and unresolved items; exhaustive whole-corpus judgment is not an evaluation prerequisite.
- Do not inspect the evaluated tool's name, retrieval ranks, or scores while authoring or reviewing.
- Reference answers, Gold, and reports must not be searchable. The original source code that Gold points to remains searchable.
- Record the File containing each Entity. Verify File and Entity targets separately.
- Do not list the same Gold target more than once because it has aliases or appears in multiple code fragments.
- When both a class and one of its methods are in Gold, explain which fact each supports.
- When several code locations must be used together, or can substitute for one another, record how they support the specific fact.
- Record why candidates were excluded or still need verification. Do not include them in Gold.
- For questions with multiple interpretations, keep evidence for each interpretation. Exclude the question from aggregate results until the scoring rules are settled.
- Save rewritten questions as a separate version.

## Reading and matching results

### File

- Agree on path separators and the project root before evaluation.
- Convert paths to repository-relative paths, preserving case.
- When removing the root prefix, match complete directory names rather than just the first few characters.
- A matching filename or path suffix alone does not count as a hit.
- Paths outside the project directory are invalid.
- If the root is unclear or several files could match, record the match as uncertain.

### Entity

- Internal IDs, names, and aliases help locate a target but do not prove a hit on their own.
- Match the repository version and full file path, then check that the retrieved Entity's `content` contains the Gold target's full source range.
- Partial overlap is a miss. A returned class may match every Gold method whose full range it contains.
- One result may match several Gold targets. Give each target its first matching result's rank; do not split or renumber results.
- Use reliable source ranges for retrieved content. Reading a source file during verification does not make the whole file a retrieved result.
- MCP source ranges describe the retrieved Entity before formatting. For code, compare inclusive lines. A hit requires the result to start on or before the first Gold line and end on or after the last, even for single-line targets. Ignore columns.
- For passages, require full containment of the verified UTF-8 byte range. If the required coordinates are unavailable, leave the affected score unknown.
- When a response explicitly returns the full Entity, its content can be aligned to the pinned source to verify the coordinates. Require an unambiguous alignment. An excerpt cannot establish the full Entity's boundaries.
- Changing `preview` between full and short must not change Entity scores for the same retrieved content. Preview text, indentation and truncation do not determine a hit.
- Do not regenerate Gold using the parser under evaluation.

For targets with alternative evidence groups, keep the document ID separate
from each group's ID. All spans in one group must be covered, but any complete
group is sufficient. Each span must fit within one returned Entity; different
spans may be covered by different results. Do not require intervening text or
combine incomplete groups. The target's rank is the earliest position where
one group becomes complete. Count that target once for Recall and nDCG, even
when several groups are found.

### Order and scoring eligibility

- Specify which result group to use and how to read its order in advance. Do not adjust these choices based on Gold.
- Duplicate results keep their original positions. Do not remove them and pull later results into the top K.
- Score against the declared Gold version and annotation scope. Recall measures the fraction of those targets retrieved, not coverage of every possible answer in the corpus. Identify diagnostic results and annotation limitations explicitly.
- The first K results must be complete, or there must be evidence that the tool returned all available results.
- If uncertainty could change a metric, leave that metric unscored rather than assigning zero.
- Record failures, missing data, parsing errors, limit violations, and valid misses separately.
- Keep the first-hit rank for each run. Do not use 0 or K+1 for a miss.

## nDCG@K calculation

Each distinct Gold target contributes `1 / log2(rank + 1)` only at its first hit.
Sum these contributions within the first K results to obtain DCG. Several Entity
targets may contribute at the same result rank.

Divide DCG by the ideal score (IDCG):

- **File:** place `min(K, number of Gold files)` distinct correct files at the top of the ranking, with one target per rank.
- **Entity:** count Gold targets in each file and sort these counts from largest to smallest. At ideal rank `i`, one result covers every Gold target in that file. IDCG is the sum of `count[i] / log2(i + 1)` over the first K files.

Entity IDCG uses the fixed Gold to define an upper bound on coverage, independent
of parser boundaries and the current retrieval results. Both scores stay within
0–1. The File calculation is unchanged.

## Reporting and version changes

Result tables show scores only. Scored/eligible counts stay in machine-readable
reports, not in cells or surrounding text.

Keep the following in machine-readable reports:

- The number of scored questions and calls for each metric, and the proportion of questions with usable Gold.
- Reasons for leaving results unscored, plus counts of failures and missing data.
- The questions that can be scored for both versions being compared.
- Latency for the first call and subsequent calls separately.
- Whether repeated runs of the same question produce the same ranking and returned content.

Report rescoring saved responses separately from scoring new retrieval runs.

Preserve historical File metrics, the old rules that match code start and end positions, and their failure handling in their original versions.

When Gold or scoring rules change, recalculate both sides using the same new rules. List any information missing from historical records.

Reports record the Gold checksum, scoring version and range unit for each suite.
Retain earlier scores and recompute both versions before comparing them under
these rules. Rescoring historical responses is not a new retrieval run.

When source targets move, are renamed, split, merged, or deleted, review them again and publish a new Gold version.

When missing correct targets are found, verify their source evidence, publish a new Gold version, and rescore both sides. Keep the previous version and results.

The suite README must list the metrics and K values actually supported, and the scoring code version.

When writing or changing scoring code, check full and partial coverage, multiple Gold targets in one result, duplicate results, unchanged retrieval with different previews, and missing range evidence.

## Fields to save

Checksums help detect changes to saved content.

| Category | Contents |
| --- | --- |
| Question | Original text, question set version, and text checksum. |
| Source code | Full commit ID, source archive checksum, allowed search files, and filtering conditions. |
| File Gold | Repository-relative path, evidence location, relevance rationale, and checksums for the file and evidence content. |
| Entity Gold | Containing file, type, full name, source range, key code, and its checksum. |
| Non-unique names | Containing class, enclosing function, or other information that distinguishes targets with the same name. |
| Annotation record | Sources and versions, covered scope, generation method, rules, and supporting evidence. |
| Unresolved items | Known omissions, disputed interpretations, and targets without enough evidence; record reasons separately for File and Entity. |
| Run configuration | Invocation entry point, model and retrieval settings, output format, K values, and result count and length limits. |
| Returned content | Raw responses, retrieved content's source ranges, preview settings, and display truncation. |

Use these position and checksum conventions:

- Line numbers start at 1 and include both endpoints.
- Byte offsets start at 0; the end offset is excluded.
- Encode the original question as UTF-8 and calculate its checksum with SHA-256.
- Calculate file and source fragment checksums from the original bytes, without first changing whitespace or line endings.

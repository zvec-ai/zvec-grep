# Retrieval-only benchmark

Apply the [benchmark rules](../AGENTS.md) and [QA authoring and matching guide](../docs/benchmark-gold-authoring-and-matching.md) to this suite.

## Reviewing questions and Gold

- Read the original query and check its premise against the pinned source. If the source contradicts it, record the dispute and evidence. Keep the query in the run and explain any exclusion from reviewed scores.
- Check File and Entity targets separately. Cite the source location that answers the question. For example, a query about a documented API guarantee needs the relevant documentation. A caller or an implementation that shares the keywords may only provide context.
- Check for missing answers in the declared annotation sources. Distinguish direct evidence from supporting material. State which alternatives are interchangeable and which pieces must be retrieved together. Record unresolved spans without guessing.
- Never derive Gold from a search engine's rankings. If saved results suggest an omission, review the source independently of mode and rank, record the review scope and retain the published labels.

## Changing scoring or reports

- Match the full repository-relative path and preserve native ranks. Keep legacy matching confined to explicitly labeled historical comparisons. Do not tune labels, exclusions or scoring to favor a mode.
- Keep each metric's denominator and reasons for unscored cases in JSON. Show scores in comparison tables. Assign zero only to a confirmed miss in valid results.
- Check that stage evidence belongs to the same Gold and raw responses as the report. When it cannot be verified, show unavailable coverage and preserve the retrieval scores.
- Cover a correction with both a true match and a plausible false match, or a valid and an invalid artifact for report changes. Run the relevant suite tests.
- Version changes to questions, Gold or scoring semantics. In the PR, cite the evidence, explain which results change and compare old and new rules on identical saved responses when available. Describe any limits of the replay. Do not attribute rescoring gains to the search engine.

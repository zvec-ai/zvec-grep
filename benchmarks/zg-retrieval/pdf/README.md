# PDF retrieval benchmark

The [ViDoRe v3 HR CI suite](hr/README.md) searches all 14 original PDFs and
1,110 physical pages. PR comparisons use the fixed `small` profile: 50 original
English queries and 150 calls per candidate. Manual runs can select `full`:
318 queries and 954 calls. Both profiles retain all original page judgments for
their selected questions and appear in the shared reports and HTML trace.

For other datasets, use the [independent page evaluator](page-evaluation.md).
It accepts explicit corpus, manifest, queries and page-qrels inputs, preserves
native retrieval order, and scores distinct page ranks. It also supports replay
of saved raw responses without querying the product again.

The historical 8-PDF, 20-query text-evidence pilot, its frozen inputs and
reproduction instructions are preserved at
[commit `837a2dba455359ca72d3630245ea4a649185652a`](https://github.com/zvec-ai/zvec-grep/blob/837a2dba455359ca72d3630245ea4a649185652a/benchmarks/zg-retrieval/pdf/README.md).
Its entity/Source-containment scores use a different protocol from the current
page evaluator. Existing local experiment evidence remains in
`.cache/pdf-retrieval-latest/`; it is not included in the source repository.

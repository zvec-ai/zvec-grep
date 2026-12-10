The frozen HR records come from **ViDoRe v3**, dataset
`vidore/vidore_v3_hr`, revision
`0cdf0979f2c5a0fd3e335e6373b9da48a9fe3bc3`.

Attribution: ViDoRe v3 authors and the European Union reports' authors and
publishers. The dataset is licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
Original publisher URLs and per-document licenses are retained in
the generated `manifest.frozen.json`. Original PDFs are downloaded from this pinned dataset
revision and are not included in Git.

The preparation selects every original English query and its complete relevance
annotations. Query text, answers, grades, bounding boxes, annotator identifiers
and content-type labels are retained without corrections. Scoring inputs project
original IDs and grades into the page evaluator's JSON format. Corpus page
numbers are converted from zero-based to one-based physical PDF pages. These
transformations and the upstream source hashes are recorded in `source.lock.json`.

The frozen records are imported upstream annotations, not a new independent
human adjudication or a claim of exhaustive answer coverage. Keep `source-records/`
and the scoring-side queries/qrels outside the searchable `corpus/` directory.

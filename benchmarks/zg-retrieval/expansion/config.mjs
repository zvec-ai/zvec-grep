export const PILOT_PROTOCOL = "retrieval-pilots-mcp-full-v1";
export const PILOT_PREVIEW = "full";
export const PILOT_QA_SCORING = Object.freeze({
  version: 2,
  entity_match: "contains",
  range: "source_bytes",
  evidence_sets: "any_complete_set",
});
export const PILOT_FILE_RECALL_METRICS = [1, 5, 10].map(
  (k) => `file_recall_at_${k}`,
);

// Suite metadata lives here; original queries, gold labels, and source hashes
// remain in the corresponding data/*.json lock files.
// targetKind selects document qrels or unique source-file paths; a null
// breakdownBy omits the grouped score table; a null ftsLang preserves zg's
// default FTS settings instead of passing --fts-lang.
export const PILOT_SUITES = {
  beir: {
    suite: "beir20",
    goldVersion: 2,
    lockFile: "beir20.json",
    taskCount: 20,
    model: "local/bekko-256-int8",
    ftsLang: null,
    targetKind: "qrels",
    breakdownBy: "dataset",
    indexTimeoutMinutes: 180,
    report: {
      comparison: "BEIR",
      title: "BEIR / four datasets (test)",
      overview: "BEIR / four datasets",
      note: [
        "BEIR uses original test queries and qrels with each dataset's complete corpus.",
        "Each document is one Markdown file. ArguAna excludes the query's own",
        "corpus document before indexing. Original graded qrels are retained;",
        "current file metrics treat every positive grade as relevant.",
      ].join(" "),
    },
  },
  duretrieval: {
    suite: "duretrieval10",
    goldVersion: 1,
    lockFile: "duretrieval10.json",
    taskCount: 10,
    model: "local/bekko-256-int8",
    ftsLang: "zh",
    targetKind: "qrels",
    breakdownBy: null,
    indexTimeoutMinutes: 300,
    report: {
      comparison: "DuRetrieval",
      title: "DuRetrieval (C-MTEB dev)",
      overview: "DuRetrieval / Chinese web search",
      note: [
        "DuRetrieval uses ten unchanged Chinese dev queries and qrels against",
        "the complete pinned C-MTEB corpus subset, one passage per Markdown file.",
        "These pilot scores are not official full-corpus DuReader scores.",
      ].join(" "),
    },
  },
  quarry: {
    suite: "quarry20",
    goldVersion: 1,
    lockFile: "quarry20.json",
    taskCount: 20,
    model: "local/potion-code-16m-v2",
    ftsLang: null,
    targetKind: "positive_units",
    breakdownBy: "language",
    indexTimeoutMinutes: 40,
    fileExtensions: {
      Go: "go",
      Python: "py",
      Rust: "rs",
      JavaScript: "js",
      TypeScript: "ts",
      Java: "java",
      "C#": "cs",
      C: "c",
    },
    report: {
      comparison: "Quarry",
      title: "Quarry / eight languages (preimage)",
      overview: "Quarry / eight languages",
      note: [
        "Quarry's function-level positives are projected to unique files.",
        "These are pilot file metrics, not the official Quarry function recall.",
      ].join(" "),
    },
  },
  aacr: {
    suite: "aacr7",
    goldVersion: 2,
    lockFile: "aacr.json",
    taskCount: 7,
    model: "local/potion-code-16m-v2",
    ftsLang: null,
    targetKind: "positive_units",
    breakdownBy: "repository",
    indexTimeoutMinutes: 60,
    fileExtensions: {
      PHP: "php",
      Rust: "rs",
      Python: "py",
      C: "c",
      Go: "go",
      Java: "java",
    },
    report: {
      comparison: "AACR traces",
      title: "AACR search traces (seven enabled queries)",
      overview: "AACR / natural code-review searches",
      note: "Six semantic diagnostics; one exact-lookup control reported separately. Source-reviewed AI labels are scoped development evidence, not exhaustive answers or OCR review scores.",
    },
  },
};

export const PILOT_NAMES = Object.keys(PILOT_SUITES);
// Reports carry the pinned suite ID, while CLI arguments and CI jobs use names.
export const PILOT_SUITES_BY_ID = Object.fromEntries(
  Object.values(PILOT_SUITES).map((config) => [config.suite, config]),
);

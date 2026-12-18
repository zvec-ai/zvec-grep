export const PILOT_PROTOCOL = "retrieval-pilots-mcp-full-v1";
export const PILOT_PREVIEW = "full";
export const AACR_LOOKUP_CONTROLS = ["Q09", "Q213"];
export const LEGACY_PILOT_QA_SCORING = Object.freeze({
  version: 2,
  entity_match: "contains",
  range: "source_bytes",
  evidence_sets: "any_complete_set",
});
export const PILOT_QA_SCORING = Object.freeze({
  ...LEGACY_PILOT_QA_SCORING,
  version: 3,
  file_match: "exact_relative_path",
  evidence_roles_version: 1,
});
export const PILOT_FILE_RECALL_METRICS = [1, 5, 10].map(
  (k) => `file_recall_at_${k}`,
);

// Suite metadata lives here; original queries, gold labels, and source hashes
// remain in the corresponding data/*.json lock files.
// targetKind selects document qrels or unique source-file paths; a null
// breakdownBy omits the grouped score table.
export const PILOT_SUITES = {
  beir: {
    suite: "beir20",
    goldVersion: 2,
    lockFile: "beir20.json",
    taskCount: 20,
    model: "local/bekko-256-int8",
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
    baseGoldVersion: 1,
    goldVersion: 2,
    lockFile: "duretrieval10.json",
    taskCount: 10,
    model: "local/bekko-256-int8",
    targetKind: "qrels",
    breakdownBy: null,
    indexTimeoutMinutes: 300,
    report: {
      comparison: "DuRetrieval",
      title: "DuRetrieval (C-MTEB dev)",
      overview: "DuRetrieval / Chinese web search",
      note: [
        "DuRetrieval keeps ten original Chinese dev queries and all published File positives.",
        "Gold v2 adds one passage and leaves one unattributed address unscored at Entity level.",
        "These pilot scores are not official full-corpus DuReader scores.",
      ].join(" "),
    },
  },
  quarry: {
    suite: "quarry20",
    baseGoldVersion: 1,
    goldVersion: 3,
    lockFile: "quarry20.json",
    legacyNote:
      "Quarry projects original preimage functions to files. These are pilot file metrics, not the official Quarry function recall.",
    taskCount: 20,
    model: "local/potion-code-16m-v2",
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
        "Quarry Gold includes reviewed declarations, comments and error handling.",
        "These are pilot file metrics, not the official Quarry function recall.",
      ].join(" "),
    },
  },
  aacr: {
    suite: "aacr",
    goldVersion: 2,
    lockFile: "aacr.json",
    taskCount: 10,
    model: "local/potion-code-16m-v2",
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
      title: "AACR search traces",
      overview: "AACR / natural code-review searches",
      note: "Semantic diagnostics use source-reviewed AI labels. Q09 and Q213 are reported separately as exact-lookup controls.",
    },
  },
};

export const PILOT_NAMES = Object.keys(PILOT_SUITES);
// Reports carry the pinned suite ID, while CLI arguments and CI jobs use names.
export const PILOT_SUITES_BY_ID = Object.fromEntries(
  Object.values(PILOT_SUITES).map((config) => [config.suite, config]),
);

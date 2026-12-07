import { PAGE_PROTOCOL } from "../../pdf/page-ranking.mjs";
import { getPdfProfile } from "../../pdf/hr/profiles.mjs";
import {
  PDF_MODEL,
  PDF_MODES,
  PDF_PROTOCOL,
  PDF_REPETITIONS,
  PDF_SCORING,
  summarizePdfRows,
} from "../../reports/pdf.mjs";

// Frozen profile population, tiny synthetic returned runs. No PDF/model access.
export function pdfReport(
  candidateCommit = "a".repeat(40),
  firstRank = 1,
  profile = "full",
) {
  const selected = getPdfProfile(profile);
  const fullGold = getPdfProfile("full").gold;
  const fullFiles = [
    ...new Set([...fullGold.values()].flat().map((g) => g.path)),
  ];
  const rows = PDF_MODES.flatMap((mode) =>
    selected.queries.map(({ id, query }) => {
      const gold = selected.gold.get(id);
      const target = gold[0];
      const goldFiles = new Set(gold.map((g) => g.path));
      const nonGoldFile = fullFiles.find((path) => !goldFiles.has(path));
      const negatives = [
        ...new Map(
          [...fullGold.values()].flat().map((g) => [g.id, g]),
        ).values(),
      ].filter((g) => !gold.some((item) => item.id === g.id));
      const ordered =
        firstRank === null
          ? []
          : [...negatives.slice(0, firstRank - 1).map((g) => g.id), target.id];
      const ideal = [...gold]
        .sort((a, b) => b.grade - a.grade)
        .slice(0, 10)
        .reduce((sum, g, i) => sum + g.grade / Math.log2(i + 2), 0);
      const hit = firstRank !== null && firstRank <= 10;
      const call = {
        status: "success",
        latency_ms: 12,
        output_bytes: 2048,
        native_top10: Array.from(
          { length: firstRank === null ? 0 : Math.min(firstRank, 10) },
          (_, index) => ({
            rank: index + 1,
            path: index + 1 === firstRank ? target.path : nonGoldFile,
          }),
        ),
        file_first_hit_rank: firstRank,
        ordered_page_ids: ordered,
        evidence: {
          path: `evidence/${id}-${mode}.json.gz`,
          sha256: "d".repeat(64),
        },
        gold: gold.map((g) => ({
          ...g,
          page_rank: g.id === target.id ? firstRank : null,
          native_entity_rank: g.id === target.id ? firstRank : null,
          selected_entity_rank: g.id === target.id ? firstRank : null,
          source: g.id === target.id && firstRank !== null ? "matched" : null,
        })),
        metrics: {
          file_mrr_at_10: hit ? 1 / firstRank : 0,
          page_recall_at_10: hit ? 1 / gold.length : 0,
          page_mrr_at_10: hit ? 1 / firstRank : 0,
          page_ndcg_at_10: hit
            ? target.grade / Math.log2(firstRank + 1) / ideal
            : 0,
          page_recall_at_100: firstRank === null ? 0 : 1 / gold.length,
          page_recip_rank: firstRank === null ? 0 : 1 / firstRank,
        },
      };
      return {
        task_id: id,
        query,
        mode,
        calls: Array.from({ length: PDF_REPETITIONS }, (_, i) => ({
          ...structuredClone(call),
          repetition: i + 1,
        })),
      };
    }),
  );
  return {
    schema_version: 1,
    kind: "pdf-retrieval-suite",
    suite: "vidore-v3-hr",
    protocol: PDF_PROTOCOL,
    profile,
    page_protocol: {
      ...PAGE_PROTOCOL,
      modes: [...PDF_MODES],
      repetitions: PDF_REPETITIONS,
    },
    model: PDF_MODEL,
    model_identity: { kind: "local-artifacts", sha256: "e".repeat(64) },
    candidate_commit: candidateCommit,
    repetitions: PDF_REPETITIONS,
    inputs: { ...selected.inputs },
    corpus: { ...selected.corpus },
    scoring: structuredClone(PDF_SCORING),
    scoring_runs: PDF_MODES.map((mode) => ({
      mode,
      repetition: 1,
      path: `metrics/${mode}-rep-1.json`,
      sha256: "f".repeat(64),
    })),
    queries: structuredClone(selected.queries),
    rows,
    summary: summarizePdfRows(rows, profile),
    status: "success",
    failures: [],
    stage_capture: {
      requested: true,
      available: false,
      reason: "PDF CLI adapter does not capture internal retrieval stages",
    },
  };
}

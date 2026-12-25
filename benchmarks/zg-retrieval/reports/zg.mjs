import { ZG_MODES } from "./validation.mjs";
import { goldStagesMarkdown } from "./gold-stages.mjs";

const display = (value) => (Number.isFinite(value) ? value.toFixed(4) : "N/A");

export const QA_RECALL_METRICS = [1, 5, 10].map((k) => [
  `Recall@${k}`,
  `recall_at_${k}`,
]);

export const QA_ENTITY_METRICS = [
  ...[1, 5, 10].map((k) => [`Hit@${k}`, `hit_at_${k}`]),
  ...QA_RECALL_METRICS,
  ["MRR@10", "mrr_at_10"],
  ["nDCG@10", "ndcg_at_10"],
];

export function evidenceMarkdown(rows = []) {
  const reviewed = rows.filter((row) => row.evidence_roles);
  if (!reviewed.length) return [];
  const pct = (value) =>
    Number.isFinite(value) ? `${(100 * value).toFixed(2)}%` : "N/A";
  return [
    "",
    "### Reviewed evidence groups",
    "",
    "Selected queries only. Any one alternative satisfies a group. Supporting examples and call paths count separately. These diagnostics do not change Entity scores.",
    "",
    "| Question | Mode | Direct groups | Direct R@10 | Support groups | Support R@10 |",
    "| --- | --- | ---: | ---: | ---: | ---: |",
    ...reviewed.map(
      ({ task_id, mode, evidence_roles: r }) =>
        `| ${task_id} | ${mode} | ${r.direct_groups.length} | ${pct(r.direct_recall_at_10)} | ${r.support_groups.length} | ${pct(r.support_recall_at_10)} |`,
    ),
  ];
}

export function qaMetricCell(level, metric, eligible) {
  if (eligible == null || eligible === 0) return "N/A";
  const count = level?.metric_task_counts?.[metric];
  return count > 0 ? display(level?.[metric]) : "N/A";
}

export function qaPercentCell(level, metric, eligible) {
  if (eligible == null || eligible === 0) return "N/A";
  const count = level?.metric_task_counts?.[metric];
  return count > 0 && Number.isFinite(level?.[metric])
    ? `${(level[metric] * 100).toFixed(2)}%`
    : "N/A";
}

/** Keep diagnostic QA results separate from the existing File metrics. */
export function qaRetrievalMarkdown(entries, expectedQuestions) {
  if (!entries.some(([, qa]) => qa)) return [];
  const scopes = [
    ["formal", "Formal"],
    ["diagnostic", "Diagnostic"],
  ].filter(([scope]) =>
    entries.some(([, qa]) => qa?.[scope]?.eligible_tasks > 0),
  );
  const lines = [
    "",
    "## QA File and Entity retrieval",
    "",
    "Cells show percentages. Unknown results remain N/A. Diagnostic scores do not establish formal Entity performance.",
    "",
    ...(scopes.some(([scope]) => scope === "formal")
      ? []
      : [
          "Formal QA scores are unavailable: Gold must pass correctness and completeness review.",
          "",
        ]),
  ];
  const table = (metrics) => {
    const rows = [
      `| Scope | Arm | Level | ${metrics.map(([label]) => label).join(" | ")} |`,
      `| --- | --- | --- | ${metrics.map(() => "---:").join(" | ")} |`,
    ];
    for (const [scope, label] of scopes)
      for (const [arm, qa] of entries) {
        const group = qa?.[scope];
        const eligible = group?.eligible_tasks;
        for (const [level, name] of [
          ["file", "File"],
          ["entity", "Entity"],
        ])
          rows.push(
            `| ${label} | ${arm} | ${name} | ${metrics.map(([, metric]) => qaPercentCell(group?.[level], metric, eligible)).join(" | ")} |`,
          );
      }
    return rows;
  };
  if (scopes.length)
    lines.push(
      ...table(QA_RECALL_METRICS),
      "",
      "<details>",
      "<summary>All File and Entity metrics</summary>",
      "",
      ...table(QA_ENTITY_METRICS),
      "",
      "Each question needs five computable calls for a metric. Scores average those calls, then weight questions equally, including QA nDCG.",
      "",
      "</details>",
    );
  lines.push(
    "",
    ...entries
      .filter(([, qa]) => qa)
      .map(
        ([arm, qa]) =>
          `${arm}: QA scoring unavailable for ${qa.unavailable_tasks.length}/${qa.planned_tasks ?? expectedQuestions} questions. Reasons and matching evidence are retained in the JSON report.`,
      ),
  );
  return lines;
}

export function markdownReport(report) {
  const modeEntries = ZG_MODES.map((mode) => [
    `zg-${mode}`,
    report.modes[mode],
  ]);
  const queryCount =
    report.expected_task_ids?.length ??
    new Set(report.tasks.map((row) => row.task_id)).size;
  const repoCount = new Set(report.repositories.map((repo) => repo.repository))
    .size;
  const lines = [
    "# zg Retrieval-only",
    "",
    `Status: **${report.integrity_passed ? "PASS" : "FAIL"}**. Dataset: **${queryCount} original questions / ${repoCount} repositories**. Quality: **mean of five calls per question and mode; Rust MCP full presentation**. Five repetitions are stability observations, not additional questions.`,
    "",
    "| Arm | Coverage | Stable Top 10 | File Hit@1 | File Hit@5 | File Hit@10 | File MRR@10 | nDCG@10 | Output mean (KiB) | Avg RT (ms) | P50 RT (ms) |",
    "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ...modeEntries.map(([label, entry]) => {
      const file = entry?.file_retrieval,
        ndcg = entry?.ndcg?.repository_macro;
      return file && ndcg
        ? `| ${label} | ${file.scored_tasks}/${queryCount} questions; ${entry.ndcg.repository_count}/${repoCount} repositories | ${entry.ranking_repeatable_tasks}/${file.scored_tasks} | ${display(file.hit_at_1)} | ${display(file.hit_at_5)} | ${display(file.hit_at_10)} | ${display(file.mrr_at_10)} | ${display(ndcg.ndcg_at_10)} | ${display(entry?.measurements?.output_bytes_mean == null ? null : entry.measurements.output_bytes_mean / 1024)} | ${display(entry?.measurements?.latency_ms_mean)} | ${display(entry?.measurements?.latency_ms_p50)} |`
        : `| ${label} | 0/${queryCount} questions | N/A — invalid experiment | N/A | N/A | N/A | N/A | N/A | N/A | N/A | N/A |`;
    }),
    "",
    "File Hit@1/5/10 and MRR@10 give every valid question equal weight, including misses and product-error zeros. nDCG@10 first averages valid questions within each represented repository, then weights those repositories equally. Invalid evidence is excluded, never scored as zero; partial scores are diagnostic and cannot be compared directly with complete 20-question scores. All five metrics use the same frozen accepted-file targets and native result ranks; repeated chunks consume ranks without file deduplication. Finding a file does not establish sufficient answer evidence.",
    "",
    "Hybrid, fts and vector use the Rust public MCP full presentation on the same frozen repository index with the original query and Top-10 limit. Every request explicitly sets preview to full, preserving all available content of each retrieved item. Presentation text and output length do not affect the five file-ranking metrics. Quality thresholds are report-only.",
    ...qaRetrievalMarkdown(
      modeEntries.map(([label, entry]) => [label, entry?.qa_retrieval]),
      queryCount,
    ),
    ...evidenceMarkdown(report.tasks),
  ];
  lines.push(
    "",
    "<details>",
    "<summary>Per-question results and captured responses</summary>",
    "",
    "| Question / arm | Stable Top 10 | Hit@10 calls | File Hit@1 | File Hit@5 | File Hit@10 | File RR@10 | nDCG@10 | Status | Response |",
    "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ...report.tasks.map(
      (row) =>
        `| ${row.task_id} / zg-${row.mode} | ${row.ranking_repeatable == null ? "N/A" : row.ranking_repeatable ? "Yes" : "No"} | ${row.quality_mean ? `${row.quality_mean.hit_at_10_calls}/5` : "N/A"} | ${display(row.quality_mean?.file.hit_at_1)} | ${display(row.quality_mean?.file.hit_at_5)} | ${display(row.quality_mean?.file.hit_at_10)} | ${display(row.quality_mean?.file.rr_at_10)} | ${display(row.quality_mean?.ndcg_at_10)} | ${row.status} | [response](${row.raw_path}) |`,
    ),
    "",
    "</details>",
    "",
    ...modeEntries.map(
      ([label, entry]) =>
        `${label}: output uses **${entry?.measurements?.output_sample_count ?? 0}** successful fifth-call responses; Avg RT and P50 RT use **${entry?.measurements?.latency_sample_count ?? 0}** successful valid calls. Output is public UTF-8 bytes / 1024, not model tokens. Latency includes engine/session load and fixed-order cache effects; no cross-environment speed claim is made.`,
    ),
    "",
    "Raw run metadata, public result items, target ranks, preparation evidence, corpus/model/index identities and per-call observations are retained in the JSON artifacts. Isolated invalid task/mode observations are excluded from partial aggregates; global integrity errors withhold aggregate quality. Product failures retain zero credit and fail operational integrity.",
  );
  const failed = report.tasks.filter((row) => row.status === "harness_invalid");
  if (failed.length)
    lines.push(
      "",
      "Invalid task/mode observations:",
      "",
      ...failed.map(
        (row) =>
          `- ${row.task_id} / zg-${row.mode}: ${row.invalid_reason.replaceAll("\n", " ")}`,
      ),
    );
  if (report.product_error_calls)
    lines.push("", `Product-error calls: **${report.product_error_calls}**.`);
  if (report.integrity_errors.length)
    lines.push(
      "",
      "Invalid experiment:",
      "",
      ...report.integrity_errors.map(
        (reason) => `- ${reason.replaceAll("\n", " ")}`,
      ),
    );
  lines.push(...goldStagesMarkdown(report));
  return lines.join("\n") + "\n";
}

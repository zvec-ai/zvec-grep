import { CUTOFFS } from "./score.mjs";

const mean = (xs) =>
  xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length : null;
const percentile = (xs, p) =>
  xs.length
    ? [...xs].sort((a, b) => a - b)[Math.ceil(p * xs.length) - 1]
    : null;
const METRICS = [...CUTOFFS.map((k) => `recall_at_${k}`), "mrr_at_10"];
const callMetric = (key) => (key === "mrr_at_10" ? "rr_at_10" : key);

export function summarize(report, lock) {
  return report.protocol.modes.map((mode) => {
    const tasks = lock.tasks.map((task) => {
      const calls = report.calls.filter(
        (c) => c.mode === mode && c.task_id === task.id,
      );
      const complete =
        report.integrity === "verified" &&
        calls.length === report.protocol.repetitions &&
        calls.every((c) => c.score);
      const value = (level, metric) => {
        const values = complete
          ? calls.map((c) => c.score[level][callMetric(metric)])
          : [];
        return values.length && values.every(Number.isFinite)
          ? mean(values)
          : null;
      };
      return {
        task_id: task.id,
        complete,
        file: { mrr_at_10: value("file", "mrr_at_10") },
        page: Object.fromEntries(METRICS.map((m) => [m, value("page", m)])),
        entity: Object.fromEntries(METRICS.map((m) => [m, value("entity", m)])),
        stable:
          complete && calls.every((c) => c.execution_status === "success")
            ? new Set(
                calls.map((c) =>
                  JSON.stringify(
                    c.items.map(({ rank, path, pages, boxes }) => ({
                      rank,
                      path,
                      pages,
                      boxes,
                    })),
                  ),
                ),
              ).size === 1
            : null,
      };
    });
    const complete = tasks.filter((t) => t.complete);
    const level = (key, metrics) =>
      Object.fromEntries(
        metrics.map((m) => [
          m,
          mean(complete.map((t) => t[key][m]).filter(Number.isFinite)),
        ]),
      );
    const latencies =
      report.integrity === "verified"
        ? report.calls
            .filter(
              (c) =>
                c.mode === mode && c.execution_status === "success" && c.score,
            )
            .map((c) => c.elapsed_ms)
        : [];
    return {
      mode,
      planned: tasks.length,
      completed: complete.length,
      stable: complete.filter((t) => t.stable).length,
      file: level("file", ["mrr_at_10"]),
      page: level("page", METRICS),
      entity: {
        ...level("entity", METRICS),
        eligible_tasks: complete.filter((t) =>
          METRICS.every((m) => Number.isFinite(t.entity[m])),
        ).length,
        metric_eligible_tasks: Object.fromEntries(
          METRICS.map((m) => [
            m,
            complete.filter((t) => Number.isFinite(t.entity[m])).length,
          ]),
        ),
      },
      latency_ms: {
        count: latencies.length,
        mean: mean(latencies),
        p50: percentile(latencies, 0.5),
        p95: percentile(latencies, 0.95),
      },
      tasks,
    };
  });
}

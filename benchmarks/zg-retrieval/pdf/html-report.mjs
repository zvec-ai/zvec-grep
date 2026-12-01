import assert from "node:assert/strict";
import { CONTRACT } from "./score.mjs";

const e = (s) =>
  String(s ?? "").replace(
    /[&<>"']/g,
    (c) =>
      ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[
        c
      ],
  );
const pct = (x) => (Number.isFinite(x) ? (100 * x).toFixed(2) + "%" : "未知");
const dec = (x) => (Number.isFinite(x) ? x.toFixed(3) : "未知");
const rank = (m) =>
  !m
    ? "待评分"
    : m.first_confirmed_rank !== null
      ? "#" + m.first_confirmed_rank
      : m.unknown_ranks.length
        ? "未知"
        : "未命中";
const table = (headers, rows) =>
  `<div class="scroll"><table><thead><tr>${headers.map((x) => `<th>${e(x)}</th>`).join("")}</tr></thead><tbody>${rows.map((row) => `<tr>${row.map((x) => `<td>${x}</td>`).join("")}</tr>`).join("")}</tbody></table></div>`;

function evidence(report, lock, { audit, reference, images }) {
  if (!audit) return "";
  return `<section id="cases"><h2>原页与实际 Source 核验</h2><p>以下是模型辅助原页审阅，不是独立人工复核。页码均为 PDF 物理页。</p>${audit.cases
    .map((c, i) => {
      const co = report.calls.find(
        (x) => x.task_id === c.id && x.mode === c.mode && x.repetition === 5,
      );
      const item = co.items.find((x) => x.rank === c.rank),
        target = reference.tasks
          .find((t) => t.id === c.id)
          .targets.find((t) => t.path === c.path && t.page === c.page);
      const match = co.score.entity.target_matches.find(
          (t) => t.path === c.path && t.page === c.page,
        ),
        candidate = match.candidates.find((x) => x.rank === c.rank);
      const img = images.get(c.image),
        w = img.readUInt32BE(16),
        h = img.readUInt32BE(20);
      const rect = (boxes, color) =>
        boxes
          .map(
            (b) =>
              `<rect x="${b[0] * w}" y="${b[1] * h}" width="${(b[2] - b[0]) * w}" height="${(b[3] - b[1]) * h}" fill="${color}" fill-opacity="0.04" stroke="${color}" stroke-width="2"/>`,
          )
          .join("");
      return `<article id="case-${i}"><p class="muted">${e(c.id)} · ${e(c.mode)} · p${c.page} · rank ${c.rank}</p><h3>${e(c.title)}</h3><p>${e(c.reason)}</p><p class="muted">${e(c.path)}<br>${e(lock.tasks.find((t) => t.id === c.id).query)}</p><p>目标首次命中：${rank(match)}</p>${target.alternatives
        .map(
          (a, ai) =>
            `<details ${ai === 0 ? "open" : ""}><summary>标注者 ${a.annotator} · ${a.boxes.length} 个 Gold 框</summary><div class="case-grid"><figure><svg viewBox="0 0 ${w} ${h}" role="img" aria-label="原页 Gold 与 entity 框"><image href="data:image/png;base64,${img.toString("base64")}" width="${w}" height="${h}"/>${rect(
              item.boxes.filter((b) => b.page === c.page).map((b) => b.box),
              "#1879b0",
            )}${rect(
              a.boxes.map((b) => b.box),
              "#d45b08",
            )}</svg><figcaption>橙色：Gold；蓝色：entity 返回框，仅作诊断。</figcaption></figure><div>${a.boxes.map((b, bi) => `<div><h4>Gold 框 ${bi + 1} · ${e(candidate.alternatives.find((x) => x.annotator === a.annotator).checks[bi].status)}</h4>${b.boundary_completion.length ? `<p>断行词补全：${e(b.boundary_completion.map((x) => x.text).join(" / "))}</p>` : ""}${b.status === "verified_visual" ? "<p>原页图片文字转录。</p>" : ""}${b.spans.map((s) => `<pre>${e(s.text)}</pre>`).join("")}</div>`).join("")}</div></div></details>`,
        )
        .join(
          "",
        )}<details><summary>实际完整 Source 与返回元数据</summary><pre>${e(item.source)}</pre><pre>${e(JSON.stringify({ rank: item.rank, path: item.path, pages: item.pages, boxes: item.boxes }, null, 2))}</pre></details></article>`;
    })
    .join("")}</section>`;
}

export function html(report, lock, review = {}) {
  assert.equal(report.protocol.id, CONTRACT);
  const summary = report.summary ?? [],
    success = report.calls.filter(
      (c) => c.execution_status === "success",
    ).length;
  const targets = lock.tasks.reduce((n, t) => n + t.targets.length, 0);
  const scores = table(
    ["模式", "Entity R@1", "Entity R@5", "Entity R@10", "Entity MRR@10"],
    summary.map((s) => [
      s.mode,
      pct(s.entity.recall_at_1),
      pct(s.entity.recall_at_5),
      `<strong>${pct(s.entity.recall_at_10)}</strong>`,
      dec(s.entity.mrr_at_10),
    ]),
  );
  const pages = table(
    ["模式", "File MRR@10", "Page R@1", "Page R@5", "Page R@10", "Page MRR@10"],
    summary.map((s) => [
      s.mode,
      dec(s.file.mrr_at_10),
      pct(s.page.recall_at_1),
      pct(s.page.recall_at_5),
      pct(s.page.recall_at_10),
      dec(s.page.mrr_at_10),
    ]),
  );
  const timing = table(
    ["模式", "均值 ms", "p50 ms", "p95 ms", "重复稳定问题数"],
    summary.map((s) => [
      s.mode,
      ...[s.latency_ms.mean, s.latency_ms.p50, s.latency_ms.p95].map((x) =>
        Number.isFinite(x) ? Math.round(x) : "—",
      ),
      `${s.stable}/${lock.tasks.length}`,
    ]),
  );
  const queries = lock.tasks
    .map(
      (t) =>
        `<details class="query"><summary>${e(t.id)} · ${e(t.query)}</summary>${table(
          ["文件 / 物理页", ...report.protocol.modes],
          t.targets.map((target) => [
            `${e(target.path)}<br>p${target.page}`,
            ...report.protocol.modes.map((mode) => {
              const c = report.calls.find(
                (x) =>
                  x.task_id === t.id &&
                  x.mode === mode &&
                  x.repetition === report.protocol.repetitions,
              );
              return rank(
                c?.score?.entity.target_matches.find(
                  (m) => m.path === target.path && m.page === target.page,
                ),
              );
            }),
          ]),
        )}</details>`,
    )
    .join("");
  return `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Bekko PDF 检索 · 最新结果</title><style>
*{box-sizing:border-box}body{margin:0;background:#f4f6f8;color:#152536;font:16px/1.7 system-ui,-apple-system,"PingFang SC",sans-serif}main{max-width:1240px;margin:auto;padding:38px 28px 70px}header{padding:32px;background:#102f42;color:#fff;border-radius:14px;margin-bottom:22px}h1{font-size:32px;line-height:1.3}h2{font-size:24px;margin:0 0 14px}h3{font-size:21px;line-height:1.4}h4{margin:15px 0 6px}p{margin:10px 0}a{color:#147297}header a{color:#b5e6ff}nav{display:flex;flex-wrap:wrap;gap:20px;margin-top:24px}section{background:#fff;border:1px solid #dce4ea;border-radius:12px;padding:24px;margin:22px 0}.muted,figcaption{color:#627482;font-size:13px;overflow-wrap:anywhere}.note{background:#edf5f9;border-left:4px solid #4b8aa5;padding:12px 16px}.scroll{overflow-x:auto}table{width:100%;border-collapse:collapse;font-size:14px}th{text-align:left;background:#eaf1f5;white-space:nowrap}th,td{padding:11px 13px;border-bottom:1px solid #dfe7ec;vertical-align:top}td{font-variant-numeric:tabular-nums}td:first-child{overflow-wrap:anywhere}article{padding:22px 0;border-top:1px solid #dce4ea;margin-top:26px}details{border:1px solid #dce4ea;border-radius:8px;margin:12px 0;padding:12px 16px}summary{cursor:pointer;font-weight:600}details[open]>summary{margin-bottom:14px}.case-grid{display:grid;grid-template-columns:minmax(0,1fr) minmax(0,1fr);gap:20px}figure{margin:0}svg{width:100%;height:auto;background:white}pre{font:13px/1.65 ui-monospace,monospace;white-space:pre-wrap;overflow-wrap:anywhere;background:#f2f5f7;padding:15px;border-radius:6px}code{overflow-wrap:anywhere}li{margin:8px 0}.query td:first-child{max-width:580px}@media(max-width:800px){main{padding:18px 12px}header{padding:24px}h1{font-size:27px}.case-grid{grid-template-columns:1fr}section{padding:16px}}@media print{body{background:#fff}main{padding:0}section,article{break-inside:avoid}nav{display:none}}
</style></head><body><main><header><p>ZG · PDF retrieval-only</p><h1>Bekko 检索：完整文本评分</h1><p><strong>${e(report.protocol.model)}</strong> · ${success} 次调用成功 · ${report.status === "success" ? "已完成" : "结果不完整"}</p><p>${lock.documents.length} 个完整 PDF / ${lock.documents.reduce((n, d) => n + d.pages, 0)} 页 · ${lock.tasks.length} 个问题 / ${targets} 个 Gold 目标 · 每模式每题 ${report.protocol.repetitions} 次</p><nav><a href="#scores">检索分数</a><a href="#rules">评分规则</a>${review.audit ? '<a href="#cases">原页核验</a>' : ""}<a href="#queries">全部问题</a><a href="#trace">证据与复现</a></nav></header>
<section id="scores"><h2>Entity 完整文本结果</h2>${scores}<p class="muted">每题先平均重复调用，再对问题等权平均。Recall 分母为该题全部 Gold 目标；未知值不作为零分。</p><h3>文件与页面结果</h3>${pages}<h3>耗时与稳定性</h3>${timing}<p>索引 ${Number.isFinite(report.index_seconds) ? report.index_seconds.toFixed(2) : "—"} 秒；${report.index_before?.entities ?? "—"} 个 entity，${report.index_before?.fragments ?? "—"} 个分片。${report.model_downloads_during_index ? "本次包括 Bekko 首次模型下载。" : "模型下载情况见原始记录。"}查询延迟包含 direct CLI 进程和模型启动。</p></section>
<section id="rules"><h2>完整文本判定规则</h2><ol><li>在同一文件、同一个返回 entity 的实际 Source 中，必须包含某一标注者全部 Gold 框的完整文本。不能拼接 entity、混合标注者，或只保留答案数值。</li><li>用原始 Gold 框选取词中心，按原 PDF 字符流组织连续片段。每个片段必须作为完整、连续的规范化 token 序列出现，同一框不同片段须对应不同文字位置。</li><li>规范化 Unicode、大小写、排版符号、断行词、英文千位分隔与已识别的 Markdown/HTML 格式；保留否定、词边界、数字、小数、数值正负号、百分号与普通标点。</li><li>框和引用页码仅辅助定位诊断，不否决已确认的完整 Source；单独的 Page 指标仍根据引用页码计算。参考文本缺失或无法判定记为未知。</li></ol><p>同一目标只按最早完整命中的原始排名计一次；K 始终按返回 entity 排名计数。图中文字转录和边界断词补全来自原页，保留在参考清单中，未放入检索语料。</p></section>
${evidence(report, lock, review)}
<section id="queries"><h2>全部问题与 Gold 目标</h2><p>展开查看各模式第 ${report.protocol.repetitions} 次返回的首次完整命中排名。“未命中”表示 Top-10 内无完整匹配。</p>${queries}</section>
<section id="trace"><h2>证据与复现</h2><p>数据来自 <a href="https://huggingface.co/datasets/vidore/vidore_v3_hr">ViDoRe v3 HR</a>（CC BY 4.0），固定版本 <code>${e(lock.revision)}</code>。本结果为英文文本小样本回归测试，非官方榜单，未验证一般扫描文档或视觉问答。</p><p>候选原生版本 ${e(report.candidate?.version)}；运行时 SHA-256：<code>${e(report.candidate?.runtime?.sha256)}</code>。源提交不作推断。</p><p>模型文件指纹：</p><pre>${e(JSON.stringify(report.models, null, 2))}</pre><p>实际采集时间（北京时间）：${e(new Date(report.started_at).toLocaleString("zh-CN", { timeZone: "Asia/Shanghai", hour12: false }))} — ${e(report.finished_at ? new Date(report.finished_at).toLocaleString("zh-CN", { timeZone: "Asia/Shanghai", hour12: false }) : "进行中")}。</p><p>本报告目录保留 report.json、source.lock.json、Gold 参考、原始响应、PDF、审阅图片及校验记录；复现命令见仓库 <code>benchmarks/zg-retrieval/pdf/README.md</code>。报告只展示当前结果。</p><p class="note">原始页面已作模型辅助视觉审阅。HTML 使用自包含样式、图片和原生折叠控件；结构与数据已校验，未作浏览器渲染布局验收。无独立人工复核，不代表全语料穷尽相关性判断。</p>${report.failures.length ? `<pre>${e(JSON.stringify(report.failures, null, 2))}</pre>` : ""}</section></main></body></html>`;
}

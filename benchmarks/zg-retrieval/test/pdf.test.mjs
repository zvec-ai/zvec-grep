import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { score } from "../pdf/score.mjs";
import { parseDetail } from "../pdf/parse.mjs";
import { parseDetailWithSources } from "../pdf/parse-source.mjs";
import { validateLock } from "../pdf/prepare.mjs";
import { summarize } from "../pdf/report.mjs";
import { PROTOCOL, queryArguments } from "../pdf/run.mjs";

const target = (page = 1, boxes = [[0.1, 0.1, 0.2, 0.2]], path = "a.pdf") => ({
  path,
  page,
  alternatives: [{ annotator: 0, boxes }],
});

const head =
  "Context: /tmp/corpus workspace index\nCoverage: ranked_sample\nFiles: 2\n";
const detailHit = (rank, page) =>
  `\n  #${rank} paragraph score=0.5\n  Pages: ${page}\n  Status: fresh\n  Kind: text/native\n  Boxes: [x0, y0, x1, y1]; top-left; normalized 0..1\n    page: ${page}  block: 1  box: [0.1, 0.1, 0.2, 0.2]\n  Source:\n    text\n`;
const context = {
  root: "/tmp/corpus",
  documents: [
    { path: "a.pdf", pages: 3 },
    { path: "b.pdf", pages: 3 },
  ],
};
const detail = `${head}File: a.pdf\n${detailHit(1, 1)}${detailHit(3, 2)}\nFile: b.pdf\n${detailHit(2, 1)}`;
// Matches the current native CLI fixture in zg-cli/src/render.rs.
const pointDetail = `Context: /tmp/corpus workspace index
Coverage: ranked_sample
Files: 1

File: manual.pdf

  #1 paragraph score=0.75
  Pages: 2,4
  Status: fresh
  Kind: text/native
  Boxes:
    Page 2: width: 612  height: 792
      x: -0.125  y: 20.25  width: 640.875  height: 15.125
      x: 320  y: 30  width: 220  height: 12
    Page 4: width: 595  height: 842
      x: 10  y: 20  width: 500  height: 40
  Source:
    line1
`;
const pointContext = {
  root: "/tmp/corpus",
  documents: [{ path: "manual.pdf", pages: 4 }],
};
test("Matched pages stay separate from full entity pages and geometry", () => {
  const [original] = parseDetail(pointDetail, pointContext);
  assert.equal(Object.hasOwn(original, "matched_pages"), false);
  const [matched] = parseDetail(
    pointDetail.replace(
      "  Status: fresh\n",
      "  Status: fresh\n  Matched: pages:4\n",
    ),
    pointContext,
  );
  assert.deepEqual(matched, { ...original, matched_pages: [4] });
  const [sparse] = parseDetail(
    pointDetail
      .replace("  Pages: 2,4\n", "  Pages: 2,3,4\n")
      .replace("  Status: fresh\n", "  Status: fresh\n  Matched: pages:4,2\n"),
    pointContext,
  );
  assert.deepEqual(sparse, {
    ...original,
    pages: [2, 3, 4],
    matched_pages: [4, 2],
  });
});
test("Matched metadata rejects malformed, duplicate, and invalid page references", () => {
  const cases = [
    ["  Matched: pages:", /invalid matched page metadata/],
    ["  Matched: pages:2,", /invalid matched page metadata/],
    ["  Matched: pages:,2", /invalid matched page metadata/],
    ["  Matched: pages:2,,4", /invalid matched page metadata/],
    ["  Matched: pages:2, 4", /invalid matched page metadata/],
    ["  Matched: pages:2-4", /invalid matched page metadata/],
    ["  Matched: pages:2.5", /invalid matched page metadata/],
    ["  Matched: pages:-1", /invalid matched page metadata/],
    ["  Matched: pages:unknown", /invalid matched page metadata/],
    ["  Matched: bytes:0-12", /invalid matched page metadata/],
    ["  Matched: file", /invalid matched page metadata/],
    ["  Matched pages:2", /invalid matched page metadata/],
    ["  Matched: pages:2,2", /duplicate matched page reference/],
    ["  Matched: pages:0", /matched page out of file bounds/],
    ["  Matched: pages:5", /matched page out of file bounds/],
    ["  Matched: pages:9007199254740992", /matched page out of file bounds/],
    ["  Matched: pages:3", /matched page outside entity range/],
    [
      "  Matched: pages:2\n  Matched: pages:4",
      /duplicate matched pages metadata/,
    ],
  ];
  for (const [metadata, error] of cases) {
    assert.throws(
      () =>
        parseDetail(
          pointDetail.replace(
            "  Status: fresh\n",
            `  Status: fresh\n${metadata}\n`,
          ),
          pointContext,
        ),
      error,
      metadata,
    );
  }
  assert.throws(
    () =>
      parseDetail(
        pointDetail.replace("  #1", "  Matched: pages:2\n  #1"),
        pointContext,
      ),
    /matched pages without result/,
  );
});
test("Source text cannot create, replace, or invalidate Matched metadata", () => {
  const spoof = "    Matched: pages:3\n    Matched: bytes:0-12\n";
  const [without] = parseDetailWithSources(pointDetail + spoof, pointContext);
  assert.equal(Object.hasOwn(without, "matched_pages"), false);
  assert.match(without.source, /Matched: pages:3/);
  const [withMatched] = parseDetailWithSources(
    pointDetail.replace(
      "  Status: fresh\n",
      "  Status: fresh\n  Matched: pages:4\n",
    ) + spoof,
    pointContext,
  );
  assert.deepEqual(withMatched.matched_pages, [4]);
  assert.deepEqual(withMatched.pages, [2, 4]);
  assert.deepEqual(withMatched.point_boxes, without.point_boxes);
  assert.match(withMatched.source, /Matched: bytes:0-12/);
});
test("detail file grouping is reordered by explicit native rank, not presentation order", () => {
  const items = parseDetail(detail, context);
  assert.deepEqual(
    items.map((i) => [i.rank, i.path, i.pages]),
    [
      [1, "a.pdf", [1]],
      [2, "b.pdf", [1]],
      [3, "a.pdf", [2]],
    ],
  );
  assert.deepEqual(items[0].boxes, [
    { page: 1, block: 1, box: [0.1, 0.1, 0.2, 0.2] },
  ]);
  assert.equal(items[0].point_boxes, undefined);
});
test("current native detail preserves raw point boxes without normalizing or inventing block ids", () => {
  const [item] = parseDetail(pointDetail, pointContext);
  assert.deepEqual(item, {
    rank: 1,
    path: "manual.pdf",
    summary: "paragraph score=0.75",
    pages: [2, 4],
    boxes: [],
    point_boxes: [
      {
        page: 2,
        page_width: 612,
        page_height: 792,
        bbox: { x: -0.125, y: 20.25, width: 640.875, height: 15.125 },
      },
      {
        page: 2,
        page_width: 612,
        page_height: 792,
        bbox: { x: 320, y: 30, width: 220, height: 12 },
      },
      {
        page: 4,
        page_width: 595,
        page_height: 842,
        bbox: { x: 10, y: 20, width: 500, height: 40 },
      },
    ],
  });
  const [zero] = parseDetail(
    pointDetail.replace("width: 500  height: 40", "width: 0  height: 0"),
    pointContext,
  );
  assert.deepEqual(zero.point_boxes[2].bbox, {
    x: 10,
    y: 20,
    width: 0,
    height: 0,
  });
});
test("point box metadata rejects malformed records and invalid page associations", () => {
  const cases = [
    [
      "missing page dimensions",
      pointDetail.replace("    Page 2: width: 612  height: 792\n", ""),
      /without page dimensions/,
    ],
    [
      "zero page dimension",
      pointDetail.replace("width: 612", "width: 0"),
      /page dimensions/,
    ],
    [
      "nonfinite page dimension",
      pointDetail.replace("width: 612", "width: 1e999"),
      /page dimensions/,
    ],
    [
      "negative rectangle width",
      pointDetail.replace("width: 640.875", "width: -1"),
      /point box coordinates/,
    ],
    [
      "negative rectangle height",
      pointDetail.replace("height: 15.125", "height: -1"),
      /point box coordinates/,
    ],
    [
      "nonfinite rectangle coordinate",
      pointDetail.replace("x: -0.125", "x: 1e999"),
      /point box coordinates/,
    ],
    [
      "malformed rectangle coordinate",
      pointDetail.replace("x: -0.125", "x: unknown"),
      /unrecognized box record/,
    ],
    [
      "page not cited by entity",
      pointDetail.replace("Page 4:", "Page 3:"),
      /box page outside entity range/,
    ],
    [
      "duplicate page group",
      pointDetail.replace("Page 4:", "Page 2:"),
      /duplicate box page/,
    ],
    [
      "empty page group",
      pointDetail.replace("      x: 10  y: 20  width: 500  height: 40\n", ""),
      /box page without rectangles/,
    ],
    [
      "empty points section",
      pointDetail.replace(
        / {2}Boxes:\n[\s\S]*? {2}Source:/,
        "  Boxes:\n  Source:",
      ),
      /empty points metadata section/,
    ],
    [
      "points under normalized header",
      pointDetail.replace(
        "  Boxes:\n",
        "  Boxes: [x0, y0, x1, y1]; top-left; normalized 0..1\n",
      ),
      /outside points metadata section/,
    ],
  ];
  for (const [label, stdout, expected] of cases) {
    assert.throws(() => parseDetail(stdout, pointContext), expected, label);
  }
});
test("Source text cannot add point boxes, page dimensions, or result metadata", () => {
  const spoof = `    Page 99: width: 10  height: 20
      x: 1  y: 2  width: 3  height: 4
      Boxes:
    page: 1  block: 9  box: [0, 0, 1, 1]
    File: fake.pdf
      #9 fake
`;
  const items = parseDetailWithSources(pointDetail + spoof, pointContext);
  assert.equal(items.length, 1);
  assert.deepEqual(
    items[0].point_boxes,
    parseDetail(pointDetail, pointContext)[0].point_boxes,
  );
  assert.deepEqual(items[0].boxes, []);
  assert.deepEqual(items[0].pages, [2, 4]);
  assert.match(items[0].source, /Page 99: width: 10/);
  assert.match(items[0].source, /File: fake.pdf/);
});
test("source body cannot create fake metadata", () => {
  assert.equal(
    parseDetail(
      detail + "    page: 2  block: 1  box: [0, 0, 1, 1]\n",
      context,
    )[1].boxes.length,
    1,
  );
});
test("Source is preserved separately and missing Source stays explicit", () => {
  const items = parseDetailWithSources(
    detail + "    File: fake.pdf\n      #9 fake\n",
    context,
  );
  assert.equal(items.length, 3);
  assert.match(items[1].source, /File: fake.pdf/);
  assert.equal(
    parseDetailWithSources(
      detail.replaceAll("  Source:\n    text\n", ""),
      context,
    )[0].source,
    null,
  );
});
test("parser rejects malformed or stale evidence instead of scoring zero", () => {
  assert.throws(
    () =>
      parseDetail(
        detail.replace("page: 1  block: 1", "page: unknown  block: 1"),
        context,
      ),
    /unrecognized box record/,
  );
  assert.throws(
    () => parseDetail(detail.replace("#3", "#2"), context),
    /ranks/,
  );
  assert.throws(
    () => parseDetail(detail.replace("Pages: 1", "Pages: 4"), context),
    /bounds/,
  );
  assert.throws(
    () =>
      parseDetail(
        detail.replace("Status: fresh", "Status: possibly_stale"),
        context,
      ),
    /stale/,
  );
  assert.throws(() => parseDetail("", context), /header/);
  assert.throws(
    () =>
      parseDetail(
        detail.replace("[0.1, 0.1, 0.2, 0.2]", "[-1, 0, 1, 1]"),
        context,
      ),
    /outside/,
  );
});
test("gold imports exactly normalized source boxes and fixed text query subset", async () => {
  const lock = JSON.parse(
    await readFile(new URL("../pdf/source.lock.json", import.meta.url)),
  );
  validateLock(lock);
  assert.equal(
    new Set(lock.tasks.flatMap((t) => t.targets.map((p) => p.corpus_id))).size,
    56,
  );
  assert.equal(
    lock.tasks.reduce((n, t) => n + t.targets.length, 0),
    85,
  );
  lock.tasks[0].targets[0].alternatives[0].boxes[0][0] += 0.01;
  assert.throws(() => validateLock(lock));
});
test("query arguments use original text and indexed routes, never rg or rewriting", () => {
  for (const mode of PROTOCOL.modes) {
    const args = queryArguments("exact original?", mode, "/cache");
    assert.deepEqual(args.slice(0, 2), [`--${mode}`, "exact original?"]);
    assert.equal(args[args.indexOf("--preview") + 1], "detail");
  }
});
test("one invalid repetition withholds that question; product errors count as misses", () => {
  const report = {
    integrity: "verified",
    protocol: { ...PROTOCOL, modes: ["hybrid"] },
    calls: [],
  };
  for (let i = 0; i < 5; i++)
    report.calls.push({
      task_id: "one",
      mode: "hybrid",
      execution_status: "product_error",
      score: score([], [target()]),
      items: [],
    });
  const lock = { tasks: [{ id: "one" }] };
  assert.equal(summarize(report, lock)[0].file.mrr_at_10, 0);
  assert.equal(summarize(report, lock)[0].entity.recall_at_10, 0);
  delete report.calls[0].score;
  assert.equal(summarize(report, lock)[0].file.mrr_at_10, null);
});

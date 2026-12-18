import test from "node:test";
import assert from "node:assert/strict";
import { parseDetail } from "../pdf/parse.mjs";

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
test("detail with workspace status hidden preserves the same PDF result", () => {
  const withoutStatus = pointDetail.replace("  Status: fresh\n", "");
  assert.deepEqual(
    parseDetail(withoutStatus, pointContext),
    parseDetail(pointDetail, pointContext),
  );
  assert.throws(
    () =>
      parseDetail(withoutStatus.replace("  Pages: 2,4\n", ""), pointContext),
    /missing PDF pages/,
  );
});
test("only native locations are required for PDF page ranking", () => {
  const text = [
    "# Search results",
    "File: manual.pdf",
    "  #1",
    "  Pages:  2, 4",
    "  Matched: pages: 4, 2",
    "  Extra metadata: value",
    "  Boxes: new display format",
    "    Region on page 1",
    "  Source:",
    "    Matched: pages:1",
  ].join("\r\n");
  const [hit] = parseDetail(text, pointContext);
  assert.equal(hit.rank, 1);
  assert.equal(hit.path, "manual.pdf");
  assert.deepEqual(hit.pages, [2, 4]);
  assert.deepEqual(hit.matched_pages, [4, 2]);
  assert.deepEqual(parseDetail("Reason: No matches\n", context), []);
  assert.deepEqual(
    parseDetail(detail.replace(head, ""), context),
    parseDetail(detail, context),
  );
});

test("PDF fields tolerate padding and ignore unrelated statistics", () => {
  const decorated = pointDetail
    .replace("File:", "FILE :")
    .replace(
      "  Pages: 2,4",
      "  Pages scanned: 100\n  pages : 2, 4\n  Matched terms: 3",
    )
    .replace("  Boxes:", "  BOXES :");
  const [original] = parseDetail(pointDetail, pointContext);
  assert.deepEqual(parseDetail(decorated, pointContext), [original]);
  const matched = decorated.replace(
    "  Status:",
    "  MATCHED : Pages : 4\n  Status:",
  );
  assert.deepEqual(parseDetail(matched, pointContext), [
    { ...original, matched_pages: [4] },
  ]);
  assert.deepEqual(parseDetail("REASON : No matches.", context), []);
});

test("field spacing and case cannot hide contradictory PDF evidence", () => {
  for (const [field, changed, error] of [
    [
      "Coverage: ranked_sample",
      "Coverage : rg_exhaustive",
      /unexpected search coverage/,
    ],
    [
      "Coverage: ranked_sample",
      "coverage:\tRG_TRUNCATED",
      /unexpected search coverage/,
    ],
    ["Files: 1", "FILES : 2", /file count mismatch/],
    ["Status: fresh", "status : possibly_stale", /stale PDF status/],
  ]) {
    assert.throws(
      () => parseDetail(pointDetail.replace(field, changed), pointContext),
      error,
      changed,
    );
  }
});

test("PDF replay prefers exact file names over display padding", () => {
  const documents = [
    ...pointContext.documents,
    { path: " manual.pdf", pages: 4 },
  ];
  const parse = (value) =>
    parseDetail(pointDetail.replace("File: manual.pdf", `File: ${value}`), {
      ...pointContext,
      documents,
    });
  const [plain] = parseDetail(pointDetail, pointContext);
  const spaced = { ...plain, path: " manual.pdf" };
  assert.deepEqual(parse(" manual.pdf"), [spaced]);
  assert.deepEqual(parse("   manual.pdf"), [plain]);
  assert.deepEqual(parse("   /tmp/corpus/ manual.pdf"), [spaced]);
});

test("PDF replay preserves the original summary whitespace and normalized boxes", () => {
  const [hit] = parseDetail(
    detail.replace("#1 paragraph score=0.5", "#1  paragraph "),
    context,
  );
  assert.deepEqual(hit, {
    rank: 1,
    path: "a.pdf",
    summary: " paragraph ",
    pages: [1],
    boxes: [{ page: 1, block: 1, box: [0.1, 0.1, 0.2, 0.2] }],
  });
});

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
    ["  Matched", /invalid matched page metadata/],
    ["  Matched :", /invalid matched page metadata/],
    ["  Matched : 2", /invalid matched page metadata/],
    ["  Matched: pages:", /invalid matched page metadata/],
    ["  Matched: pages:2,", /invalid matched page metadata/],
    ["  Matched: pages:,2", /invalid matched page metadata/],
    ["  Matched: pages:2,,4", /invalid matched page metadata/],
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
  const [without] = parseDetail(pointDetail + spoof, pointContext);
  assert.equal(Object.hasOwn(without, "matched_pages"), false);
  assert.deepEqual(without, parseDetail(pointDetail, pointContext)[0]);
  const [withMatched] = parseDetail(
    pointDetail.replace(
      "  Status: fresh\n",
      "  Status: fresh\n  Matched: pages:4\n",
    ) + spoof,
    pointContext,
  );
  assert.deepEqual(withMatched.matched_pages, [4]);
  assert.deepEqual(withMatched.pages, [2, 4]);
  assert.deepEqual(withMatched.point_boxes, without.point_boxes);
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
test("unrecognized geometry cannot change PDF ranking or supply page references", () => {
  for (const stdout of [
    pointDetail.replace("width: 612", "width: 0"),
    pointDetail.replace("x: -0.125", "x: unknown"),
    pointDetail.replace("Page 4:", "Page 3:"),
    pointDetail.replace("  Boxes:", "  Boxes: regions"),
    pointDetail.replace(
      / {2}Boxes:\n[\s\S]*? {2}Source:/,
      "  Boxes:\n  Source:",
    ),
  ]) {
    const [hit] = parseDetail(stdout, pointContext);
    assert.deepEqual(hit.pages, [2, 4]);
    assert.equal(hit.point_boxes, undefined);
  }
  for (const box of ["[-1, 0, 1, 1]", "[unknown]", "new format"]) {
    const [hit] = parseDetail(
      detail.replace("[0.1, 0.1, 0.2, 0.2]", box),
      context,
    );
    assert.deepEqual(hit.pages, [1]);
    assert.deepEqual(hit.boxes, []);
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
  const items = parseDetail(pointDetail + spoof, pointContext);
  assert.equal(items.length, 1);
  assert.deepEqual(
    items[0].point_boxes,
    parseDetail(pointDetail, pointContext)[0].point_boxes,
  );
  assert.deepEqual(items[0].boxes, []);
  assert.deepEqual(items[0].pages, [2, 4]);
  assert.deepEqual(items, parseDetail(pointDetail, pointContext));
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
test("Source presence does not change parsed result metadata", () => {
  const items = parseDetail(
    detail + "    File: fake.pdf\n      #9 fake\n",
    context,
  );
  assert.equal(items.length, 3);
  assert.deepEqual(items, parseDetail(detail, context));
  assert.deepEqual(
    parseDetail(detail.replaceAll("  Source:\n    text\n", ""), context),
    parseDetail(detail, context),
  );
});
test("parser rejects malformed or stale evidence instead of scoring zero", () => {
  for (const invalid of [
    "Files: 0",
    "File: a.pdf\n  #1\n  Pages: 1\n  #2broken",
    "File: a.pdf\n  #1\n  Pages: 1\nFile: b.pdf",
    "File: a.pdf\n  #1\n  Pages: 1\nFile:\n  #2\n  Pages: 2",
    "File: a.pdf\n  #1\n  Pages: 1\nReason: No matches",
    "File: a.pdf\n  #1\n  Pages: 1\n  Pages: malformed",
    "File: unknown.pdf\n  #1\n  Pages: 1",
    detail.replace("Files: 2", "Files: 4"),
    detail.replace("ranked_sample", "rg_exhaustive"),
  ])
    assert.throws(() => parseDetail(invalid, context));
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
  assert.throws(() => parseDetail("", context), /unexplained empty/);
});

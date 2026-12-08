import assert from "node:assert/strict";
import { stripVTControlCharacters } from "node:util";
import { posix, win32 } from "node:path";
import { validateBox } from "./box.mjs";

const number = "[+-]?(?:\\d+(?:\\.\\d*)?|\\.\\d+)(?:[eE][+-]?\\d+)?";
const pointPageRecord = new RegExp(
  `^ {4}Page (\\d+): width: (${number}) {2}height: (${number})$`,
);
const pointBoxRecord = new RegExp(
  `^ {6}x: (${number}) {2}y: (${number}) {2}width: (${number}) {2}height: (${number})$`,
);

/** Parse only public CLI detail metadata; never interpret Source text as fields. */
export function parseDetail(
  stdout,
  { root, documents, limit = 10, platform = process.platform },
) {
  const paths = platform === "win32" ? win32 : posix;
  const text = stripVTControlCharacters(stdout).replaceAll("\r\n", "\n");
  assert.match(
    text,
    /^Context: .+ (?:workspace )?index$/m,
    "missing detail context header",
  );
  assert.match(
    text,
    /^Coverage: ranked_sample$/m,
    "unexpected search coverage",
  );
  const files = /^Files: (\d+)$/m.exec(text);
  assert.ok(files, "missing file count");
  const docMap = new Map(documents.map((d) => [d.path, d]));
  let path, item, pointPage;
  const items = [];
  for (const line of text.split("\n")) {
    let m;
    if (line.startsWith("    ") && !item?.inBoxes) continue;
    if ((m = /^File: (.+)$/.exec(line))) {
      path = m[1];
      if (paths.isAbsolute(path))
        path = paths.relative(root, paths.resolve(path));
      path = path.replaceAll("\\", "/");
      assert.ok(docMap.has(path), `unrecognized result file: ${path}`);
    } else if ((m = /^ {2}#(\d+) (.*)$/.exec(line))) {
      assert.ok(path, "result without file");
      item = { rank: Number(m[1]), path, summary: m[2], pages: [], boxes: [] };
      pointPage = undefined;
      items.push(item);
    } else if ((m = /^ {2}Pages: ([\d, ]+)$/.exec(line))) {
      assert.ok(item && item.pages.length === 0, "ambiguous pages");
      item.pages = m[1].split(",").map(Number);
      assert.equal(
        new Set(item.pages).size,
        item.pages.length,
        "duplicate pages",
      );
      assert.ok(
        item.pages.every(
          (p) =>
            Number.isInteger(p) && p >= 1 && p <= docMap.get(item.path).pages,
        ),
        "page out of file bounds",
      );
    } else if (/^ {2}Matched(?=:|\s|$)/.test(line)) {
      assert.ok(item, "matched pages without result");
      assert.ok(
        !Object.hasOwn(item, "matched_pages"),
        "duplicate matched pages metadata",
      );
      m = /^ {2}Matched: pages:(\d+(?:,\d+)*)$/.exec(line);
      assert.ok(m, "invalid matched page metadata");
      item.matched_pages = m[1].split(",").map(Number);
      assert.equal(
        new Set(item.matched_pages).size,
        item.matched_pages.length,
        "duplicate matched page reference",
      );
      assert.ok(
        item.matched_pages.every(
          (p) =>
            Number.isSafeInteger(p) &&
            p >= 1 &&
            p <= docMap.get(item.path).pages,
        ),
        "matched page out of file bounds",
      );
    } else if (
      (m = /^ {4}page: (\d+) {2}block: (\d+) {2}box: (\[[^\]]+\])$/.exec(line))
    ) {
      assert.equal(
        item?.inBoxes,
        "normalized",
        "box outside normalized metadata section",
      );
      const box = JSON.parse(m[3]);
      validateBox(box);
      item.boxes.push({ page: Number(m[1]), block: Number(m[2]), box });
    } else if ((m = pointPageRecord.exec(line))) {
      assert.equal(
        item?.inBoxes,
        "points",
        "page outside points metadata section",
      );
      const [page, page_width, page_height] = m.slice(1).map(Number);
      assert.ok(Number.isSafeInteger(page) && page > 0, "invalid box page");
      assert.ok(
        [page_width, page_height].every((n) => Number.isFinite(n) && n > 0),
        "invalid box page dimensions",
      );
      assert.ok(!item.pointPages.includes(page), "duplicate box page");
      item.pointPages.push(page);
      pointPage = { page, page_width, page_height };
    } else if ((m = pointBoxRecord.exec(line))) {
      assert.ok(
        item?.inBoxes === "points" && pointPage,
        "point box without page dimensions",
      );
      const [x, y, width, height] = m.slice(1).map(Number);
      assert.ok(
        [x, y, width, height].every(Number.isFinite) &&
          width >= 0 &&
          height >= 0,
        "invalid point box coordinates",
      );
      item.point_boxes.push({ ...pointPage, bbox: { x, y, width, height } });
    } else if (/^ {2}Boxes:/.test(line)) {
      assert.ok(item);
      if (line === "  Boxes:") {
        assert.ok(
          !item.point_boxes && !item.boxes.length,
          "mixed or duplicate box formats",
        );
        item.inBoxes = "points";
        item.point_boxes = [];
        item.pointPages = [];
        pointPage = undefined;
      } else {
        assert.equal(
          line,
          "  Boxes: [x0, y0, x1, y1]; top-left; normalized 0..1",
          "unknown box coordinates",
        );
        assert.ok(!item.point_boxes, "mixed box formats");
        item.inBoxes = "normalized";
      }
    } else if (/^ {2}(?:Outline|Source|Trace):/.test(line)) {
      assert.ok(item);
      item.inBoxes = false;
    } else if (/^ {2}Status(?=:|\s|$)/.test(line)) {
      assert.ok(item);
      // The CLI omits this field when workspace checks are disabled.
      assert.equal(line, "  Status: fresh", "invalid or stale PDF status");
    } else if (item?.inBoxes && line.startsWith("    ") && line.trim()) {
      assert.fail("unrecognized box record");
    }
  }
  assert.ok(items.length <= limit, "too many results");
  assert.equal(
    new Set(items.map((i) => i.path)).size,
    Number(files[1]),
    "file count mismatch",
  );
  if (!items.length)
    assert.match(text, /^Reason: No matches$/m, "unexplained empty results");
  items.sort((a, b) => a.rank - b.rank);
  for (const [index, hit] of items.entries()) {
    assert.equal(hit.rank, index + 1, "missing or duplicate native ranks");
    assert.ok(hit.pages.length, "missing PDF pages");
    assert.ok(
      (hit.matched_pages ?? []).every((page) => hit.pages.includes(page)),
      "matched page outside entity range",
    );
    assert.ok(
      [...hit.boxes, ...(hit.point_boxes ?? [])].every((b) =>
        hit.pages.includes(b.page),
      ),
      "box page outside entity range",
    );
    if (hit.point_boxes) {
      assert.ok(hit.point_boxes.length, "empty points metadata section");
      assert.equal(
        new Set(hit.point_boxes.map((b) => b.page)).size,
        hit.pointPages.length,
        "box page without rectangles",
      );
    }
    delete hit.inBoxes;
    delete hit.pointPages;
  }
  return items;
}

import assert from "node:assert/strict";
import { stripVTControlCharacters } from "node:util";
import { posix, win32 } from "node:path";
import { parseBoxes } from "./box.mjs";

function parsePages(value, count, matched) {
  assert.match(
    value,
    /^\d+(?:\s*,\s*\d+)*$/,
    matched ? "invalid matched page metadata" : "invalid PDF pages",
  );
  const pages = value.split(",").map(Number);
  assert.equal(
    new Set(pages).size,
    pages.length,
    matched ? "duplicate matched page reference" : "duplicate pages",
  );
  assert.ok(
    pages.every((p) => Number.isSafeInteger(p) && p >= 1 && p <= count),
    matched ? "matched page out of file bounds" : "page out of file bounds",
  );
  return pages;
}

/** Parse only public CLI detail metadata; never interpret Source text as fields. */
export function parseDetail(
  stdout,
  { root, documents, limit = 10, platform = process.platform },
) {
  const paths = platform === "win32" ? win32 : posix;
  const text = stripVTControlCharacters(stdout).replaceAll("\r\n", "\n");
  const docMap = new Map(documents.map((d) => [d.path, d]));
  const items = [];
  let path, item, files, boxLines;
  let empty = false;
  for (const raw of text.split("\n")) {
    // Source and box bodies are nested below the result fields. A printed
    // snippet must never introduce its own hit, page, or empty reason.
    if (raw.startsWith("    ")) {
      if (boxLines && raw.trim()) boxLines.push(raw);
      continue;
    }
    const line = raw.trim();
    if (!line) continue;
    boxLines = undefined;
    if (/^#\s*\d/.test(line)) {
      assert.ok(path, "result without file");
      // Preserve the exact summary for replay of earlier metadata hashes.
      const m = /^#\s*(\d+)(?:\s(.*))?$/.exec(raw.trimStart());
      assert.ok(m, "invalid native rank");
      item = {
        rank: Number(m[1]),
        path,
        summary: m[2] ?? "",
        pages: [],
        boxes: [],
      };
      items.push(item);
      continue;
    }

    // Split once so a label like "Pages scanned" cannot supply entity pages.
    // The CLI prints one separator space. Further spaces may belong to a path.
    const field = /^([^:]+): ?(.*)$/.exec(line);
    if (!field) {
      if (/^No matches\.?$/i.test(line)) empty = true;
      if (/^Matched\b/i.test(line))
        assert.fail("invalid matched page metadata");
      continue;
    }
    const key = field[1].trimEnd().toLowerCase();
    const value = field[2].trimStart();
    if (key === "file") {
      assert.ok(!path || item, "file without results");
      path = field[2].replaceAll("\\", "/");
      if (!docMap.has(path)) path = path.trimStart();
      assert.ok(path, "missing result file");
      if (paths.isAbsolute(path))
        path = paths.relative(root, paths.resolve(path)).replaceAll("\\", "/");
      assert.ok(docMap.has(path), `unrecognized result file: ${path}`);
      item = undefined;
    } else if (key === "pages") {
      assert.ok(item && item.pages.length === 0, "ambiguous pages");
      item.pages = parsePages(value, docMap.get(path).pages, false);
    } else if (key === "matched") {
      assert.ok(item, "matched pages without result");
      assert.ok(!item.matched_pages, "duplicate matched pages metadata");
      const pages = /^pages\s*:\s*(.*)$/i.exec(value);
      assert.ok(pages, "invalid matched page metadata");
      item.matched_pages = parsePages(pages[1], docMap.get(path).pages, true);
    } else if (/^matched\s+pages$/.test(key)) {
      // A missing colon in "Matched: pages:..." must not trigger whole-entity fallback.
      assert.fail("invalid matched page metadata");
    } else if (item && key === "boxes") {
      boxLines = [value ? "Boxes: " + value : "Boxes:"];
      item.boxLines = boxLines;
    } else if (key === "files" && /^\d+$/.test(value)) {
      files = Number(value);
    } else if (key === "reason" && /^No matches\.?$/i.test(value)) {
      empty = true;
    } else if (
      key === "coverage" &&
      /^rg_(?:exhaustive|truncated)\b/i.test(value)
    ) {
      assert.fail("unexpected search coverage");
    } else if (key === "status" && /^(?:possibly_stale|stale)\b/i.test(value)) {
      assert.fail("stale PDF status");
    }
  }
  assert.ok(!path || item, "file without results");
  assert.ok(items.length <= limit, "too many results");
  if (files !== undefined)
    assert.equal(
      new Set(items.map((i) => i.path)).size,
      files,
      "file count mismatch",
    );
  if (!items.length) assert.ok(empty, "unexplained empty results");
  else assert.ok(!empty, "conflicting empty result and native ranks");
  items.sort((a, b) => a.rank - b.rank);
  for (const [index, hit] of items.entries()) {
    assert.equal(hit.rank, index + 1, "missing or duplicate native ranks");
    assert.ok(hit.pages.length, "missing PDF pages");
    assert.ok(
      (hit.matched_pages ?? []).every((page) => hit.pages.includes(page)),
      "matched page outside entity range",
    );
    if (hit.boxLines) {
      Object.assign(hit, parseBoxes(hit.boxLines, hit.pages));
      delete hit.boxLines;
    }
  }
  return items;
}

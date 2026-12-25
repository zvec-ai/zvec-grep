import assert from "node:assert/strict";
import { stripVTControlCharacters } from "node:util";
import {
  scoreResponse as evaluateResponse,
  VisibleFormatError,
  relativePath,
} from "../../core/response.mjs";
export { VisibleFormatError };

/**
 * Locate the full returned Entity in the verified source. Compact MCP headers
 * only expose line numbers. A unique alignment supplies the missing columns.
 */
export function locateFullEntity(item, file) {
  if (!file || item.range?.kind !== "text") return null;
  const { start_line, end_line } = item.range;
  if (end_line > file.lines.length) return null;
  const visible = item.source_lines.filter(({ line }) => line <= end_line);
  if (visible.length !== end_line - start_line + 1) return null;
  for (const [i, row] of visible.entries()) {
    if (row.line !== start_line + i) return null;
    const text = file.lines[row.line - 1].text;
    if (i > 0 && i < visible.length - 1 && row.text !== text) return null;
  }
  const first = file.lines[start_line - 1];
  const last = file.lines[end_line - 1];
  const head = visible[0].text;
  const tail = visible.at(-1).text;
  if (first === last) {
    const start = first.text.indexOf(head);
    if (!head || start < 0 || first.text.indexOf(head, start + 1) >= 0)
      return null;
    const startByte =
      first.offset + Buffer.byteLength(first.text.slice(0, start));
    return {
      start_byte: startByte,
      end_byte: startByte + Buffer.byteLength(head),
    };
  }
  if (!first.text.endsWith(head) || !last.text.startsWith(tail)) return null;
  return {
    start_byte:
      first.offset +
      Buffer.byteLength(first.text.slice(0, first.text.length - head.length)),
    end_byte: last.offset + Buffer.byteLength(tail),
  };
}

/** Validate reported indexed routes; compact output explicitly leaves them unknown. */
export function validateSearchRoute(items, mode) {
  const allowed =
    mode === "hybrid"
      ? ["fts", "vector", "fts+vector"]
      : ["fts", "vector"].includes(mode)
        ? [mode]
        : null;
  assert.ok(allowed, `unknown search mode: ${String(mode)}`);
  assert.ok(Array.isArray(items), `${mode}: missing public parsed items`);
  for (const item of items)
    assert.ok(
      item?.matched_by === null || allowed.includes(item?.matched_by),
      `${mode}: unexpected matchedBy=${String(item?.matched_by)} at rank ${item?.rank ?? "?"}; expected ${allowed.join(" or ")}`,
    );
}

function fail(message) {
  throw new VisibleFormatError(message);
}

function visibleText(response) {
  const content = response?.content;
  if (
    !Array.isArray(content) ||
    !content.length ||
    !content.every(
      (block) => block?.type === "text" && typeof block.text === "string",
    )
  ) {
    fail("Expected public search text content.");
  }
  return content.map((block) => block.text).join("\n");
}

function parseRange(text) {
  const match = /^([1-9]\d*)(?:-([1-9]\d*))?$/.exec(text);
  if (match) {
    const start = Number(match[1]);
    const end = Number(match[2] ?? match[1]);
    if (
      !Number.isSafeInteger(start) ||
      !Number.isSafeInteger(end) ||
      end < start
    )
      fail("Invalid source range.");
    return { kind: "text", start_line: start, end_line: end };
  }
  if (/^(?:file|page:[1-9]\d*|bytes:\d+-\d+)$/.test(text))
    return { kind: "other", label: text };
  fail(`Unknown range: ${text}`);
}

// Only a legacy matchedBy prefix identifies header fields. In compact output
// even "score=0.1 " can be part of the filename.
function parseHeader(line) {
  const match =
    /^#\s*([1-9]\d*)\s(.+?):(\d+(?:-\d+)?|file|page:\d+|bytes:\d+-\d+)\s*$/.exec(
      line,
    );
  if (!match) fail("Invalid ranked search result.");
  let path = match[2];
  const legacy =
    /^\s*(?:\[(?:group_coverage: [^\]]+|global_fill)\]\s+)?(score=\S+\s+)?matchedBy=(\S+)\s/.exec(
      path,
    );
  const matched_by = legacy?.[2] ?? null;
  if (legacy) {
    if (!["fts", "vector", "fts+vector", "lexical"].includes(matched_by))
      fail("Unknown search route.");
    path = path.slice(legacy[0].length);
    // A score may precede or follow the route. Consume it only once.
    if (!legacy[1])
      path = path.replace(/^score=-?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?\s/i, "");
  }
  if (!relativePath(path) || /^\s*matchedBy=/.test(path))
    fail("Expected an unambiguous repository-relative path.");
  return {
    rank: Number(match[1]),
    path,
    range: parseRange(match[3]),
    matched_by,
  };
}

/** Parse public locations and source evidence, independent of surrounding display text. */
export function parseVisibleResponse(response) {
  const text = visibleText(response);
  // Keep the original text for output measurement. Only normalize the parsing copy.
  const visible = stripVTControlCharacters(text).replaceAll("\r\n", "\n");
  if (visible.includes("\r")) fail("Unexpected line framing.");
  const lines = visible.split("\n");
  while (lines.at(-1) === "") lines.pop();
  const items = [];
  let item;
  let section = "metadata";
  let freshness = null;
  let emptyReason = null;
  for (const line of lines) {
    // The renderer indents quoted text by two spaces or a tab. A single
    // padding space on a result header must not hide its native rank.
    const preview =
      (section !== "metadata" || item?.range.kind === "other") &&
      /^(?: {2}|\t)(.*)$/.exec(line);
    const status = /^freshness:\s*(\S+)/.exec(line);
    if (status) {
      freshness = status[1];
      continue;
    }
    if (/^No (?:matches|searchable files)\.?\s*$/.test(line)) {
      if (emptyReason || items.length) fail("Conflicting search results.");
      emptyReason = line.startsWith("No matches")
        ? "no_matches"
        : "no_searchable_files";
      continue;
    }
    if (!preview && /^\s*#\s*[+-]?\d/.test(line)) {
      if (emptyReason) fail("Conflicting search results.");
      const hit = parseHeader(line.trimStart());
      if (hit.rank !== items.length + 1 || hit.rank > 10)
        fail("Expected consecutive native top-10 ranks.");
      item = {
        ...hit,
        header: line,
        metadata: [],
        outline: [],
        source_lines: [],
        unnumbered_source: [],
        raw_lines: [line],
        matched_range: null,
      };
      items.push(item);
      section = "metadata";
      continue;
    }
    if (!item) continue;
    item.raw_lines.push(line);
    if (line === "source:") {
      section = "source";
      continue;
    }
    if (line === "outline:" && section === "metadata") {
      section = "outline";
      continue;
    }
    if (line.startsWith("outline: ") && section === "metadata") {
      item.outline.push(line.slice("outline: ".length));
      continue;
    }
    if (line.startsWith("matched:")) {
      item.matched_range = parseRange(line.slice("matched:".length).trim());
      continue;
    }
    if (section === "outline") {
      item.outline.push(line);
      continue;
    }
    if (line === "" || line === "..." || line === "  …") continue;
    if (preview) {
      item.unnumbered_source.push(preview[1]);
      continue;
    }
    const source =
      /^(\d+)(?::|-)?\t(.*)$/.exec(line) ??
      (item.range.kind === "text" && /^ *(\d+): (.*)$/.exec(line));
    if (source) {
      const number = Number(source[1]);
      if (
        !Number.isSafeInteger(number) ||
        number <= (item.source_lines.at(-1)?.line ?? 0)
      )
        fail("Repeated or unordered visible source lines.");
      // The public Rust/Node presentation numbers a terminal newline as one
      // empty line after the advertised content range.
      if (
        item.range.kind === "text" &&
        (number < item.range.start_line || number > item.range.end_line) &&
        !(number === item.range.end_line + 1 && source[2] === "")
      )
        fail("Visible source falls outside the item's public range.");
      item.source_lines.push({ line: number, text: source[2] });
      continue;
    }
    item.metadata.push(line);
  }
  if (!items.length && !emptyReason)
    fail("Missing explicit empty result or ranked items.");
  return { text, items, freshness, empty_reason: emptyReason };
}

export function scoreResponse(response, gold, options = {}) {
  return evaluateResponse(response, gold, {
    parseResponse: parseVisibleResponse,
    ...options,
  });
}

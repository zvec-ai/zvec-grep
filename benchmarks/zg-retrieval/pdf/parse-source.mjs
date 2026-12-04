import assert from "node:assert/strict";
import { stripVTControlCharacters } from "node:util";
import { parseDetail } from "./parse.mjs";

/** Retain Source verbatim, separate from metadata parsing. */
export function parseDetailWithSources(stdout, context) {
  const items = parseDetail(stdout, context);
  const sources = new Map();
  let rank,
    active = false;
  for (const line of stripVTControlCharacters(stdout)
    .replaceAll("\r\n", "\n")
    .split("\n")) {
    if (active && line.startsWith("    ")) {
      sources.get(rank).push(line.slice(4));
      continue;
    }
    if (active && !line.trim()) {
      sources.get(rank).push("");
      continue;
    }
    active = false;
    const header = /^ {2}#(\d+) /.exec(line);
    if (header) rank = Number(header[1]);
    if (line === "  Source:") {
      assert.ok(rank && !sources.has(rank), "ambiguous Source section");
      sources.set(rank, []);
      active = true;
    }
  }
  return items.map((item) => ({
    ...item,
    source: sources.has(item.rank)
      ? sources.get(item.rank).join("\n").trimEnd()
      : null,
  }));
}

import assert from "node:assert/strict";
import { createReadStream } from "node:fs";
import { open, readFile } from "node:fs/promises";
import { createInterface } from "node:readline";

const MARKER = '"report_storage":"call-lines-v1"';

// Full HR with five repeats can exceed V8's single-string limit. Keep ordinary
// JSON, but serialize each call independently; raw evidence remains unchanged.
export async function writePageReport(path, report) {
  const file = await open(path, "w");
  try {
    await file.writeFile(`{\n${MARKER},\n`);
    for (const [key, value] of Object.entries(report)) {
      if (key === "calls" || key === "report_storage" || value === undefined)
        continue;
      await file.writeFile(
        `${JSON.stringify(key)}:${JSON.stringify(value)},\n`,
      );
    }
    await file.writeFile('"calls":[\n');
    for (const [index, call] of (report.calls ?? []).entries())
      await file.writeFile(`${index ? "," : ""}${JSON.stringify(call)}\n`);
    await file.writeFile("]\n}\n");
  } finally {
    await file.close();
  }
}

export async function readPageReport(path) {
  const file = await open(path, "r");
  const prefix = Buffer.alloc(64);
  try {
    await file.read(prefix, 0, prefix.length, 0);
  } finally {
    await file.close();
  }
  if (!prefix.toString("utf8").startsWith(`{\n${MARKER},\n`))
    return JSON.parse(await readFile(path, "utf8"));

  const lines = createInterface({
    input: createReadStream(path),
    crlfDelay: Infinity,
  });
  const report = {};
  let state = "open";
  try {
    for await (const line of lines) {
      if (state === "open") {
        assert.equal(line, "{");
        state = "marker";
      } else if (state === "marker") {
        assert.equal(line, `${MARKER},`);
        state = "fields";
      } else if (state === "fields") {
        if (line === '"calls":[') {
          report.calls = [];
          state = "calls";
          continue;
        }
        assert.ok(line.endsWith(","), "invalid page report property");
        const field = JSON.parse(`{${line.slice(0, -1)}}`);
        assert.equal(Object.keys(field).length, 1);
        const key = Object.keys(field)[0];
        assert.ok(
          !Object.hasOwn(report, key),
          "duplicate page report property",
        );
        assert.ok(key !== "calls" && key !== "report_storage");
        Object.defineProperty(report, key, {
          value: field[key],
          enumerable: true,
          writable: true,
          configurable: true,
        });
      } else if (state === "calls") {
        if (line === "]") {
          state = "close";
          continue;
        }
        assert.equal(line.startsWith(","), report.calls.length > 0);
        report.calls.push(
          JSON.parse(line.startsWith(",") ? line.slice(1) : line),
        );
      } else if (state === "close") {
        assert.equal(line, "}");
        state = "done";
      } else {
        assert.fail("trailing page report content");
      }
    }
  } finally {
    lines.close();
  }
  assert.equal(state, "done", "incomplete page report");
  return report;
}

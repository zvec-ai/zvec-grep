import test from "node:test";
import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { EventEmitter } from "node:events";
import { syncBuiltinESMExports } from "node:module";
import { PassThrough } from "node:stream";
import { run } from "../core/io.mjs";

test("process output decodes UTF-8 across chunks for results and logs", async (t) => {
  let child;
  const spawn = t.mock.method(childProcess, "spawn", () => child);
  syncBuiltinESMExports();
  try {
    for (const code of [0, 2]) {
      child = Object.assign(new EventEmitter(), {
        stdout: new PassThrough(),
        stderr: new PassThrough(),
      });
      const log = [];
      const pending = run("fixture", [], { log: (text) => log.push(text) });
      for (const stream of [child.stdout, child.stderr]) {
        stream.write(Buffer.from([0xe2]));
        stream.write(Buffer.from([0x82, 0xac]));
        stream.end();
      }
      child.emit("close", code, null);
      const result = await pending.catch((error) => error.result);
      assert.equal(result.code, code);
      assert.equal(result.stdout, "€");
      assert.equal(result.stderr, "€");
      assert.equal(Buffer.byteLength(result.stdout), 3);
      assert.deepEqual(log, ["€", "€"]);
    }
  } finally {
    spawn.mock.restore();
    syncBuiltinESMExports();
  }
});

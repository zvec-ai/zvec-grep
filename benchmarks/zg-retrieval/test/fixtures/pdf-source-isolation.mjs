import { cp, mkdir, mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";

/** A fresh process can exercise absent sources without touching the real checkout. */
export async function copyHarnessWithoutPdfSources(t) {
  const root = await realpath(
    await mkdtemp(join(tmpdir(), "pdf-missing-sources-")),
  );
  t.after(() => rm(root, { recursive: true, force: true }));
  await cp(
    new URL("../../", import.meta.url),
    join(root, "benchmarks/zg-retrieval"),
    {
      recursive: true,
      filter: (source) => basename(source) !== ".generated",
    },
  );
  const scripts = join(root, ".github/scripts");
  await mkdir(scripts, { recursive: true });
  await cp(
    new URL(
      "../../../../.github/scripts/retrieval-pr-comment.mjs",
      import.meta.url,
    ),
    join(scripts, "retrieval-pr-comment.mjs"),
  );
  return root;
}

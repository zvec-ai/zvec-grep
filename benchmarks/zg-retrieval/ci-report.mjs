import { main as zgMain } from "./reports/ci.mjs";
import { main as combinedMain } from "./expansion/combined.mjs";
import { runCli } from "./core/cli.mjs";

runCli(import.meta.url, () =>
  process.argv.includes("--pdf") ? combinedMain() : zgMain(),
);

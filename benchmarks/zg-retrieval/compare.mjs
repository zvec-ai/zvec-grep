import { main as zgMain } from "./reports/compare.mjs";
import { main as combinedMain } from "./expansion/compare.mjs";
import { runCli } from "./core/cli.mjs";

runCli(import.meta.url, () =>
  process.argv.includes("--baseline") ? combinedMain() : zgMain(),
);

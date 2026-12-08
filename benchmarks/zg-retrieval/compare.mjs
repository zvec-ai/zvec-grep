import { main as zgMain } from "./reports/compare.mjs";
import { runCli } from "./core/cli.mjs";

runCli(import.meta.url, async () => {
  if (!process.argv.includes("--baseline")) return zgMain();
  const { main } = await import("./expansion/compare.mjs");
  return main();
});

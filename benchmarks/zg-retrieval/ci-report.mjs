import { main as zgMain } from "./reports/ci.mjs";
import { runCli } from "./core/cli.mjs";

runCli(import.meta.url, async () => {
  if (!process.argv.includes("--pdf")) return zgMain();
  const { main } = await import("./expansion/combined.mjs");
  return main();
});

// The npm counterpart of deny.toml: every package in package-lock.json must have a license
// from these lists. What ends up in the built App (dependencies) must be permissive; the
// fonts are under the SIL Open Font License, which allows bundling them with any software.
// Build and test tools (devDependencies) never reach dist/, and may also be MPL-2.0
// (lightningcss, which Vite and Tailwind need), BlueOak-1.0.0, or CC-BY-4.0 (caniuse-lite's data).
import { readFileSync } from "node:fs";

const PERMISSIVE = ["MIT", "ISC", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "0BSD", "BlueOak-1.0.0"];
const SHIPPED = new Set([...PERMISSIVE, "OFL-1.1"]);
const BUILD_ONLY = new Set([...PERMISSIVE, "MPL-2.0", "CC-BY-4.0"]);

const lock = JSON.parse(readFileSync(new URL("../package-lock.json", import.meta.url), "utf8"));
const bad = [];
for (const [path, pkg] of Object.entries(lock.packages)) {
  if (!path) continue;
  const allowed = pkg.dev ? BUILD_ONLY : SHIPPED;
  const license = pkg.license ?? "(none)";
  if (!allowed.has(license)) bad.push(`${path.replace(/^.*node_modules\//, "")} ${pkg.version}: ${license}${pkg.dev ? " (dev)" : ""}`);
}
if (bad.length) {
  console.error("Licenses not allowed (web/scripts/check-licenses.mjs):\n  " + bad.join("\n  "));
  process.exit(1);
}
console.log(`licenses ok: ${Object.keys(lock.packages).length - 1} packages`);

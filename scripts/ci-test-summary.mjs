// Extract the useful lines from a failed `cargo test` log into a Markdown
// block for the GitHub job summary. The summary is readable without a token,
// so a red CI can be diagnosed from the Actions page alone.
//
// Usage: node scripts/ci-test-summary.mjs <log-file> [runner-label]
// Reads the file and prints Markdown to stdout. Exits 0 even when the log
// contains failures; the caller already knows the test run failed.

import { readFileSync } from "node:fs";

const [file, runner = "unknown"] = process.argv.slice(2);
if (!file) {
  console.error("usage: ci-test-summary.mjs <log-file> [runner-label]");
  process.exit(2);
}

const log = readFileSync(file, "utf8");
const lines = log.split(/\r?\n/);

// Lines worth showing: compiler/linker errors, panics, the failures list,
// and the final tally. Everything else (Compiling..., test ... ok) is noise.
const interesting = /^(error(\[E\d+\])?:|warning: unused|.*panicked at|.*FAILED|failures:|test result:|---- .* stdout ----|\s+--> |\s*= (note|help):|.*assertion .* failed|.*left:|.*right:|\s*\+\s+|\s*-\s+)/;

// A panic's message sits on the line AFTER "panicked at", so keep one
// trailing line for every hit.
const picked = [];
for (let i = 0; i < lines.length; i++) {
  if (interesting.test(lines[i])) {
    picked.push(lines[i]);
    if (/panicked at|assertion .* failed/.test(lines[i]) && lines[i + 1] !== undefined) {
      picked.push(lines[i + 1]);
    }
  }
}
const shown = picked.length > 0 ? picked : lines.slice(-60);

// Collapse runs of "test x ... ok" that slipped through; keep order.
const out = [];
for (const line of shown) {
  if (out.length >= 120) break;
  out.push(line);
}

const tally = lines.find(l => l.startsWith("test result:")) ?? "(no tally line found)";

process.stdout.write(
  [
    `## Rust tests failed on ${runner}`,
    "",
    tally,
    "",
    "```",
    ...out,
    "```",
    "",
  ].join("\n"),
);

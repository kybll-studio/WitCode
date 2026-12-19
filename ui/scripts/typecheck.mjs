// WitCode UI baseline typecheck runner.
//
// Runs `tsc --noEmit` for the app + vite-config projects. The vendored UI
// source (v4.2.0, commit 82a618d4) ships with a small number of pre-existing type errors
// (upstream packages/ui has no `typecheck`/`build: tsc` script, so these were not
// caught upstream). They are listed explicitly below and reported as warnings;
// any other TypeScript error fails the command.
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const tscBin = resolve(root, "node_modules/typescript/bin/tsc");

/** Known pre-existing errors in unmodified upstream `ui/src` files. */
const KNOWN_UPSTREAM = [
  /^src\/presentation\/pptxRendererPreviewEngine\.ts\(\d+,\d+\): error TS(?:2345|2739):/,
  /^src\/v4\/V4InteractionDialogs\.tsx\(\d+,\d+\): error TS2322: Type 'string \| undefined' is not assignable to type '"yolo" \| "guarded" \| undefined'\./,
];

function typecheck(tsconfig) {
  const result = spawnSync(
    process.execPath,
    [tscBin, "--noEmit", "--pretty", "false", "-p", tsconfig],
    { cwd: root, encoding: "utf8" },
  );
  const output = `${result.stdout ?? ""}${result.stderr ?? ""}`;
  const blocks = output
    .split(/\r?\n(?=\S)/)
    .map((block) => block.trimEnd())
    .filter((block) => /error TS\d+:/.test(block));

  const unexpected = [];
  let knownCount = 0;
  for (const block of blocks) {
    const firstLine = block.split(/\r?\n/, 1)[0] ?? "";
    if (KNOWN_UPSTREAM.some((pattern) => pattern.test(firstLine))) {
      knownCount += 1;
      console.warn(`[known upstream type error] ${block}`);
    } else {
      unexpected.push(block);
    }
  }

  if (result.error) {
    console.error(`[typecheck] failed to run tsc: ${result.error.message}`);
    return false;
  }
  if (unexpected.length > 0) {
    for (const block of unexpected) console.error(block);
    console.error(`[typecheck] ${tsconfig}: ${unexpected.length} unexpected error(s)`);
    return false;
  }
  console.log(
    `[typecheck] ${tsconfig}: ok` +
      (knownCount > 0 ? ` (${knownCount} known upstream WitCode source error(s) ignored)` : ""),
  );
  return true;
}

const ok = typecheck("tsconfig.app.json") && typecheck("tsconfig.node.json");
process.exit(ok ? 0 : 1);

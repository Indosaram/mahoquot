#!/usr/bin/env bun
// Compares the request shape of the current npm `stable` Claude Code release
// with the snapshot the gateway's wire profile was pinned to
// (crates/gateway/src/claude_wire.rs, PINNED_CLI_VERSION). The version string
// follows npm at runtime; everything this script extracts does not, so a
// difference here means the profile must be re-audited.
//
//   bun scripts/claude-wire-audit.mjs            # compare, exit 1 on drift
//   bun scripts/claude-wire-audit.mjs --write    # rewrite the snapshot
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SNAPSHOT = new URL("../docs/reference/claude-code-wire.json", import.meta.url);
const REGISTRY = "https://registry.npmjs.org/@anthropic-ai/claude-code";
const PLATFORM = "linux-x64";

const tags = (await (await fetch(REGISTRY)).json())["dist-tags"];
const version = tags.stable;
const pkg = `@anthropic-ai/claude-code-${PLATFORM}`;
const url = `https://registry.npmjs.org/${pkg}/-/claude-code-${PLATFORM}-${version}.tgz`;
const work = mkdtempSync(join(tmpdir(), "claude-wire-audit-"));
try {
  const tgz = join(work, "pkg.tgz");
  writeFileSync(tgz, Buffer.from(await (await fetch(url)).arrayBuffer()));
  execFileSync("tar", ["xzf", tgz, "-C", work]);
  const binary = readFileSync(join(work, "package", "claude"));
  const marker = binary.indexOf(`// Version: ${version}`, Math.floor(binary.length / 2));
  if (marker < 0) throw new Error(`no bundled source for ${version}`);
  const js = binary.subarray(marker).toString("latin1");
  const node = /npm\/\? node\/(v\d+\.\d+\.\d+)/.exec(binary.toString("latin1"))?.[1];

  const betas = new Set();
  for (const m of js.matchAll(/[A-Za-z_$][\w$]*\("([a-z_0-9]+)","([a-z0-9-]+-20\d\d-?\d\d-?\d\d)"\)/g)) {
    betas.add(`${m[1]}=${m[2]}`);
  }
  const billingAt = js.indexOf("x-anthropic-billing-header: cc_version=");
  const billingFn = js.slice(Math.max(0, billingAt - 4000), billingAt + 200);
  const billingFields = [...new Set([...billingFn.matchAll(/ (cc_[a-z_]+|cch)=/g)].map((m) => m[1]))];
  const stainless = /="(\d+\.\d+\.\d+)";var [\w$]+=\(\)=>typeof window/.exec(js)?.[1];
  const identities = [
    ...new Set(
      [...js.matchAll(/"(You are (?:Claude Code, Anthropic's official CLI for Claude[^"]*|a Claude agent, built on Anthropic's Claude Agent SDK\.))"/g)].map((m) => m[1]),
    ),
  ];
  const current = {
    version,
    node,
    stainless_package_version: stainless,
    billing_fields: billingFields,
    identities: identities.sort(),
    betas: [...betas].sort(),
  };

  if (process.argv.includes("--write")) {
    writeFileSync(SNAPSHOT, `${JSON.stringify(current, null, 2)}\n`);
    console.log(`snapshot written for ${version}`);
    process.exit(0);
  }
  const pinned = JSON.parse(readFileSync(SNAPSHOT, "utf8"));
  const drift = [];
  for (const key of ["node", "stainless_package_version"]) {
    if (pinned[key] !== current[key]) drift.push(`${key}: ${pinned[key]} -> ${current[key]}`);
  }
  for (const key of ["billing_fields", "identities", "betas"]) {
    const before = new Set(pinned[key]);
    const after = new Set(current[key]);
    for (const item of after) if (!before.has(item)) drift.push(`${key} + ${item}`);
    for (const item of before) if (!after.has(item)) drift.push(`${key} - ${item}`);
  }
  console.log(`pinned ${pinned.version}, npm stable ${version}`);
  if (drift.length === 0) {
    console.log("no request-shape drift");
  } else {
    for (const line of drift) console.log(line);
    process.exit(1);
  }
} finally {
  rmSync(work, { recursive: true, force: true });
}

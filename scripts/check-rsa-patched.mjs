#!/usr/bin/env node
/** Reject RSA versions before the RUSTSEC-2023-0071 fix, including hidden target/feature paths. */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { realpathSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function patched(version) {
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(version);
  if (!match) return false;
  const [, major, minor, patch, prerelease] = match;
  return BigInt(major) > 0n || BigInt(minor) > 10n ||
    (BigInt(minor) === 10n && (BigInt(patch) > 0n || !prerelease));
}

export function assertPatchedRsa(metadata) {
  assert.ok(metadata && metadata.version === 1, "Cargo metadata format 1 is required");
  assert.ok(typeof metadata.workspace_root === "string" && path.isAbsolute(metadata.workspace_root), "workspace root is missing");
  assert.ok(Array.isArray(metadata.workspace_members) && metadata.workspace_members.length, "workspace members are missing");
  assert.ok(Array.isArray(metadata.packages) && metadata.packages.length, "package metadata is missing");
  assert.ok(metadata.resolve?.root === null && Array.isArray(metadata.resolve.nodes) && metadata.resolve.nodes.length, "resolved workspace graph is required");
  const packages = new Map();
  for (const pkg of metadata.packages) {
    assert.ok(pkg && [pkg.id, pkg.name, pkg.version].every((value) => typeof value === "string" && value.length), "package identity is incomplete");
    assert.ok(!packages.has(pkg.id), "duplicate package identity");
    packages.set(pkg.id, pkg);
  }
  const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
  assert.equal(nodes.size, metadata.resolve.nodes.length, "duplicate resolved package");
  assert.ok(nodes.size === packages.size && [...nodes.keys()].every((id) => packages.has(id)), "resolved package metadata is incomplete");
  for (const id of metadata.workspace_members) {
    const pkg = packages.get(id), node = nodes.get(id);
    assert.ok(pkg && node && pkg.features && !Array.isArray(pkg.features) && typeof pkg.features === "object", "workspace feature metadata is incomplete");
    assert.ok(Array.isArray(node.features) && Object.keys(pkg.features).every((feature) => node.features.includes(feature)), "all workspace features must be resolved");
  }
  // Package names identify RSA even when an incoming dependency edge uses an alias.
  // Every resolved package counts, regardless of its target or dependency kind.
  const rsa = [...nodes.keys()].map((id) => packages.get(id)).filter((pkg) => pkg.name === "rsa");
  for (const pkg of rsa) assert.ok(patched(pkg.version), `rsa ${pkg.version} is before the patched baseline 0.10.0 or has an invalid version`);
  return rsa.map((pkg) => `rsa ${pkg.version}`);
}

function selfTest() {
  function sample() {
    return { version: 1, workspace_root: ROOT, workspace_members: ["app"],
      packages: [{ id: "app", name: "infimount_core", version: "0.8.2", features: { optional_provider: [] } },
        { id: "rsa", name: "rsa", version: "0.10.0", features: {} }],
      resolve: { root: null, nodes: [{ id: "app", features: ["optional_provider"], dependencies: ["rsa"],
        deps: [{ name: "signing_rsa", pkg: "rsa", dep_kinds: [{ kind: null, target: null }] }] },
      { id: "rsa", features: [], dependencies: [], deps: [] }] } };
  }
  assert.deepEqual(assertPatchedRsa(sample()), ["rsa 0.10.0"]);
  for (const version of ["0.10.1", "0.11.0", "1.0.0", "0.10.0+build.1", "0.11.0-rc.1"]) {
    const item = sample();
    item.packages[1].version = version;
    assert.deepEqual(assertPatchedRsa(item), [`rsa ${version}`]);
  }
  const absent = sample();
  absent.packages.pop(); absent.resolve.nodes.pop();
  absent.resolve.nodes[0].dependencies = []; absent.resolve.nodes[0].deps = [];
  assert.deepEqual(assertPatchedRsa(absent), []);
  for (const [kind, target] of [[null, null], [null, 'cfg(target_os = "windows")'],
    ["build", 'cfg(target_os = "macos")'], ["dev", 'cfg(target_arch = "aarch64")']]) {
    const item = sample();
    item.packages.push({ id: "old", name: "rsa", version: "0.9.10", features: {} });
    item.resolve.nodes.push({ id: "old", features: [], dependencies: [], deps: [] });
    item.resolve.nodes[0].dependencies.push("old");
    item.resolve.nodes[0].deps.push({ name: "renamed_legacy_signer", pkg: "old", dep_kinds: [{ kind, target }] });
    assert.throws(() => assertPatchedRsa(item), /rsa 0\.9\.10/, "old RSA alongside a patched signer must fail");
  }
  for (const version of ["0.8.2", "0.9.10", "0.9.999", "0.10.0-rc.1", "invalid"]) {
    const item = sample(); item.packages[1].version = version;
    assert.throws(() => assertPatchedRsa(item), /rsa /);
  }
  for (const mutate of [
    (item) => { delete item.resolve; }, (item) => { item.workspace_members = []; },
    (item) => { item.packages.pop(); }, (item) => { item.resolve.nodes.pop(); },
    (item) => { delete item.packages[1].name; }, (item) => { item.resolve.nodes[0].features = []; },
  ]) {
    const item = sample(); mutate(item);
    assert.throws(() => assertPatchedRsa(item));
  }
  for (const invalid of [null, {}, { packages: [] }]) assert.throws(() => assertPatchedRsa(invalid));
  console.log("RSA patched-dependency guard self-test passed (18 negative cases)");
}

function main() {
  assert.ok(process.argv.length <= 3 && [undefined, "--self-test"].includes(process.argv[2]), "only --self-test is accepted");
  if (process.argv[2] === "--self-test") return selfTest();
  // Resolve the virtual workspace, every member feature and every target. No --filter-platform.
  const raw = execFileSync("cargo", ["metadata", "--locked", "--all-features", "--format-version", "1"], {
    cwd: ROOT, encoding: "utf8", maxBuffer: 64 * 1024 * 1024, stdio: ["ignore", "pipe", "inherit"],
  });
  const metadata = JSON.parse(raw);
  assert.equal(realpathSync(metadata.workspace_root), realpathSync(ROOT), "metadata must describe this repository workspace");
  const versions = assertPatchedRsa(metadata);
  console.log(`RSA patched-dependency guard passed: ${versions.length ? versions.join(", ") : "no RSA dependency"}`);
}

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  try { main(); } catch (error) {
    console.error(`RSA patched-dependency guard failed: ${error.message}`);
    process.exitCode = 1;
  }
}

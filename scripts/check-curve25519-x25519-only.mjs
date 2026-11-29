#!/usr/bin/env node
/**
 * RUSTSEC-2026-0620 explicitly excludes x-only X25519 multiplication.
 * Only the pinned age -> x25519-dalek -> curve25519-dalek 4.1.3 path may
 * use that nonapplicability exception. Every other curve version must be
 * patched. See docs/curve25519-scoped-rustsec-exception.md.
 */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { realpathSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const REGISTRY = "registry+https://github.com/rust-lang/crates.io-index";

function object(value, message) {
  assert.ok(value !== null && typeof value === "object" && !Array.isArray(value), message);
}

function strings(value, message) {
  assert.ok(Array.isArray(value) && value.every((item) => typeof item === "string" && item.length > 0), message);
  assert.equal(new Set(value).size, value.length, `${message}: duplicate entry`);
}

function patched(version) {
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(version);
  if (!match) return false;
  const major = BigInt(match[1]);
  const minor = BigInt(match[2]);
  return major > 5n || (major === 5n && minor >= 1n);
}

export function assertX25519OnlyCurve(metadata) {
  object(metadata, "Cargo metadata must be an object");
  assert.equal(metadata.version, 1, "Cargo metadata format must be version 1");
  assert.ok(typeof metadata.workspace_root === "string" && path.isAbsolute(metadata.workspace_root), "workspace root is missing");
  strings(metadata.workspace_members, "workspace members are missing or invalid");
  assert.ok(metadata.workspace_members.length > 0, "workspace members must not be empty");
  assert.ok(Array.isArray(metadata.packages) && metadata.packages.length > 0, "package metadata is missing");
  object(metadata.resolve, "resolved dependency graph is required");
  assert.equal(metadata.resolve.root, null, "guard must resolve the virtual workspace root");
  assert.ok(Array.isArray(metadata.resolve.nodes) && metadata.resolve.nodes.length > 0, "resolved dependency nodes are missing");

  const packages = new Map();
  for (const pkg of metadata.packages) {
    object(pkg, "package metadata is malformed");
    for (const field of ["id", "name", "version"]) {
      assert.ok(typeof pkg[field] === "string" && pkg[field].length > 0, "package identity is missing");
    }
    assert.ok(pkg.source === null || typeof pkg.source === "string", "package source is missing");
    object(pkg.features, "declared package features are missing");
    assert.ok(!packages.has(pkg.id), "duplicate package identity");
    packages.set(pkg.id, pkg);
  }
  const nodes = new Map();
  for (const node of metadata.resolve.nodes) {
    object(node, "resolved dependency node is malformed");
    assert.ok(packages.has(node.id) && !nodes.has(node.id), "unknown or duplicate resolved package");
    strings(node.features, "resolved feature list is missing or invalid");
    strings(node.dependencies, "resolved dependency list is missing or invalid");
    assert.ok(Array.isArray(node.deps), "resolved dependency edges are missing");
    nodes.set(node.id, node);
  }
  assert.equal(nodes.size, packages.size, "every package must have a resolved node");
  const parents = new Map([...packages.keys()].map((id) => [id, new Set()]));
  for (const node of nodes.values()) {
    const edges = new Set();
    for (const edge of node.deps) {
      object(edge, "resolved dependency edge is malformed");
      assert.ok(typeof edge.name === "string" && edge.name.length > 0, "dependency alias is missing");
      assert.ok(nodes.has(edge.pkg), "dependency edge references an unresolved package");
      assert.ok(Array.isArray(edge.dep_kinds) && edge.dep_kinds.length > 0, "dependency kinds are missing");
      for (const kind of edge.dep_kinds) {
        object(kind, "dependency kind is malformed");
        assert.ok([null, "normal", "build", "dev"].includes(kind.kind), "unknown dependency kind");
        assert.ok(kind.target === null || typeof kind.target === "string", "dependency target is missing or invalid");
      }
      // Aliases, build/dev dependencies and every target condition count.
      // Do not filter edges according to the machine running this guard.
      edges.add(edge.pkg);
      parents.get(edge.pkg).add(node.id);
    }
    assert.ok(node.dependencies.every((id) => nodes.has(id)), "dependency list references an unresolved package");
    assert.ok(edges.size === node.dependencies.length && node.dependencies.every((id) => edges.has(id)), "dependency lists disagree");
  }
  const reachable = new Set();
  const pending = [...metadata.workspace_members];
  for (const id of pending) {
    assert.ok(nodes.has(id), "workspace member is unresolved");
    const declared = Object.keys(packages.get(id).features);
    assert.ok(declared.every((feature) => nodes.get(id).features.includes(feature)), "all workspace features must be resolved");
  }
  while (pending.length > 0) {
    const id = pending.pop();
    if (reachable.has(id)) continue;
    reachable.add(id);
    pending.push(...nodes.get(id).dependencies);
  }
  assert.equal(reachable.size, nodes.size, "resolved graph contains packages disconnected from the workspace");

  const curves = [...packages.values()].filter((pkg) => pkg.name === "curve25519-dalek");
  const exempt = curves.filter((pkg) => pkg.version === "4.1.3");
  assert.equal(exempt.length, 1, "exactly one curve25519-dalek 4.1.3 is required; remove the exception after migration");
  for (const pkg of curves) {
    assert.equal(pkg.source, REGISTRY, "curve25519-dalek must come from the reviewed registry");
    assert.ok(pkg.version === "4.1.3" || patched(pkg.version), "all other curve25519-dalek versions must be stable patched releases >=5.1.0");
  }
  function soleParent(id, name, version) {
    const incoming = [...parents.get(id)];
    assert.equal(incoming.length, 1, `only ${name} ${version} may directly consume the exempt dependency`);
    const pkg = packages.get(incoming[0]);
    assert.ok(pkg.name === name && pkg.version === version && pkg.source === REGISTRY, `only registry ${name} ${version} may directly consume the exempt dependency`);
    return pkg;
  }
  const x25519 = soleParent(exempt[0].id, "x25519-dalek", "2.0.1");
  soleParent(x25519.id, "age", "0.11.5");
  return "age 0.11.5 -> x25519-dalek 2.0.1 -> curve25519-dalek 4.1.3";
}

function selfTest() {
  function sample() {
    const packages = [
      { id: "app", name: "infimount_core", version: "0.8.2", source: null, features: { optional_path: [] } },
      { id: "age", name: "age", version: "0.11.5", source: REGISTRY, features: {} },
      { id: "x25519", name: "x25519-dalek", version: "2.0.1", source: REGISTRY, features: {} },
      { id: "curve4", name: "curve25519-dalek", version: "4.1.3", source: REGISTRY, features: {} },
      { id: "curve5", name: "curve25519-dalek", version: "5.1.0", source: REGISTRY, features: {} },
    ];
    const metadata = { version: 1, workspace_root: ROOT, workspace_members: ["app"], packages,
      resolve: { root: null, nodes: packages.map((pkg) => ({ id: pkg.id, dependencies: [], deps: [], features: pkg.id === "app" ? ["optional_path"] : [] })) } };
    edge(metadata, "app", "age");
    edge(metadata, "app", "curve5");
    edge(metadata, "age", "x25519");
    edge(metadata, "x25519", "curve4");
    return metadata;
  }
  function edge(metadata, from, to, kind = null, target = null, name = to) {
    const node = metadata.resolve.nodes.find((item) => item.id === from);
    node.dependencies.push(to);
    node.deps.push({ name, pkg: to, dep_kinds: [{ kind, target }] });
  }
  function consumer(metadata, to, kind = null, target = null) {
    metadata.packages.push({ id: "other", name: "ed25519-dalek", version: "2.2.0", source: REGISTRY, features: {} });
    metadata.resolve.nodes.push({ id: "other", dependencies: [], deps: [], features: [] });
    edge(metadata, "app", "other", kind, target);
    edge(metadata, "other", to, kind, target, "renamed_crypto_dependency");
  }
  assert.match(assertX25519OnlyCurve(sample()), /x25519-dalek 2\.0\.1/);
  // Safe patched versions and an alias on the permitted dependency still work.
  const safe = sample();
  safe.packages.find((pkg) => pkg.id === "curve5").version = "5.2.0";
  safe.resolve.nodes.find((node) => node.id === "x25519").deps[0].name = "curve_alias";
  assertX25519OnlyCurve(safe);

  const cases = [
    ["missing packages", (item) => { delete item.packages; }],
    ["missing graph", (item) => { delete item.resolve; }],
    ["missing nodes", (item) => { delete item.resolve.nodes; }],
    ["wrong metadata version", (item) => { item.version = 2; }],
    ["non-workspace root", (item) => { item.resolve.root = "app"; }],
    ["missing workspace members", (item) => { delete item.workspace_members; }],
    ["empty workspace", (item) => { item.workspace_members = []; }],
    ["unknown workspace member", (item) => { item.workspace_members = ["missing"]; }],
    ["unresolved optional workspace feature", (item) => { item.resolve.nodes[0].features = []; }],
    ["missing declared features", (item) => { delete item.packages[0].features; }],
    ["duplicate package", (item) => { item.packages.push(structuredClone(item.packages[0])); }],
    ["duplicate node", (item) => { item.resolve.nodes.push(structuredClone(item.resolve.nodes[0])); }],
    ["missing dependency edges", (item) => { delete item.resolve.nodes[0].deps; }],
    ["disagreeing dependency lists", (item) => { item.resolve.nodes[0].dependencies.pop(); }],
    ["unknown edge target", (item) => { item.resolve.nodes[0].deps[0].pkg = "missing"; }],
    ["missing dependency kinds", (item) => { item.resolve.nodes[0].deps[0].dep_kinds = []; }],
    ["malformed target condition", (item) => { item.resolve.nodes[0].deps[0].dep_kinds[0].target = {}; }],
    ["unexpected x25519 version", (item) => { item.packages[2].version = "2.0.2"; }],
    ["unexpected age version", (item) => { item.packages[1].version = "0.12.1"; }],
    ["new direct curve consumer", (item) => consumer(item, "curve4")],
    ["new x25519 consumer", (item) => consumer(item, "x25519")],
    ["age SSH/direct Edwards dependency", (item) => edge(item, "age", "curve4")],
    ["target-only dev curve consumer", (item) => consumer(item, "curve4", "dev", 'cfg(target_os = "windows")')],
    ["target-only build x25519 consumer", (item) => consumer(item, "x25519", "build", 'cfg(target_os = "macos")')],
    ["stale exception after removal", (item) => { item.packages[3].version = "5.1.0"; }],
  ];
  for (const version of ["4.1.2", "4.2.0", "5.0.0", "5.1.0-rc.1", "5.01.0", "invalid"]) {
    cases.push([`unexpected vulnerable or invalid version ${version}`, (item) => { item.packages[4].version = version; }]);
  }
  for (const id of ["curve4", "x25519", "age"]) {
    cases.push([`unreviewed source for ${id}`, (item) => { item.packages.find((pkg) => pkg.id === id).source = "git+https://example.invalid/crypto"; }]);
  }
  for (const [name, mutate] of cases) {
    const item = sample();
    mutate(item);
    assert.throws(() => assertX25519OnlyCurve(item), undefined, name);
  }
  for (const invalid of [null, [], {}, { packages: [] }]) {
    assert.throws(() => assertX25519OnlyCurve(invalid));
  }
  console.log(`curve25519 nonapplicability guard self-test passed (${cases.length + 4} negative cases)`);
}

function main() {
  assert.ok(process.argv.length <= 3 && [undefined, "--self-test"].includes(process.argv[2]), "only --self-test is accepted");
  if (process.argv[2] === "--self-test") return selfTest();
  // Virtual workspace root, all member features, no --filter-platform: Cargo
  // retains all target dependency edges, including Windows/macOS and build/dev.
  const raw = execFileSync("cargo", ["metadata", "--locked", "--all-features", "--format-version", "1"], {
    cwd: ROOT, encoding: "utf8", maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const metadata = JSON.parse(raw);
  assert.equal(realpathSync(metadata.workspace_root), realpathSync(ROOT), "metadata must describe this repository workspace");
  console.log(`${assertX25519OnlyCurve(metadata)}: X25519-only nonapplicability verified for RUSTSEC-2026-0620`);
}

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  try {
    main();
  } catch (error) {
    console.error(`curve25519 nonapplicability guard failed: ${error.message}`);
    process.exitCode = 1;
  }
}

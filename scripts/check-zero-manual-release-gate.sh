#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RELEASE_WORKFLOW="$ROOT_DIR/.github/workflows/release.yml"
DEPENDENCY_WORKFLOW="$ROOT_DIR/.github/workflows/deps-audit.yml"
POST_RELEASE_WORKFLOW="$ROOT_DIR/.github/workflows/post-release.yml"
SYNC_VERSION_WORKFLOW="$ROOT_DIR/.github/workflows/sync-version-after-release.yml"
CANDIDATE_WORKFLOW="$ROOT_DIR/.github/workflows/prepare-release-candidate.yml"
RELEASE_GATE_SCRIPT="$ROOT_DIR/scripts/release-test-gate.sh"
RELEASING_DOC="$ROOT_DIR/docs/releasing.md"
PRODUCT_COVERAGE_MANIFEST="$ROOT_DIR/docs/product-coverage-manifest.json"
PRODUCT_COVERAGE_CHECK="$ROOT_DIR/scripts/check-product-coverage-manifest.mjs"

fail() {
  echo "zero-manual release policy check failed: $*" >&2
  exit 1
}

require_file_contains() {
  local file=$1
  local needle=$2
  grep -Fq -- "$needle" "$file" || fail "$file must contain: $needle"
}

require_file_before() {
  local file=$1
  local first=$2
  local second=$3
  local first_line
  local second_line

  first_line="$(grep -nF -- "$first" "$file" | head -n 1 | cut -d: -f1)"
  second_line="$(grep -nF -- "$second" "$file" | head -n 1 | cut -d: -f1)"

  [[ -n "$first_line" ]] || fail "$file must contain ordered marker: $first"
  [[ -n "$second_line" ]] || fail "$file must contain ordered marker: $second"
  (( first_line < second_line )) ||
    fail "$file must place '$first' before '$second'"
}

extract_job_block() {
  local job=$1
  awk -v target="  ${job}:" '
    $0 == target { in_job = 1; next }
    in_job && /^  [A-Za-z0-9_-]+:/ { exit }
    in_job { print }
  ' "$RELEASE_WORKFLOW"
}

require_job_needs() {
  local job=$1
  local dependency=$2
  require_file_contains "$RELEASE_WORKFLOW" "  ${job}:"
  # Inspect this job's own needs, including inline lists. Finding the dependency
  # elsewhere in the workflow does not make a failing gate block publication.
  node - "$dependency" "$(extract_job_block "$job")" <<'NODE' || fail "$job must depend on $dependency"
const [dependency, block] = process.argv.slice(2);
const needs = block.match(/^    needs:[ \t]*([^\n]*(?:\n      - [^\n]*)*)/m);
const values = needs?.[1].replace(/[\[\],]/g, " ").replace(/^      - /gm, " ").trim().split(/\s+/) ?? [];
if (!values.includes(dependency)) process.exit(1);
NODE
}

required_gates=(
  release-frontend-gate
  release-ui-gate
  release-rust-gate
  release-desktop-smoke
  release-storage-simulator
  release-consistency-gate
  release-policy-gate
)

for gate in "${required_gates[@]}"; do
  require_file_contains "$RELEASE_WORKFLOW" "  ${gate}:"
done

for build_job in build-linux build-macos build-windows; do
  require_job_needs "$build_job" "release-signing-preflight"
  for gate in "${required_gates[@]}"; do
    require_job_needs "$build_job" "$gate"
  done
done

# GITHUB_TOKEN-created tags do not trigger an independent tag-push workflow.
# Keep fresh audits inside the release dependency graph for every entry point.
require_file_contains "$DEPENDENCY_WORKFLOW" "  workflow_call:"
audit_job="$(extract_job_block release-dependency-gate)"
grep -Fxq '    uses: ./.github/workflows/deps-audit.yml' <<<"$audit_job" ||
  fail "release-dependency-gate must invoke the canonical dependency audit"
require_job_needs create-release release-dependency-gate
for gated_job in release-dependency-gate create-release; do
  if grep -Eq '^    (if|continue-on-error):' <<<"$(extract_job_block "$gated_job")"; then
    fail "$gated_job must retain default successful-dependency gating"
  fi
done

required_release_commands=(
  "typecheck"
  "test:unit"
  "test:integration"
  "test:coverage:frontend"
  "test:ui"
  "check-release-consistency.mjs"
  "check-feature-docs.mjs"
  "smoke-install-scripts.sh"
  "cargo fmt --all -- --check"
  "cargo clippy --workspace --all-targets"
  "cargo test --workspace"
  "coverage-rust.sh"
  "smoke-desktop.sh"
  "storage-simulator-gate.sh"
)

for command in "${required_release_commands[@]}"; do
  require_file_contains "$RELEASE_GATE_SCRIPT" "$command"
done

require_file_contains "$RELEASE_WORKFLOW" "smoke-linux-release-artifacts.sh"
require_file_contains "$RELEASE_WORKFLOW" "smoke-linux-upgrade-install.sh"
require_file_contains "$RELEASE_WORKFLOW" "previous-stable to candidate Linux installer upgrade"
require_file_before "$RELEASE_WORKFLOW" "smoke-linux-upgrade-install.sh" "smoke-linux-release-artifacts.sh"
require_file_contains "$RELEASE_WORKFLOW" "check-release-assets.sh"
require_file_contains "$RELEASE_WORKFLOW" "smoke-install-scripts.sh"
require_file_contains "$RELEASE_WORKFLOW" "check-release-consistency.mjs"
require_file_contains "$RELEASE_WORKFLOW" "check-feature-docs.mjs"
require_file_contains "$RELEASE_WORKFLOW" "check-updater-assets.sh"
require_file_contains "$RELEASE_WORKFLOW" "add-sidecar-to-sbom.mjs"
require_file_contains "$RELEASE_WORKFLOW" "pattern: '*-artifacts'"
require_file_contains "$RELEASE_WORKFLOW" "upload-artifact: false"
require_file_contains "$RELEASE_WORKFLOW" "upload-release-assets: false"
if grep -Fq -- "upload-release-assets: true" "$RELEASE_WORKFLOW"; then
  fail "SBOM generation must not implicitly publish release assets"
fi
require_file_contains "$RELEASE_WORKFLOW" "Cryptographically verify updater signatures"
require_file_contains "$RELEASE_WORKFLOW" "Verify Windows Authenticode chain"
require_file_contains "$RELEASE_WORKFLOW" "Re-download and validate draft release assets"
require_file_contains "$RELEASE_WORKFLOW" "Re-download and validate published release"
require_file_contains "$RELEASE_WORKFLOW" "dtolnay/rust-toolchain@1.95.0"
require_file_contains "$RELEASE_WORKFLOW" "Apply tag version before consistency validation"
require_file_contains "$RELEASE_WORKFLOW" "releases/download/\${GITHUB_REF_NAME}"
require_file_contains "$RELEASE_WORKFLOW" "Every release requires updater signing"
require_file_contains "$RELEASE_WORKFLOW" "node scripts/sync-release-version.mjs"
require_file_contains "$RELEASE_WORKFLOW" "node scripts/set-windows-installer-version.mjs"
if grep -Fq -- "sync-release-version.mjs --msi-safe" "$RELEASE_WORKFLOW"; then
  fail "Windows builds must preserve the canonical app/sidecar SemVer"
fi
require_file_contains "$RELEASE_WORKFLOW" "check-release-version-model.mjs"
require_file_contains "$RELEASE_WORKFLOW" "test-packaged-sidecar-checksum.sh"
require_file_contains "$ROOT_DIR/scripts/smoke-linux-release-artifacts.sh" "verify-packaged-sidecar.sh"

require_file_contains "$POST_RELEASE_WORKFLOW" "types: [published]"
require_file_contains "$POST_RELEASE_WORKFLOW" "workflow_run:"
require_file_contains "$POST_RELEASE_WORKFLOW" 'workflows: ["Release"]'
require_file_contains "$POST_RELEASE_WORKFLOW" "github.event.workflow_run.head_branch"
require_file_contains "$POST_RELEASE_WORKFLOW" "github.event.workflow_run.conclusion == 'success'"
require_file_contains "$POST_RELEASE_WORKFLOW" "check-release-links.sh"
require_file_contains "$POST_RELEASE_WORKFLOW" "check-feature-docs.mjs"
require_file_contains "$POST_RELEASE_WORKFLOW" "check-homebrew-update.sh"
require_file_contains "$POST_RELEASE_WORKFLOW" "homebrew-infimount/dispatches"
require_file_contains "$POST_RELEASE_WORKFLOW" "Re-download and validate published assets"
require_file_contains "$POST_RELEASE_WORKFLOW" "INFIMOUNT_REQUIRE_PUBLISHED_RELEASE"
require_file_contains "$POST_RELEASE_WORKFLOW" "smoke-linux-upgrade-install.sh"
require_file_contains "$POST_RELEASE_WORKFLOW" "published previous-stable to candidate Linux installer upgrade"
require_file_contains "$POST_RELEASE_WORKFLOW" "!contains(steps.release.outputs.tag, '-')"

require_file_contains "$SYNC_VERSION_WORKFLOW" "workflow_run:"
require_file_contains "$SYNC_VERSION_WORKFLOW" 'workflows: ["Release"]'
require_file_contains "$SYNC_VERSION_WORKFLOW" "github.event.workflow_run.head_branch"
require_file_contains "$SYNC_VERSION_WORKFLOW" "github.event.workflow_run.conclusion == 'success'"
require_file_contains "$SYNC_VERSION_WORKFLOW" "!contains(github.event.workflow_run.head_branch, '-')"
require_file_contains "$SYNC_VERSION_WORKFLOW" 'node scripts/sync-release-version.mjs "${{ steps.resolve_tag.outputs.tag }}"'
require_file_contains "$SYNC_VERSION_WORKFLOW" "<!-- release-candidate:start -->"

require_file_contains "$CANDIDATE_WORKFLOW" "needs: [validate]"
require_file_contains "$CANDIDATE_WORKFLOW" "contents: read"
require_file_contains "$CANDIDATE_WORKFLOW" "actions: write"
require_file_contains "$CANDIDATE_WORKFLOW" "node scripts/prepare-release-candidate.mjs validate"
require_file_contains "$CANDIDATE_WORKFLOW" "node scripts/prepare-release-candidate.mjs publish"
require_file_before "$RELEASE_WORKFLOW" "check-release-ref" "Require updater signing and report platform signing status"
require_file_before "$RELEASE_WORKFLOW" "Require unpublished release before registry writes" "Stage the exact qualified native images and combined digest"
require_file_before "$RELEASE_WORKFLOW" "Require unpublished release before draft writes" "Create validated draft release"
require_file_before "$RELEASE_WORKFLOW" "Require the same unpublished release before final promotion" "Promote the validated hosted image to its release version"
node --test "$ROOT_DIR/scripts/test-prepare-release-candidate.mjs"

require_file_contains "$RELEASING_DOC" "Zero manual product test execution"
require_file_contains "$RELEASING_DOC" "Manual product test execution must not be a release gate"
require_file_contains "$RELEASING_DOC" 'successful `Release` workflow'

[[ -f "$PRODUCT_COVERAGE_MANIFEST" ]] || fail "docs/product-coverage-manifest.json must exist"
[[ -f "$PRODUCT_COVERAGE_CHECK" ]] || fail "scripts/check-product-coverage-manifest.mjs must exist"
node "$PRODUCT_COVERAGE_CHECK"

printf 'Zero-manual release policy check passed.\n'

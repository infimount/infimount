# Releasing Infimount

This document is the operational checklist for cutting a release.

## 1. Pre-release checks

### Mainline qualification and required checks

Every pull request to `main`, including a documentation-only change, must pass
the following 21 job contexts across seven workflows. Require the individual
jobs because independent sibling failures are not covered by a workflow-level
aggregate. These are check names, not workflow display names.

| Workflow | Required check context |
| --- | --- |
| CI | `Desktop App (Lint & Test)` |
| CI | `Rust MSRV` |
| CI | `macOS Control Crate (Compile & Private Create)` |
| CI | `Windows v2 Updater (ZIP-free)` |
| CI | `Rust Core & Tauri` |
| Coverage | `Frontend Coverage` |
| Coverage | `Rust Coverage` |
| Integration Tests | `Desktop Integration (Vitest)` |
| Integration Tests | `Desktop UI (Playwright CT)` |
| Integration Tests | `Desktop Smoke` |
| Integration Tests | `Storage Simulator (OpenDAL)` |
| Repo Lint | `Rust Formatting (fast)` |
| Repo Lint | `GitHub Actions Lint` |
| Repo Lint | `YAML Lint` |
| Repo Lint | `Markdown Lint` |
| Dependency Audit | `Rust Audit` |
| Dependency Audit | `JavaScript Audit` |
| Release Rehearsal | `Hermetic release rehearsal (Linux)` |
| Release Rehearsal | `Native signing integrity rehearsal (macOS)` |
| Release Rehearsal | `Native signing integrity rehearsal (Windows)` |
| Release Pilot | `Desktop Release Pilot` |

The version-independent `Rust MSRV` context checks the declared Rust 1.95
baseline with the exact 1.95.0 compiler. The supported storage-signing migration
and its qualification requirements are recorded in
[ADR 0018](adr/0018-storage-signing-rsa-migration.md).

The required source for every context is **GitHub Actions** (`github-actions`,
app/integration ID `15368`), as observed on current pull-request check runs.
The active
[main-required-ci ruleset](https://github.com/infimount/infimount/rules/29555510)
targets `~DEFAULT_BRANCH`, with no bypass actors, these 21 required status checks,
and `strict_required_status_checks_policy: true`. Its live configuration was
read back and verified on 2026-12-15. The existing
[main review ruleset](https://github.com/infimount/infimount/rules/12561239)
retains its review and conversation-resolution requirements. Strict mode
requires qualification with the latest `main`, so update the branch and obtain
fresh checks after the base changes. See GitHub's
[required-status-check rules](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#require-status-checks-to-pass-before-merging).

Release Pilot runs on every PR to `main` so its required check cannot disappear
because of a path filter. Hosted Data Plane Qualification and Python Binding
Qualification remain additional path-filtered PR workflows and mandatory release
gates. Their contexts are separate from these 21 universal checks. Requiring
those contexts globally while their workflows can be skipped would block
unrelated PRs. A manually dispatched workflow does not satisfy a PR required
check. See GitHub's
[required-check troubleshooting](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-required-status-checks).

Feature-branch drafts remain permitted. Before final mainline integration,
retarget to `main`, update the branch and obtain fresh qualification. Repo Lint
handles base edits, but the other workflows need a `reopened` or `synchronize`
pull-request event to run again.

The source-controlled workflow definitions do not activate repository settings.
Track the live configuration and enforcement evidence in
[the required-check gate issue](https://github.com/infimount/infimount/issues/207).
Completion requires verifying that a failing required job blocks merge without bypass,
a base update invalidates stale qualification, a documentation-only PR receives
all 21 contexts, and a settings readback confirms the new ruleset's contexts,
source app, strict mode and empty bypass list. Preserve the existing main review
rules while verifying the new ruleset. Passing workflow runs alone do not prove
that GitHub enforces the merge gate.

### Zero manual product test execution

Infimount releases are intended to require **zero manual product test execution**. Manual product test execution must not be a release gate. Before a tag can produce release artifacts, the `Release` workflow runs automated release-gate jobs for frontend tests, Playwright UI tests, Rust tests/coverage, desktop smoke, OpenDAL storage simulator verification, release consistency, feature-doc consistency, install-script smoke, and a release-policy guard that verifies artifact build jobs still depend on those gates.

For UI work, every newly added or changed visible action must be covered by an automated test that performs the action, not just asserts that the control renders. At least one Playwright component/UI test should capture a screenshot snapshot of the intended post-action state for each changed screen-level flow. The split-pane regression test is the reference pattern: open the visible action, assert the resulting controls/copy, assert removed controls stay absent, close the mode, and keep the screenshot under `apps/desktop/playwright/__snapshots__/`.

Real-world pilot evidence may inform promotion, positioning, and follow-on product work, but it is not a substitute for these automated release gates. Release tooling must never infer or claim that a pilot was completed merely because a stable version is being prepared.

The hosted artifact service and native Python package have additional mandatory
release gates. Both Linux container architectures run natively. Five platform
wheels install and execute their policy/binary suite on CPython 3.10 and 3.14.
The Python source archive must rebuild outside the checkout. The publisher loads
the exact qualified container archives, publishes the versioned multiarch image,
attests its digest, and includes both container and Python inventories in the
checksummed release. See [artifact distribution](artifact-distribution.md).
These gates qualify packages and service behavior without deploying a cluster or
running a paid live-provider pilot.

Fresh Rust and production JavaScript dependency audits run inside the `Release`
workflow through the reusable `Dependency Audit` workflow. The publisher requires
that gate to succeed for both tag-push and explicitly dispatched releases.
Independent tag-triggered audits are insufficient because tags created with
`GITHUB_TOKEN` do not start another push-triggered workflow. The audit retains
its documented, dependency-graph-checked exceptions. A passing audit does not
mean that every dependency with an advisory has been upgraded.

Optional local dry run before tagging:

```bash
pnpm test:release
```

For faster local iteration only, you may skip slow checks with:

```bash
INFIMOUNT_RELEASE_GATE_SKIP_UI=1 \
INFIMOUNT_RELEASE_GATE_SKIP_DESKTOP_SMOKE=1 \
INFIMOUNT_RELEASE_GATE_SKIP_RUST_COVERAGE=1 \
INFIMOUNT_RELEASE_GATE_SKIP_STORAGE_SIMULATOR=1 \
pnpm test:release
```

Required release preparation:

1. Ensure `main` is green in all required workflows.
2. Choose the next version deliberately. Infimount is still pre-1.0, so the release line is allowed to use a patch increment for a backward-compatible product increment when that target is explicitly planned. Use a pre-1.0 minor increment when intentionally opening a broader release line or making a materially larger compatibility change. After 1.0, follow normal SemVer major/minor/patch compatibility rules.
3. Configure the updater signing secrets before every release tag. Every release fails before builds if updater signing material is absent. Apple and Windows platform-signing material is optional; when fully configured, platform signatures are built and verified, and when absent, the release is explicitly marked platform-unsigned. Partial platform configuration fails closed.
   - macOS signing/notarization secrets:
     - `APPLE_CERTIFICATE`
     - `APPLE_CERTIFICATE_PASSWORD`
     - `APPLE_SIGNING_IDENTITY`
     - `APPLE_ID`
     - `APPLE_PASSWORD`
     - `APPLE_TEAM_ID`
   - Windows signing secrets:
     - `WINDOWS_CERTIFICATE_BASE64`
     - `WINDOWS_CERTIFICATE_PASSWORD`
   - Tauri updater signing secrets:
     - `TAURI_SIGNING_PRIVATE_KEY`
     - `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`
4. Prepare public release identity:
   - For a prerelease tag `vX.Y.Z-rc.N`, add the matching `docs/release-notes-X.Y.Z-rc.N.md` with the deterministic future release URL `https://github.com/infimount/infimount/releases/tag/vX.Y.Z-rc.N`, then update README, Pages, llms, and feature status copy to identify that exact candidate **without replacing the previous stable release**. The URL is known before publication and must be committed before the immutable tag so Post Release Validation can verify the tagged documentation. Candidate public docs must keep stable install links on the stable channel and link the prerelease explicitly.
   - During source preparation, use neutral `Release candidate` labels and describe packages as available after publication. Reserve claims that a candidate is published or validated for observed workflow results. The consistency checker accepts both neutral labels and historical validated-candidate labels while enforcing the same stable-channel separation.
   - Before a stable tag, run `node scripts/prepare-stable-release-docs.mjs vX.Y.Z`, review and commit its README, CHANGELOG, Pages, llms, and feature release-state changes, then tag that prepared commit. Stable consistency validation rejects `not published yet` language.
   - Release jobs derive manifest versions from the exact tag before running consistency checks. SemVer `+build` metadata is rejected.
5. Confirm no secrets or local artifacts are staged:
   - `git status`
   - `git grep -nE "(AKIA|BEGIN PRIVATE KEY|AIza|SECRET|TOKEN)"` (quick heuristic)

## 2. Hermetic release rehearsal

Before requesting a signed prerelease, run the non-publishing rehearsal:

```bash
pnpm test:release:rehearsal
# retain evidence for inspection:
bash scripts/release-rehearsal.sh --work-dir /tmp/infimount-rehearsal --keep
```

Without `--version`, a prerelease checkout rehearses its checked-out prerelease version verbatim. A stable checkout derives the next patch `rc.1` candidate. Pass `--version` only when intentionally rehearsing a different prerelease version.

This uses only temporary updater keys and deterministic local fixtures. It validates updater signatures and tamper rejection, exact-tag metadata, checksums, SBOM sidecar coverage, fake upload/download byte round-trips, package-sidecar extraction, fixture secret scans, and the prerelease/stable signing-policy matrix. It never invokes `gh`, publishes a release, contacts GitHub, or consumes production secrets. The `Release Rehearsal` workflow runs the Linux aggregate and native macOS/Windows tool checks with read-only permissions.

The rehearsal proves signing **integrity** only. It does not prove Apple notarization/stapling or Gatekeeper trust, trusted Windows Authenticode/SmartScreen reputation, production updater-key correspondence, GitHub publication permissions, or real provider behavior. Those external checks remain required for the production prerelease/stable workflow.

## 3. Create and push tag

### Validate a prepared candidate

After the exact candidate PR passes all required workflows, merge it and verify
that the merged tree matches the reviewed source. The
[`Prepare Release Candidate`](../.github/workflows/prepare-release-candidate.yml)
workflow provides a read-only GitHub Actions entry point for prepared
`vX.Y.Z-rc.N` candidates:

1. Select **Run workflow** on `main`.
2. Enter the exact prepared `candidate_tag`, such as `v0.8.2-rc.1`.
3. Enter the full 40-character merged `main` commit in `expected_sha`.
4. Leave **publish** unchecked. It defaults to `false`.

The validation job has read-only repository permissions. It validates the canonical
repository and workflow, the exact workflow and checkout SHA, the current main
head, the prepared version, and the public release-state documents. The
write-capable job is skipped. A successful validation proves the source checks
passed. It does not test tag-creation permission, signing credentials, published
artifacts or provider deployment, and does not authorize publication.

### Publication authority and explicit workflow publication

Before creating a tag, inspect the current [release-tag ruleset](https://github.com/infimount/infimount/rules/21283553).
As checked on 2026-11-29, it restricts creation, updates and deletion of `v*`
tags and gives its only exception to organization administrators. The Actions
`GITHUB_TOKEN` has no exception. Its `contents: write` permission is necessary
for tag creation but does not override the
[creation restriction](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets#restrict-creations).
The [workflow token](https://docs.github.com/en/actions/concepts/security/github_token)
represents the Actions application. An administrator manually starting a
workflow does not make that token an administrator.

With this policy, use the existing administrator-authenticated checkout route
below after release approval. The resulting tag push starts the canonical
Release workflow. No additional preparation dispatch is needed. Do not weaken
the ruleset or create a new credential merely to retry the preparation job.

The preparation workflow retains an explicit **publish** option for a token
that is already permitted to create the tag, or for a deliberate retry using
an existing identical tag. Selecting it allows the separate write-capable job
to repeat every validation before creating an annotated tag and dispatching
Release with its contents/actions write permissions. An existing tag must
identify the same commit, and an existing release must still be a draft.
Failed draft runs can be retried only while the same exact-source checks pass.
The helper never updates or deletes a tag.

The dispatch carries both the tag and approved SHA. Release verifies the actual
tag, source SHA and current main head before signing, then retains that approved
commit through publication even if main advances during the builds. It rejects
published releases before signing and again before registry, draft and final
publication writes. All existing build, signing, validation, provenance and
draft re-download gates still apply. Manual dispatch supports RC tags only.

The explicit dispatch is required because
[events created by `GITHUB_TOKEN`](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow#triggering-a-workflow-from-a-workflow)
normally do not start another workflow. `workflow_dispatch` is an explicit
exception. The preparation workflow creates no deployment or stable release.

API failures identify the HTTP method, repository route and status, plus a
bounded GitHub request ID when available. Response bodies and credentials are
not logged. A failed tag-reference creation retains its original error if a
follow-up lookup cannot verify a concurrent tag. Only a positively verified
tag at the approved commit permits dispatch to continue. A generic 404 from
older preparation logs does not establish which operation originally failed.

### Tag from an authenticated checkout

An already authorized administrator can create the exact approved candidate
from an authenticated checkout. Set `candidate_tag` and `approved_sha` to the
values from the successful source validation. These are release inputs, not
values to infer from a newer branch head. Then run:

```bash
set -euo pipefail
: "${candidate_tag:?Set the exact validated candidate tag}"
: "${approved_sha:?Set the exact validated main commit}"
git fetch origin main
test "$(git rev-parse origin/main)" = "$approved_sha"
git tag -a "$candidate_tag" "$approved_sha" -m "Infimount ${candidate_tag#v}"
git push origin "refs/tags/$candidate_tag"
```

The source equality check must succeed before tagging. If main has advanced,
repeat source qualification and validation for the intended commit. Never
move or delete an existing release tag to repair a failed attempt. The push is
the release action because it starts the build and publication workflow.

Stable releases can continue to use:

```bash
git checkout main
git pull --ff-only
git tag -a vX.Y.Z -m "Infimount X.Y.Z"
git push origin refs/tags/vX.Y.Z
```

The `Release` workflow is triggered by `v*` tags and will:

- block release builds until automated release gates pass:
  - frontend lint, typecheck, unit tests, integration tests, coverage, and production build
  - Playwright component/UI tests, including screenshot snapshots for changed screen-level visible-action flows
  - Rust format, clippy, workspace tests, and coverage gate
  - desktop launch/migration smoke test under Xvfb
  - OpenDAL storage simulator verification, including read/write/list/stat/delete round trips where supported and WebDAV list reachability
  - optional credential-gated OAuth storage smoke via `scripts/oauth-storage-smoke.sh` when Google Drive or OneDrive test credentials are intentionally supplied; this is not a zero-manual release gate because provider OAuth APIs have no local emulator
  - release consistency checks for app versions, README, GitHub Pages, `CHANGELOG.md`, `docs/llms.txt`, and `docs/release-notes-X.Y.Z.md`
  - feature-doc consistency checks for supported backend names, S3-compatible wording, representative MCP tool names, Workbench copy, Agent Workspaces, and Agent Tasks
  - install-script checksum smoke tests for Linux/macOS shell and Windows PowerShell installers
  - zero-manual release policy check (`scripts/check-zero-manual-release-gate.sh`)
- sync app manifest versions from the pushed tag via `scripts/sync-release-version.mjs` before consistency validation and every platform build
- build Linux, macOS, Windows binaries
- require updater signing and private/public key correspondence for every release tag; platform signing is used and verified when credentials are configured, otherwise stable and prerelease packages are explicitly marked platform-unsigned
- preserve mandatory checksums, SBOM, provenance, artifact verification, and package-bound sidecar integrity; platform-unsigned applications must never be presented as notarized or Authenticode-signed
- run artifact smoke checks, including Linux AppImage launch/migration, `.deb` install/launch/migration, and sidecar extraction/version checks for AppImage, DEB, RPM, DMG, MSI, and NSIS installers
- validate release asset presence, updater metadata, checksum entries, and per-file `.sha256` files
- generate `SHA256SUMS.txt` and per-file checksum files for every published payload, including updater archives, updater signatures, metadata, installers, scripts, and SBOM
- generate mandatory `SBOM.spdx.json` from the release assets plus the three platform sidecars, then require an explicit `infimount_mcp` component with platform-binary checksums
- validate all collected assets, checksums, cryptographic updater signatures, updater URL references, install-script fixtures, SBOM sidecar coverage, and provenance inputs before and after draft upload
- create a draft release, re-download and validate the uploaded assets and checksums, then automatically publish stable tags only after those validations pass; prerelease tags publish with prerelease status
- emit artifact provenance attestation

## 4. Validate the published release

The release workflow performs automated artifact presence, checksum, updater metadata, install-script, package, and provenance checks before publication. After publication, confirm the expected assets exist:

1. Expected assets:
   - `Infimount-amd64.deb`
   - `Infimount-x86_64.rpm`
   - `Infimount-x86_64.AppImage`
   - `Infimount.dmg`
   - `Infimount.msi`
   - `Infimount-setup.exe`
   - `install.sh`
   - `install.ps1`
   - `SHA256SUMS.txt`
   - updater payload archive(s) and matching `.sig` files referenced by `latest.json`
   - `*.sha256` for every published payload
   - `SBOM.spdx.json` with an `infimount_mcp` component
2. Confirm the generated release notes and stable/prerelease marker are correct. For a published prerelease, the release-notes file must contain the exact GitHub release URL rather than `Release: not published yet.`

Manual checksum or install sanity checks are optional spot audits only; they are no longer required release tests because the workflow validates checksums, package structure, and Linux artifact launch/install smoke paths automatically.

### Optional signing verification

The release workflow imports the Windows certificate before bundling, signs the sidecar first, lets Tauri sign the app/installers/updater chain, and verifies Authenticode on the app executable, sidecar, installers, extracted installer executables, and executable updater payloads. It also runs macOS `codesign`, Gatekeeper, sidecar-signature, and notarization-ticket checks before publication. Users can independently spot-check downloaded artifacts:

```bash
# macOS
codesign --verify --deep --strict --verbose=2 /Applications/Infimount.app
spctl --assess --type execute --verbose=2 /Applications/Infimount.app
xcrun stapler validate Infimount.dmg

# Windows (Developer Command Prompt)
signtool verify /pa /all /v Infimount.msi
signtool verify /pa /all /v Infimount-setup.exe
```

The updater public key is embedded in `apps/desktop/src-tauri/tauri.conf.json`; updater signatures are produced only from the corresponding protected private key. Platform sidecar copies are used only to produce and validate the SBOM and are not published as standalone downloads. Installed sidecars live inside each platform's application resources (for example, `Infimount.app/Contents/MacOS/mcp` on macOS and the Infimount installation directory on Windows/Linux), not on the user's `PATH`.

### Tauri v2 updater: no legacy ZIP bundles

Infimount intentionally disables `tauri-plugin-updater`'s default legacy `zip` feature and explicitly retains `rustls-tls`. This removes the vulnerable ZIP 4 dependency implicated in RUSTSEC-2026-0367, -0368, and -0369 without weakening updater signature verification or HTTPS. The upstream updater v2.10.1 Windows path accepts a direct signed MSI or NSIS EXE; only the legacy compressed-bundle handler uses ZIP extraction.

The release contract is:

- `bundle.createUpdaterArtifacts` remains `true` (Tauri v2 format), not `v1Compatible`.
- Windows entries in `latest.json` must reference a signed direct `.msi` or `.exe` payload, never `.zip`.
- Linux v2 uses direct signed AppImage or other supported native package types; macOS retains its signed app archive handling.
- `scripts/check-updater-no-legacy-zip.sh` fails if the deprecated ZIP dependency or default feature returns; `scripts/check-updater-assets.sh` enforces Windows URLs in the signed release metadata.
- Windows updater compilation must pass on the pinned Rust MSRV, and the full Release/Post Release Validation gates must still verify updater signatures and installation/upgrade behavior before publication.

This intentionally stops accepting **legacy Tauri v1 ZIP updater packages** in the desktop updater. It does not disable the Windows MSI/NSIS installer, HTTPS requests, or cryptographic updater signatures. Do not re-enable ZIP merely to support historical archives; escalate any legacy-user migration requirement as a separate reviewed security design.

## 5. Post-release checks

The `Post Release Validation` workflow runs automatically after a successful `Release` workflow completes and validates the exact tag that workflow built. It also retains the `release: published` trigger for releases published outside the canonical release workflow and supports manual dispatch. The successful `Release` workflow trigger is required because events created with the repository `GITHUB_TOKEN` do not normally start another Actions workflow. The post-release workflow verifies tag-specific release links, release/docs consistency, the published release-note marker, re-downloaded assets and updater signatures, and stable-only Homebrew checksum resolution.

For stable tags, `Sync Version After Release` uses the same successful `Release` workflow completion trigger to create the stable-identity sync PR. Prereleases skip both Homebrew work and stable-identity sync.

Manual spot checks remain optional:

1. Confirm GitHub Pages download page still works.
2. Confirm release notes render as expected.
3. For stable releases only, update the Homebrew tap repo (`infimount/homebrew-infimount`) if the dispatch token is not configured. Prereleases never dispatch or update Homebrew:
   - bump Formula and Cask to the released tag
   - update checksums from release assets
   - validate locally:
     - `brew tap infimount/infimount`
     - `brew install infimount`
     - `brew install --cask infimount` (macOS)
4. Merge/publish Homebrew tap changes when not handled by automation.
5. Merge the automated stable-release identity PR (workflow: `Sync Version After Release`) if the stable tag was not already cut from an identity-prepared commit. The workflow is intentionally skipped for prereleases.

## 6. Rollback strategy

If a bad release is published:

1. Mark the release as pre-release or draft again.
2. Delete incorrect assets from the release page.
3. Push a fix and tag a new patch release (`vX.Y.(Z+1)`).
4. Do not reuse/retag an existing published version.

# Artifact service and Python distribution

Release status: this pipeline is part of the
[v0.8.2-rc.1 source candidate](release-notes-0.8.2-rc.1.md), prepared for automated
qualification. Published candidate packages become available after release
publication. Qualified development artifacts can be used for an integration trial
as described below. v0.8.1 remains the stable release.

The [canonical release workflow](../.github/workflows/release.yml) builds the
desktop application, hosted container and Python package from the same release
tag. The hosted and Python tracks are additional mandatory gates before the
release publisher runs. No separate task publishes unqualified builds.

## Qualification matrix

| Artifact | Native build and execution target | Validation |
| --- | --- | --- |
| Hosted image | Linux amd64 | Non-root, read-only root, no-network configuration check |
| Hosted image | Linux arm64 | The same check on a native arm64 runner |
| Python ABI3 wheel | Linux x86_64, glibc 2.28+ | Install and policy/binary tests on CPython 3.10 and 3.14 |
| Python ABI3 wheel | Linux aarch64, glibc 2.28+ | The same native installation tests |
| Python ABI3 wheel | macOS Intel | The same native installation tests |
| Python ABI3 wheel | macOS Apple silicon | The same native installation tests |
| Python ABI3 wheel | Windows amd64 | The same native installation tests |
| Python source archive | Linux x86_64 | Rebuild outside the checkout and test the installed result |

The wheel uses the standard CPython stable ABI beginning with 3.10. Free-threaded
CPython, PyPy and Windows arm64 are not qualified distribution targets. The Linux
wheels use the manylinux 2.28 baseline. Hosted local filesystem confinement is a
Linux service feature and is distinct from the Python client's trusted local-root
contract described in [Python bindings](python-bindings.md).

Pull requests run both [hosted qualification](../.github/workflows/hosted-data-plane.yml)
and [Python qualification](../.github/workflows/python-bindings.yml). Neither has
registry-write permission or a PyPI publication step. Release runs reuse those
workflows. The publisher loads the exact container archives that passed native
tests instead of rebuilding them in the publishing job.

## Development artifacts before release

Successful native container jobs on pushes to `main` retain the exact tested
images as `hosted-image-amd64` and `hosted-image-arm64` Actions artifacts for
**seven days**. A manual hosted-qualification run can request the same exports
with `retain_images: true`. The reusable workflow accepts that option too.
Ordinary pull-request runs do not export images. Release calls retain the
repository's normal artifact retention policy.

Each image artifact contains its architecture's Docker archive, inspection JSON
and checksum file, for example `amd64.tar.gz`, `amd64.inspect.json` and
`amd64.sha256`. Export checks the Linux architecture, OCI source URL and source
revision against the workflow commit before saving the image. Checksums cover
both the archive and inspection JSON. The architecture-specific names remain
distinct when the release publisher merges both artifact downloads.

Python qualification retains five `python-<platform>-artifacts` wheel artifacts,
`python-source-artifacts` and a separate `python-distribution-inventory` artifact.
The latter contains `python-distribution.json`, generated after all wheel and
source checks pass. It records the exact checkout commit, candidate version,
platform, filename, size and SHA-256 for every qualified Python payload. Its
artifact name stays outside the `python-*-artifacts` collection pattern, so it
cannot become an input to its own inventory job or the release publisher.

Pair a main-push or explicitly dispatched hosted run and Python run with the
**same full source commit**, and require both complete workflows to have
concluded successfully. PR qualification can check out a synthetic merge commit
that differs from the API's branch head SHA. The development intake below uses
the main-push or manual-run identities instead. Release calls continue recording
the actual checked-out tag commit.

An individual artifact can exist before another job in its workflow finishes.
If a path-filtered run is absent or its artifacts expired, dispatch the two
qualification workflows at the intended source ref, selecting `retain_images`
for the hosted run, and verify their resolved commit identities.

For a Linux amd64 trial, set `SOURCE_SHA`, `CANDIDATE_TAG`, `HOSTED_RUN_ID` and
`PYTHON_RUN_ID` to the intended commit, candidate version such as `v0.8.2-rc.1`,
and successful workflow runs. `CANDIDATE_TAG` identifies the expected package
version and does not assert that a public release or Git tag exists. Run from a
clean checkout of that source commit with GitHub CLI access to the artifacts
and a new `candidate` directory:

```bash
set -euo pipefail
test "$(git rev-parse HEAD)" = "$SOURCE_SHA"
git diff --quiet
git diff --cached --quiet
test ! -e candidate
check_run() {
  gh api "repos/infimount/infimount/actions/runs/$1" |
    jq -e --arg sha "$SOURCE_SHA" --arg workflow ".github/workflows/$2" '
      .repository.full_name == "infimount/infimount" and
      .path == $workflow and
      ((.event == "push" and .head_branch == "main") or .event == "workflow_dispatch") and
      .head_sha == $sha and .status == "completed" and .conclusion == "success"
    ' >/dev/null
}
check_run "$HOSTED_RUN_ID" hosted-data-plane.yml
check_run "$PYTHON_RUN_ID" python-bindings.yml
gh run download "$HOSTED_RUN_ID" --repo infimount/infimount \
  --name hosted-image-amd64 --dir candidate/hosted
gh run download "$PYTHON_RUN_ID" --repo infimount/infimount \
  --name python-linux-x86_64-artifacts --dir candidate/python
gh run download "$PYTHON_RUN_ID" --repo infimount/infimount \
  --name python-distribution-inventory --dir candidate/python
(
  cd candidate/hosted
  sha256sum --check amd64.sha256
)
jq -e --arg sha "$SOURCE_SHA" '
  length == 1 and .[0].Architecture == "amd64" and .[0].Os == "linux" and
  .[0].Config.Labels["org.opencontainers.image.revision"] == $sha and
  .[0].Config.Labels["org.opencontainers.image.source"] == "https://github.com/infimount/infimount"
' candidate/hosted/amd64.inspect.json >/dev/null
docker load --input candidate/hosted/amd64.tar.gz
test "$(docker image inspect infimount-hosted:qualification-amd64 --format '{{.Id}}')" = \
  "$(jq -er '.[0].Id' candidate/hosted/amd64.inspect.json)"
python scripts/check-distribution-assets.py candidate/python "$CANDIDATE_TAG" \
  --revision "$SOURCE_SHA" --python-platform linux-x86_64
wheel="$(jq -er '.files[] | select(.platform == "linux-x86_64") | .file' candidate/python/python-distribution.json)"
python -m pip install --no-index "candidate/python/$wheel"
```

Use a fresh Python environment and select the matching wheel artifact and
`--python-platform` for other client platforms. The selected-platform validator
requires exactly one downloaded wheel, checks its identity and metadata, and
compares its size and SHA-256 with the producer's inventory. It reads that
inventory without rewriting it. Full release checks still require all five
wheels and the source archive.

Retain the producer inventory, source SHA, workflow run IDs and artifact metadata
with the internal intake. The successful trusted GitHub workflows provide the
source/build record. A manifest does not authenticate itself, and its hashes
verify transferred bytes rather than constituting a release signature. These CI
artifacts have no canonical release attestation and do not create a public
release, registry tag or PyPI package. Several development commits can carry the
same candidate version, so keep their internal artifact paths and image
references immutable and tied to the full SHA.

An internal operator can import the verified wheel and loaded image into the
chosen package and container repositories, run the organization's scanning
policy, and record the resulting registry digest before deployment. That import
needs the repository endpoints and a scoped publishing identity on a runner that
can reach them. The upstream qualification workflow has no internal-registry
credentials and performs no registry push. Actual platform, identity-provider,
database and storage acceptance remains a deployment step.

## Container identity and access

The image repository is `ghcr.io/infimount/infimount-hosted`. Each release has its
own complete version tag, including `v` and any prerelease suffix. A candidate
such as `v0.8.2-rc.1` cannot move a stable tag. There is no floating `latest` alias.
The publisher refuses to replace an existing version with different platform
digests. Image staging uses run-specific tags. The final version tag is promoted
only after artifact checks, provenance and draft re-download validation pass.
GitHub package access policy determines whether registry authentication
is required. The repository's release token publishes and validates the package.

Download `hosted-image.json` and `SHA256SUMS.txt` from the desired release. Verify
the checksum file against its release provenance, then verify its payload checksums:

```bash
gh attestation verify SHA256SUMS.txt --repo infimount/infimount
sha256sum --check SHA256SUMS.txt
image="$(jq -r .image hosted-image.json)"
digest="$(jq -r .digest hosted-image.json)"
gh attestation verify "oci://$image@$digest" --repo infimount/infimount
docker pull "$image@$digest"
```

`SHA256SUMS.txt` covers the complete release payload. Download all listed files
before running the full checksum command. The image JSON records the index
digest, each native platform manifest digest, each image configuration digest
and the source commit. The image labels carry the same source revision and tag
version. The combined digest is the preferred deployment reference.

Image publication creates no service, network endpoint, identity provider or
cluster resources. [Deployment configuration](hosted-artifact-service.md) remains
explicit. Runtime secrets are never built into the image.

## Python installation and integrity

The release contains five `.whl` files, one source `.tar.gz` and
`python-distribution.json`. The JSON inventory records the source commit and each
file's SHA-256 hash, size and platform. All files are covered by the common release
checksums and GitHub build provenance. Python publication is through GitHub
Release assets. There is no assumed PyPI project, account or upload credential.

After verification, install the wheel for the machine and Python interpreter:

```bash
python -m pip install --no-index --find-links . infimount
```

Run this inside the verified release-download directory. Pip selects the
compatible local wheel and rejects incompatible platforms. The wheel filename
includes the version, `cp310-abi3` and platform tag. See the [binding guide](python-bindings.md) for complete
client configuration and governed operations.

## Publication checks

Before publication, the pipeline verifies the wheel names, metadata versions,
ABI, all five platforms, native extension presence and source archive. It checks
image architecture, non-root user, source labels, native image configuration
digests and combined manifest membership. Release assets include the inventories
before checksums and provenance are generated.

The publisher re-downloads and validates both draft and published release assets.
Post Release Validation repeats the inventory checks, verifies container
provenance, checks both platform digests and executes the downloaded amd64 image
by its immutable combined digest. Native arm64 execution is already a required
prepublication gate. A passing build is not evidence of a deployed production
service or a paid live-provider run.

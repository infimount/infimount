#!/usr/bin/env bash
# Ubuntu VM qualification, not an installer or a production export recipe.
# Requires nfs-kernel-server, nfs-common, strace, Rust 1.95.0, the Python fixture dependencies,
# a built hosted binary, and a disposable PostgreSQL admin URL in the test env.
set -euo pipefail

NFS_REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
NFS_TEST_BINARY="$NFS_REPO_ROOT/target/debug/infimount-hosted"
NFS_TEST_REPORT="$NFS_REPO_ROOT/test-results/managed-nfs.json"
NFS_TEST_PYTHON=python3

usage() {
  cat <<'USAGE'
Usage: scripts/qualify-managed-nfs.sh [--binary PATH] [--report PATH] [--python PATH]

Create a private loopback-only NFSv4.2 fixture on an Ubuntu VM. Qualify core
immutable-file operations through two independently cached mounts, then run
the two-process PostgreSQL workspace qualification against the first mount.
Package installation belongs to the CI workflow. Non-root runners need sudo -n.

Export options: rw,sync,no_subtree_check,no_root_squash,insecure
Mount options:  vers=4.2,proto=tcp,hard,nosharecache

The fixture tests Linux NFS protocol and cache behavior on one host. It does
not qualify a vendor appliance, separate client hosts or NFS server-loss recovery.
USAGE
}

while (($#)); do
  case "$1" in
    --binary|--report|--python)
      if (($# < 2)); then usage >&2; exit 2; fi
      case "$1" in
        --binary) NFS_TEST_BINARY=$2 ;;
        --report) NFS_TEST_REPORT=$2 ;;
        --python) NFS_TEST_PYTHON=$2 ;;
      esac
      shift 2
      ;;
    --help|-h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

if [[ $(uname -s) != Linux ]]; then
  echo "Managed NFS qualification requires a Linux VM." >&2
  exit 1
fi
for command in exportfs mount mount.nfs umount mountpoint findmnt systemctl cargo strace "$NFS_TEST_PYTHON"; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "Missing qualification dependency: $command" >&2
    exit 1
  fi
done
if [[ ! -x $NFS_TEST_BINARY ]]; then
  echo "Build the hosted executable before running NFS qualification." >&2
  exit 1
fi
if [[ -z ${INFIMOUNT_TEST_POSTGRES_ADMIN_URL:-}${INFIMOUNT_TEST_POSTGRES_ADMIN_DSN:-}${INFIMOUNT_TEST_POSTGRES_URL:-}${INFIMOUNT_TEST_POSTGRES_DSN:-} ]]; then
  echo "Provide a disposable PostgreSQL test URL, for example INFIMOUNT_TEST_POSTGRES_URL." >&2
  exit 1
fi

NFS_TEST_UID=$(id -u)
NFS_TEST_PRIVILEGED=()
if [[ $NFS_TEST_UID != 0 ]]; then
  command -v sudo >/dev/null 2>&1 || { echo "sudo is required for this VM fixture." >&2; exit 1; }
  sudo -n true
  NFS_TEST_PRIVILEGED=(sudo -n)
fi

umask 077
NFS_TEST_FIXTURE=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/infimount-managed-nfs.XXXXXXXX")
NFS_TEST_EXPORT="$NFS_TEST_FIXTURE/export"
NFS_TEST_PRIMARY="$NFS_TEST_FIXTURE/primary"
NFS_TEST_PEER="$NFS_TEST_FIXTURE/peer"
NFS_TEST_REMOTE="127.0.0.1:$NFS_TEST_EXPORT"
NFS_TEST_EXPORTED=false

cleanup() {
  local status=$?
  local cleanup_failed=false
  trap - EXIT INT TERM
  for mount_path in "$NFS_TEST_PEER" "$NFS_TEST_PRIMARY"; do
    if mountpoint -q -- "$mount_path"; then
      "${NFS_TEST_PRIVILEGED[@]}" umount -- "$mount_path" || cleanup_failed=true
    fi
  done
  if [[ $NFS_TEST_EXPORTED == true ]]; then
    "${NFS_TEST_PRIVILEGED[@]}" exportfs -u "$NFS_TEST_REMOTE" || cleanup_failed=true
  fi
  # Never descend into an NFS mount that failed to unmount. Leave only our
  # fixture for diagnosis rather than deleting files through a live mount.
  if mountpoint -q -- "$NFS_TEST_PRIMARY" || mountpoint -q -- "$NFS_TEST_PEER"; then
    echo "A fixture mount remains active at $NFS_TEST_FIXTURE" >&2
    cleanup_failed=true
  else
    rm -rf -- "$NFS_TEST_FIXTURE" || cleanup_failed=true
  fi
  if [[ $cleanup_failed == true && $status == 0 ]]; then status=1; fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -m 700 -- "$NFS_TEST_EXPORT" "$NFS_TEST_PRIMARY" "$NFS_TEST_PEER"
NFS_TEST_EXPORT_OPTIONS=rw,sync,no_subtree_check,no_root_squash,insecure
NFS_TEST_MOUNT_OPTIONS=vers=4.2,proto=tcp,hard,nosharecache
"${NFS_TEST_PRIVILEGED[@]}" systemctl start nfs-kernel-server
# -i adds this one runtime export without editing /etc/exports or other exports.
"${NFS_TEST_PRIVILEGED[@]}" exportfs -i -o "$NFS_TEST_EXPORT_OPTIONS" "$NFS_TEST_REMOTE"
NFS_TEST_EXPORTED=true
"${NFS_TEST_PRIVILEGED[@]}" mount -t nfs -o "$NFS_TEST_MOUNT_OPTIONS" "$NFS_TEST_REMOTE" "$NFS_TEST_PRIMARY"
"${NFS_TEST_PRIVILEGED[@]}" mount -t nfs -o "$NFS_TEST_MOUNT_OPTIONS" "$NFS_TEST_REMOTE" "$NFS_TEST_PEER"

"$NFS_TEST_PYTHON" - "$NFS_TEST_PRIMARY" "$NFS_TEST_PEER" "$NFS_TEST_UID" <<'PY'
import json
import os
import platform
import subprocess
import sys

print("NFS client kernel: " + platform.release(), flush=True)

roots = sys.argv[1:3]
for root in roots:
    assert os.stat(root).st_uid == int(sys.argv[3]), "NFS owner mapping changed the service UID"
    record = json.loads(subprocess.check_output(["findmnt", "--json", "--target", root]))["filesystems"][0]
    assert record["fstype"] in ("nfs", "nfs4"), "fixture did not mount real NFS"
    assert "vers=4.2" in record["options"].split(","), "fixture negotiated an unqualified NFS version"
    print("NFS qualification mount: " + json.dumps(record, sort_keys=True), flush=True)
assert os.stat(roots[0]).st_dev != os.stat(roots[1]).st_dev, "mounts unexpectedly share one cached superblock"
PY

cd -- "$NFS_REPO_ROOT"
export INFIMOUNT_TEST_MANAGED_FILE_ROOT="$NFS_TEST_PRIMARY"
export INFIMOUNT_TEST_MANAGED_FILE_PEER="$NFS_TEST_PEER"
# Compile before tracing so a failure tail contains namespace activity rather
# than compiler output. Use the same pinned toolchain as the hosted release gate.
cargo +1.95.0 test -p infimount_core managed_file::tests --no-run --locked
if ! strace -f -qq -o "$NFS_TEST_FIXTURE/namespace.trace" \
  -e trace=openat,newfstatat,statx,pread64,linkat,unlinkat,renameat,fsync,close,mkdirat \
  cargo +1.95.0 test -p infimount_core managed_file::tests --locked; then
  tail -n 350 "$NFS_TEST_FIXTURE/namespace.trace" >&2
  if command -v rg >/dev/null 2>&1; then
    rg -n -C 20 'ESTALE' "$NFS_TEST_FIXTURE/namespace.trace" >&2 || true
  fi
  exit 1
fi
"$NFS_TEST_PYTHON" scripts/qualify-hosted-replicated.py \
  --backend file --content-root "$NFS_TEST_PRIMARY" \
  --binary "$NFS_TEST_BINARY" --report "$NFS_TEST_REPORT"

"$NFS_TEST_PYTHON" - "$NFS_TEST_REPORT" "$NFS_TEST_PRIMARY" "$NFS_TEST_PEER" "$NFS_TEST_EXPORT_OPTIONS" "$NFS_TEST_MOUNT_OPTIONS" <<'PY'
import json
from pathlib import Path
import platform
import subprocess
import sys

report = Path(sys.argv[1])
evidence = json.loads(report.read_text())
evidence["nfs_qualification"] = {
    "server": "Linux kernel NFS server on loopback only",
    "kernel": platform.release(),
    "export_options": sys.argv[4],
    "requested_mount_options": sys.argv[5],
    "mounts": [json.loads(subprocess.check_output(["findmnt", "--json", "--target", root])) for root in sys.argv[2:4]],
    "core_tests": "managed_file::tests against two distinct cached NFS superblocks",
    "scope": "one Ubuntu VM, two mounts and two service processes, no vendor or server-loss claim",
}
report.write_text(json.dumps(evidence, indent=2) + "\n")
PY

echo "Managed NFS qualification passed. Evidence: $NFS_TEST_REPORT"

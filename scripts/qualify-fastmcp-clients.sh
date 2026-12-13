#!/usr/bin/env bash
# Keep the two incompatible MCP Python SDK majors out of the caller's environment.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
QUALIFICATION_PYTHON="${QUALIFICATION_PYTHON:-python3}"
QUALIFICATION_ENVS="$(mktemp -d "${TMPDIR:-/tmp}/infimount-fastmcp.XXXXXX")"
trap 'rm -rf "$QUALIFICATION_ENVS"' EXIT

REPORT_PREFIX=fastmcp-clients
EXTRA_PACKAGES=()
ARGUMENTS=()
while (($#)); do
  case "$1" in
    --report-prefix)
      REPORT_PREFIX="$2"
      shift 2
      ;;
    --hosted-binary)
      EXTRA_PACKAGES=('moto[server,s3]==5.2.6')
      ARGUMENTS+=("$1" "$2")
      shift 2
      ;;
    *)
      ARGUMENTS+=("$1")
      shift
      ;;
  esac
done

for major in 3 4; do
  if [[ "$major" == 3 ]]; then
    client_version=3.4.15
    sdk_version=1.30.0
  else
    client_version=4.2.9
    sdk_version=2.3.0
  fi
  "$QUALIFICATION_PYTHON" -m venv "$QUALIFICATION_ENVS/$major"
  client_python="$QUALIFICATION_ENVS/$major/bin/python"
  "$client_python" -m pip install --disable-pip-version-check \
    "fastmcp==$client_version" "mcp==$sdk_version" "${EXTRA_PACKAGES[@]}"
  "$client_python" "$ROOT/scripts/test-workspace-tools.py" \
    --framework fastmcp --fastmcp-version "$client_version"
  "$client_python" "$ROOT/scripts/qualify-fastmcp-clients.py" \
    --major "$major" "${ARGUMENTS[@]}" --report "$REPORT_PREFIX-$major.json"
done

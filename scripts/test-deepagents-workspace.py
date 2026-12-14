#!/usr/bin/env python3
"""Run remote workspace transport and an exactly pinned DeepAgents contract.

No listener, model API, cloud credential, or native extension is needed. The
transport is a test double. The hosted process qualification separately tests
the production HTTP service, persistence, identity, and isolation.
"""
from __future__ import annotations

import argparse
from importlib.metadata import PackageNotFoundError, version
from pathlib import Path
import sys
import tomllib
import unittest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--deepagents-version", choices=("0.7.15", "0.7.49"), default="0.7.49")
args = parser.parse_args()
try:
    installed = version("deepagents")
except PackageNotFoundError:
    raise SystemExit(f"Install deepagents=={args.deepagents_version} before running this qualification.")
if installed != args.deepagents_version:
    raise SystemExit(f"Install deepagents=={args.deepagents_version}, found {installed}.")

# The installed framework supplies packaging. Keep the base Infimount package
# dependency-free, while checking the extra's real resolver contract in CI.
from packaging.requirements import Requirement

project = tomllib.loads((ROOT / "python/pyproject.toml").read_text())
requirements = project["project"]["optional-dependencies"]["deepagents"]
framework = next(Requirement(item) for item in requirements if Requirement(item).name == "deepagents")
if installed not in framework.specifier:
    raise SystemExit(f"The infimount[deepagents] extra excludes the qualified version: {framework}, {installed}.")
print(f"Qualifying DeepAgents {installed}, LangGraph {version('langgraph')}, Python {sys.version.split()[0]}.", flush=True)
suite = unittest.TestSuite(
    unittest.defaultTestLoader.discover(str(ROOT / "python/tests"), pattern=pattern)
    for pattern in ("test_workspace.py", "test_user_library.py")
)
result = unittest.TextTestRunner(verbosity=2).run(suite)
raise SystemExit(0 if result.wasSuccessful() and result.testsRun > 0 and not result.skipped else 1)

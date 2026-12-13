#!/usr/bin/env python3
"""Require and exercise the selected optional workspace tool framework."""
from __future__ import annotations

import argparse
from importlib.metadata import version
from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
sys.path.insert(0, str(ROOT / "python/tests"))
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--framework", choices=("langgraph", "fastmcp"), required=True)
parser.add_argument("--fastmcp-version", choices=("3.4.15", "4.2.9"), default="4.2.9")
args = parser.parse_args()
expected = "1.3.3" if args.framework == "langgraph" else args.fastmcp_version
installed = version(args.framework)
if installed != expected:
    raise SystemExit(f"Install {args.framework}=={expected}, found {installed}.")

from test_workspace_tools import FastMCPToolTests, LangGraphToolTests, WorkspaceToolTests

selected = LangGraphToolTests if args.framework == "langgraph" else FastMCPToolTests
suite = unittest.TestSuite(
    unittest.defaultTestLoader.loadTestsFromTestCase(test)
    for test in (WorkspaceToolTests, selected)
)
result = unittest.TextTestRunner(verbosity=2).run(suite)
raise SystemExit(0 if result.wasSuccessful() and result.testsRun > 0 and not result.skipped else 1)

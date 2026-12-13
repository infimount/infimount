#!/usr/bin/env python3
"""Run remote workspace transport and real DeepAgents 0.7.49 contract tests.

No listener, model API, cloud credential, or native extension is needed. The
transport is a test double. The hosted process qualification separately tests
the production HTTP service, persistence, identity, and isolation.
"""
from __future__ import annotations

from importlib.metadata import version
from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "python"))
if version("deepagents") != "0.7.49":
    raise SystemExit("Install deepagents==0.7.49 before running this qualification.")
suite = unittest.TestSuite(
    unittest.defaultTestLoader.discover(str(ROOT / "python/tests"), pattern=pattern)
    for pattern in ("test_workspace.py", "test_user_library.py")
)
result = unittest.TextTestRunner(verbosity=2).run(suite)
raise SystemExit(0 if result.wasSuccessful() and not result.skipped else 1)

#!/usr/bin/env python3
"""Check the integration test binary budget in build-budget.toml.

Each integration test target links the library and its dependencies.

    python3 scripts/build-budget.py           # check (CI lint job)
    python3 scripts/build-budget.py --update  # lower recorded values to current
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUDGET = ROOT / "build-budget.toml"


def metadata():
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    return json.loads(out)


def measure():
    meta = metadata()
    members = set(meta["workspace_members"])
    packages = [p for p in meta["packages"] if p["id"] in members]
    test_binaries = sum(1 for p in packages for t in p["targets"] if "test" in t["kind"])
    return test_binaries


def update(text, test_binaries):
    """Keep the lower count and preserve comments and layout."""
    def lower(match):
        return match.group(1) + str(min(int(match.group(2)), test_binaries))

    return re.sub(r"(?m)^(max\s*=\s*)(\d+)", lower, text, count=1)


def check_test_binaries(test_binaries, test_budget):
    errors = []
    print(f"build-budget: integration test binaries {test_binaries} (budget {test_budget})")
    if test_binaries > test_budget:
        errors.append(
            f"{test_binaries} integration test binaries exceed the budget of {test_budget}. "
            "Add new tests to an existing test binary (a module of an existing tests/*.rs "
            "file) instead of a new tests/*.rs file.")
    elif test_binaries < test_budget:
        errors.append(
            f"only {test_binaries} integration test binaries remain; lower test_binaries.max "
            f"from {test_budget} to {test_binaries} in {BUDGET.name} (or run "
            "scripts/build-budget.py --update) so the ratchet keeps the gain.")
    return errors


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--update", action="store_true", help="lower the recorded test binary count")
    return parser.parse_args()


def main():
    args = parse_args()
    budget = tomllib.loads(BUDGET.read_text())
    test_budget = budget["test_binaries"]["max"]
    test_binaries = measure()

    if args.update:
        BUDGET.write_text(update(BUDGET.read_text(), test_binaries))
        print(f"build-budget: updated integration test binary count ({BUDGET.name})")
        return 0

    errors = check_test_binaries(test_binaries, test_budget)
    for error in errors:
        print(f"::error::build-budget: {error}" if os.environ.get("GITHUB_ACTIONS")
              else f"build-budget: error: {error}", file=sys.stderr)
    if errors:
        return 1
    print("build-budget: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())

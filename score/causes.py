#!/usr/bin/env python3
"""causes.py LOG [--group]: the first cause of each failed test, from the .log that score.py keeps beside its results."""
import argparse
import collections
import pathlib
import re

RESULT = re.compile(r"^\[\s*\d+%\]\s+(\S+)(?:\s+'[^']*')?\s+(?:w\d+\s+)?\[ (?:retry-)?fail \]")
CAUSE = re.compile(r"^mysqltest: |^Returned error|^Query: |^Query sent to server: |^Expected error|^Query was expected|check-testcase|\[ERROR\]"
                   r"|^Could not|^mysql-test-run: \*\*\*|^[-+](?![-+])")
OWN = re.compile(r"`[^`]*`|\"[^\"]*\"|\b\d+\b")


def causes(log):
    """Each failed test with the lines that tell why; of several tries the first."""
    seen = set()
    for part in re.split(r"^(?=\[\s*\d+%\]\s)", log, flags=re.M):
        found = RESULT.match(part)
        if found and found[1] not in seen:
            seen.add(found[1])
            yield found[1], [line for line in part.splitlines() if CAUSE.search(line)]


def group_of(lines):
    """
    >>> group_of(["mysqltest: At line 3: Query failed.", "Returned error: ER_X(12): no `t`"])
    'Returned error: ER_X(#): no #'
    >>> group_of(["Query sent to server: 'RESET BINARY LOGS AND GTIDS'", "Returned error: ER_X(12): not yet 'this statement'"])
    "Returned error: ER_X(#): not yet 'this statement': RESET BINARY LOGS"
    """
    told = next((line for line in lines if line.startswith("Returned error")), None)
    if told is None and lines and lines[0][0] in "-+":
        return "the result differs"
    query = next((line for line in lines if line.startswith("Query")), None)
    if told and query and told.rstrip().endswith("'this statement'"):
        return OWN.sub("#", told.rstrip()) + ": " + " ".join(query.partition("'")[2].rstrip("'").split()[:3]).upper()
    return OWN.sub("#", told or (lines[0] if lines else "no cause in the log"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=pathlib.Path)
    parser.add_argument("--lines", type=int, default=4)
    parser.add_argument("--width", type=int, default=180)
    parser.add_argument("--group", action="store_true")
    a = parser.parse_args()
    found = list(causes(a.log.read_text(errors="replace")))
    if not a.group:
        for test, lines in found:
            print("\n  ".join([test, *(line[:a.width] for line in lines[:a.lines])]))
        return
    groups = collections.defaultdict(list)
    for test, lines in found:
        groups[group_of(lines)].append(test)
    for cause, tests in sorted(groups.items(), key=lambda g: -len(g[1])):
        print(len(tests), cause[:a.width], "\n   ", " ".join(tests)[:a.width])


if __name__ == "__main__":
    main()

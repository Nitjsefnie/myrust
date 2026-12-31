#!/usr/bin/env python3
"""Writes what a running MySQL makes of each expression of a file (one in a line): a file of crates/item/tests.

Usage: expression_cases.py EXPRESSIONS OUTPUT MYSQL_CLIENT_COMMAND...
A line is expression, value, error, warning, type, length, decimals and flags of the column.
"""
import re
import subprocess
import sys

from arithmetic_cases import COLUMN


def main():
    """Asks MySQL and writes the file."""
    with open(sys.argv[1], encoding="utf-8") as file:
        cases = [line for line in file.read().splitlines() if line]
    sql = "SET NAMES utf8mb4, time_zone = '+00:00', timestamp = 1600000000;\n" + "".join(f"SELECT '#' AS m;\nSELECT {e} AS v;\nSHOW WARNINGS;\n" for e in cases)
    answer = subprocess.run(
        [*sys.argv[3:], "--force", "--column-type-info", "-t"], input=sql.encode(), stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, check=False
    ).stdout.decode()
    blocks = re.split(r"^\| # +\|\n\+-+\+\n", answer, flags=re.M)[1:]
    if len(blocks) != len(cases):
        sys.exit(f"{len(blocks)} answers to {len(cases)} questions")
    with open(sys.argv[2], "w", encoding="utf-8") as out:
        for expression, block in zip(cases, blocks):
            value = re.search(r"^\| +v +\|\n\+-+\+\n\| *(.*?) *\|\n", block, flags=re.M)
            warnings = re.findall(r"^\| (Error|Warning) +\| +(\d+) \| (.*?) +\|$", block, flags=re.M)
            columns = ["".join(m) for m in COLUMN.findall(block)][:4] if value else []
            texts = ["|".join(f"{code} {text}" for level, code, text in warnings if level == wanted)
                     for wanted in ("Error", "Warning")]
            print(expression, value[1] if value else "", *texts, *columns, sep="\t", file=out)
    print(f"{len(cases)} cases")


if __name__ == "__main__":
    main()

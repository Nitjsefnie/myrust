#!/usr/bin/env python3
"""Writes crates/item/tests/arithmetic.tsv: what a running MySQL makes of `a op b` for literals of every type.

Usage: arithmetic_cases.py OUTPUT MYSQL_CLIENT_COMMAND...
A line is left operand, operator, right operand, value, error, warning, type, length, decimals and flags of the column.
"""
import itertools
import re
import subprocess
import sys

OPERANDS = (
    "0", "1", "7", "9223372036854775807", "9223372036854775808", "18446744073709551615", "1.5", "0.000000000000000000000000000001",
    "99999999999999999999999999999999999999999999999999999999999999999", "2.5e0", "1e308", "'12abc'", "'3.25'", "NULL", "TRUE",
    "0x41", "b'101'",
)
OPERATORS = ("+", "-", "*")
COLUMN = re.compile(r"^Type:\s+(\S+)|^Length:\s+(\d+)|^Decimals:\s+(\d+)|^Flags:\s+(.*?)\s*$", re.M)


def main():
    """Asks MySQL and writes the file."""
    cases = list(itertools.product(OPERANDS, OPERATORS, OPERANDS))
    sql = ["SET NAMES utf8mb4;\n"]
    for a, op, b in cases:
        sql.append(f"SELECT '#' AS m;\nSELECT {a} {op} {b} AS v;\nSHOW WARNINGS;\n")
    answer = subprocess.run(
        [*sys.argv[2:], "--force", "--column-type-info", "-t"], input="".join(sql).encode(), stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, check=False
    ).stdout.decode()
    blocks = re.split(r"^\| # +\|\n\+-+\+\n", answer, flags=re.M)[1:]
    if len(blocks) != len(cases):
        sys.exit(f"{len(blocks)} answers to {len(cases)} questions")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        for (a, op, b), block in zip(cases, blocks):
            value = re.search(r"^\| +v +\|\n\+-+\+\n\| *(.*?) *\|\n", block, flags=re.M)
            warnings = re.findall(r"^\| (Error|Warning) +\| +(\d+) \| (.*?) +\|$", block, flags=re.M)
            columns = ["".join(m) for m in COLUMN.findall(block)][:4] if value else []
            error = "|".join(f"{code} {text}" for level, code, text in warnings if level == "Error")
            warning = "|".join(f"{code} {text}" for level, code, text in warnings if level == "Warning")
            print(a, op, b, value[1] if value else "", error, warning, *columns, sep="\t", file=out)
    print(f"{len(cases)} cases")


if __name__ == "__main__":
    main()

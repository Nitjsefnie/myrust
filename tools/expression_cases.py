#!/usr/bin/env python3
"""Writes what a running MySQL makes of each expression of a file (one in a line): a file of crates/item/tests.

Usage: expression_cases.py [--table COLUMNS | --group COLUMNS] EXPRESSIONS OUTPUT MYSQL_CLIENT_COMMAND...
COLUMNS has a line for each column of a table: name, type and its value in each row; then every expression is asked for each row, and a case is
written as `expression @row`. With --group each is asked for all rows together, for the first three and for none: `expression @first-last`.
A line is expression, value, error, warning, type, length, decimals and flags of the column.
"""
import re
import subprocess
import sys

COLUMN = re.compile(r"^Type:\s+(\S+)|^Length:\s+(\d+)|^Decimals:\s+(\d+)|^Flags:\s+(.*?)\s*$", re.M)


def make_table(path):
    """The statements that make the table, and the number of its rows."""
    with open(path, encoding="utf-8") as file:
        columns = [line.rstrip("\n").split("\t") for line in file]
    sql = "CREATE DATABASE IF NOT EXISTS item; USE item; SET sql_mode = ''; DROP TABLE IF EXISTS columns_table;\n"
    sql += "CREATE TABLE columns_table (id INT PRIMARY KEY, " + ", ".join(f"{c[0]} {c[1]}" for c in columns) + ");\n"
    rows = len(columns[0]) - 2
    for row in range(rows):
        values = ", ".join("NULL" if c[row + 2] == "\\N" else f"'{c[row + 2]}'" for c in columns)
        sql += f"INSERT INTO columns_table VALUES ({row + 1}, {values});\n"
    return sql + "SET sql_mode = DEFAULT;\n", rows


def main():
    """Asks MySQL and writes the file."""
    setup, conditions = "", {}
    if sys.argv[1] in ("--table", "--group"):
        setup, rows = make_table(sys.argv[2])
        ranges = [(1, rows), (1, 3), (1, 0)] if sys.argv[1] == "--group" else [(row, row) for row in range(1, rows + 1)]
        conditions = {f"{a}-{b}" if sys.argv[1] == "--group" else str(a): f"id + 0 BETWEEN {a} AND {b}" for a, b in ranges}
        del sys.argv[1:3]
    with open(sys.argv[1], encoding="utf-8") as file:
        cases = [line for line in file.read().splitlines() if line]
    queries = [f"SELECT {e} AS v" for e in cases]
    if conditions:
        queries = [f"{q} FROM columns_table WHERE {condition}" for q in queries for condition in conditions.values()]
        cases = [f"{e} @{label}" for e in cases for label in conditions]
    sql = "SET NAMES utf8mb4, time_zone = '+00:00', timestamp = 1600000000;\n" + setup
    sql += "".join(f"SELECT '#' AS m;\n{q};\nSHOW WARNINGS;\n" for q in queries)
    answer = subprocess.run(
        [*sys.argv[3:], "--force", "--column-type-info", "-t"], input=sql.encode(), stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, check=False
    ).stdout.decode(errors="replace")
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

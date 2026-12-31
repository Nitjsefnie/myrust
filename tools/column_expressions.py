#!/usr/bin/env python3
"""Prints the expressions of crates/item/tests/columns.tsv: every column of columns_table.tsv compared with constants and with other columns.

Usage: column_expressions.py COLUMNS_TABLE > EXPRESSIONS, then expression_cases.py with --table.
"""
import sys

CONSTANTS = ("5", "'5'", "5.5", "5e0", "'abc'", "NULL", "18446744073709551615", "'2020-01-01'", "DATE'2020-01-01'",
             "TIME'10:11:12.5'", "TIMESTAMP'2020-01-01 00:00:00'", "20200101", "0x35", "'bb'")
WITH_CONSTANT = ("{0} = {1}", "{0} <=> {1}", "{1} < {0}", "{0} BETWEEN {1} AND {1}", "{0} BETWEEN {1} AND 7", "{0} IN ({1}, 5)",
                 "{0} IN ({1}, '5', 7)", "CASE {0} WHEN {1} THEN 'x' ELSE {0} END")
TEMPORAL = ("da", "dn", "tm", "dt", "ts")
ALONE = ("{0}", "{0} IS NULL", "NOT {0}", "{0} + 1", "{0} LIKE '%5%'", "COALESCE({0}, 'none')", "IF({0}, 1, 2)", "IFNULL({0}, 1.25)")


def main():
    """Prints them."""
    with open(sys.argv[1], encoding="utf-8") as file:
        columns = [line.split("\t")[0] for line in file]
    for column in columns:
        print(*(f.format(column) for f in ALONE), sep="\n")
        for constant in CONSTANTS:
            print(*(f.format(column, constant) for f in WITH_CONSTANT), sep="\n")
        for other in columns:
            print(f"COALESCE({column}, {other})")
            # Between a date or time and something else MySQL puts a cast (inject_cast_nodes), which crate item does not yet.
            if (column in TEMPORAL) == (other in TEMPORAL):
                print(f"{column} = {other}")


if __name__ == "__main__":
    main()

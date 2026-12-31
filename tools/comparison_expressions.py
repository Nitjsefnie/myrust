#!/usr/bin/env python3
"""Prints the expressions of crates/item/tests/comparison.tsv: comparisons, conditions and choices for operands of every type.

Usage: comparison_expressions.py > EXPRESSIONS, then expression_cases.py.
"""
VALUES = (
    "0", "1", "-1", "18446744073709551615", "1.5", "1e0", "''", "'1'", "'a'", "'A '", "'2020-01-01'", "NULL", "TRUE", "0x41",
    "DATE'2020-01-01'", "TIME'10:11:12.5'", "TIMESTAMP'2020-01-01 00:00:00'",
)
BINARY = ("=", "<=>", "<>", "<", ">=", "AND", "OR", "XOR", "LIKE", "NOT LIKE")
CALLS = ("NULLIF({0}, {1})", "IFNULL({0}, {1})", "IF({0}, {1}, 2)", "STRCMP({0}, {1})", "CASE {0} WHEN {1} THEN 'x' ELSE {0} END",
         "{0} IN ({1}, 3)", "{0} NOT IN ({1}, NULL)", "{0} BETWEEN {1} AND 2")
OTHERS = (
    "1 IS TRUE", "NULL IS NOT TRUE", "0 IS NOT FALSE", "NOT (1 IS TRUE)", "(NULL IS FALSE) IS FALSE", "NULL IS NULL", "1 IS NOT NULL",
    "NOT NULL", "NOT 0", "NOT 'a'", "NOT (1 = 2)", "NOT (1 AND 0)", "NOT (1 IS NULL)", "ISNULL(NULL)", "ISNULL(1)", "ANY_VALUE('x')",
    "INTERVAL(5, 1, 5, 9)", "INTERVAL(NULL, 1)", "INTERVAL(1.5, 1, NULL, '2')", "INTERVAL(7, 1, 2, 3, 4, 5, 6, 7, 8, 9)",
    "INTERVAL('5', 9, 2, 3)", "(1, 2) = (1, 2)", "(1, NULL) = (1, 2)", "(1, NULL) = (2, 2)", "(1, NULL) <=> (1, NULL)", "(1, 2) < (1, 3)",
    "(1, NULL) < (1, 3)", "(1, 2) = (1, 2, 3)", "(1, 2) IN ((3, 4), (1, 2))", "(1, NULL) IN ((3, 4), (1, 2))", "(1, 2) IN ((1, 2), 3)",
    "'a%b' LIKE 'a|%b' ESCAPE '|'", "'a%b' LIKE 'a\\%b'", "'ab' LIKE 'a_' ESCAPE ''", "'ab' LIKE 'ab' ESCAPE 'xy'", "'ab' LIKE NULL",
    "'\u00e9' LIKE 'E'", "COALESCE(NULL, 1, 2.5)", "COALESCE(NULL, NULL)", "COALESCE('a', 1)", "COALESCE(DATE'2020-01-01', '1')",
    "CASE WHEN NULL THEN 1 WHEN 1 THEN 2.50 END", "CASE WHEN 0 THEN 1 END", "CASE 1 WHEN 1.0 THEN 'a' WHEN '1' THEN 'b' END",
    "CASE NULL WHEN NULL THEN 1 ELSE 2 END", "2 BETWEEN 1 AND NULL", "2 BETWEEN 3 AND NULL", "2 BETWEEN NULL AND 1", "2 NOT BETWEEN 3 AND NULL",
    "'b' BETWEEN 'a' AND 'c'", "1 BETWEEN 1 AND 1", "'a' BETWEEN 'A' AND 'A'", "18446744073709551615 BETWEEN -1 AND 1",
    "DATE'2020-01-01' BETWEEN '2019-01-01' AND '2021-01-01'", "1 IN (1, 'a')", "'a' IN ('b', 'A')", "0.1 = 1e-1", "STRCMP('a', 'b', 'c')",
    "1 = 1 = 1", "1 < 2 < 1", "DATE'2020-13-01'", "TIME'25:00'", "TIMESTAMP'2020-01-01'",
)


def main():
    """Prints them."""
    for a in VALUES:
        for b in VALUES:
            print(*(f"{a} {op} {b}" for op in BINARY), *(call.format(a, b) for call in CALLS), sep="\n")
    print(*OTHERS, sep="\n")


if __name__ == "__main__":
    main()

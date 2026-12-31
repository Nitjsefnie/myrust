#!/usr/bin/env python3
"""Prints the expressions of a file of crates/item/tests: the functions of one group with arguments of every type.

Usage: function_expressions.py GROUP > EXPRESSIONS, then expression_cases.py EXPRESSIONS crates/item/tests/GROUP.tsv ...
"""
import sys

NUMBERS = (
    "0", "1", "-1", "7", "9223372036854775807", "-9223372036854775808", "9223372036854775808", "18446744073709551615", "1.5", "-2.5",
    "0.000000000000000000000000000001", "99999999999999999999999999999999999999999999999999999999999999999", "2.5e0", "-1e308", "NULL",
)
OTHERS = (
    "'12abc'", "'3.25'", "''", "TRUE", "0x41", "b'101'", "x'ff00ff00ff00ff00ff'", "_binary'ab'", "DATE'2020-01-01'", "TIME'-10:11:12.5'",
    "TIMESTAMP'2020-01-01 23:59:59.999999'",
)
VALUES = NUMBERS + OTHERS


OPERANDS = (
    "0", "1", "-1", "18446744073709551615", "1.5", "1e0", "''", "'1'", "'a'", "'A '", "'2020-01-01'", "NULL", "TRUE", "0x41",
    "DATE'2020-01-01'", "TIME'10:11:12.5'", "TIMESTAMP'2020-01-01 00:00:00'",
)
BINARY = ("=", "<=>", "<>", "<", ">=", "AND", "OR", "XOR", "LIKE", "NOT LIKE")
CALLS = ("NULLIF({0}, {1})", "IFNULL({0}, {1})", "IF({0}, {1}, 2)", "STRCMP({0}, {1})", "CASE {0} WHEN {1} THEN 'x' ELSE {0} END",
         "{0} IN ({1}, 3)", "{0} NOT IN ({1}, NULL)", "{0} BETWEEN {1} AND 2")
CONDITIONS = (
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


def each(patterns, *values):
    """Every pattern with every combination of values."""
    out = [[]]
    for some in values:
        out = [prefix + [value] for prefix in out for value in some]
    return [pattern.format(*args) for args in out for pattern in patterns]


def numeric():
    """`item_func.cc`: arithmetic, mathematics, bits, casts to numbers, LEAST and GREATEST."""
    one = "-{0}|ABS({0})|LN({0})|LOG({0})|LOG2({0})|LOG10({0})|EXP({0})|SQRT({0})|ACOS({0})|ASIN({0})|ATAN({0})|COS({0})|SIN({0})|TAN({0})"
    one += "|COT({0})|CEILING({0})|FLOOR({0})|ROUND({0})|SIGN({0})|DEGREES({0})|RADIANS({0})|~{0}|BIT_COUNT({0})|RAND({0})"
    one += "|CAST({0} AS SIGNED)|CAST({0} AS UNSIGNED)|CAST({0} AS DECIMAL(10,2))|CAST({0} AS DECIMAL)|CAST({0} AS DECIMAL(65,30))"
    one += "|CAST({0} AS FLOAT)|CAST({0} AS DOUBLE)|CAST({0} AS FLOAT) + 0|CAST({0} AS DOUBLE) | 0"
    two = "{0} / {1}|{0} % {1}|{0} DIV {1}|LOG({0}, {1})|POW({0}, {1})|ATAN({0}, {1})"
    bits = "{0} | {1}|{0} & {1}|{0} ^ {1}"
    small = ("0", "1", "-1", "7", "18446744073709551615", "1.5", "-2.5", "2.5e0", "NULL", "'3.25'", "0x41", "TRUE", "TIME'10:11:12.5'")
    choice = "LEAST({0}, {1})|GREATEST({0}, {1})"
    out = each(one.split("|")[:-1] + ["CAST({0} AS DOUBLE) | 0"], VALUES)
    out += each(two.split("|"), small + ("9223372036854775807", "-9223372036854775808", "0.0001"), small)
    out += each(bits.replace(" | {1}", " \x01 {1}").split("|"), VALUES[4:], ("5", "-1", "NULL", "'3'", "0x0f", "_binary'xy'", "x'000102030405060708'"))
    out += each(("{0} << {1}", "{0} >> {1}"), ("1", "-1", "'7'", "_binary'ab'", "x'8001ff'", "NULL"), ("0", "1", "8", "13", "64", "-1", "NULL", "'2'"))
    out += each(("ROUND({0}, {1})", "TRUNCATE({0}, {1})"), VALUES, ("0", "1", "-1", "2", "-19", "-20", "30", "40", "NULL", "18446744073709551615"))
    values = [v for v in VALUES[1:] if len(v) < 40]
    out += each(choice.split("|"), values, ("5", "NULL", "'2'", "1.25", "1e1", "DATE'2020-01-02'", "'2020-01-01 10:00:00.5'", "TIME'11:00:00'"))
    out += [
        "LEAST(3, 2, 5, 1)", "GREATEST('a', 'B', 'c')", "GREATEST(DATE'2020-01-01', TIMESTAMP'2020-01-01 00:00:01.5')", "(5 | 2) + 1", "PI()",
        "-(-5)", "-(1 + 9223372036854775807)", "1 / 3 * 3", "5 / 0.3", "1 / 0", "-9223372036854775809",
        "GREATEST(DATE'2020-01-01', '2020-01-02') + 0", "LEAST(TIME'10:00:00', '09:00:00.25')", "GREATEST(DATE'2020-01-01', 'x')",
        "ROUND(1234.5678, 2) + 1",
        "ROUND(-9223372036854775808, -2)", "ROUND(9223372036854775807, -3)", "ROUND(150, -2)", "ROUND(149, -2)", "ROUND(-150, -2)",
        "TRUNCATE(1e300, 5)",
        "(-9223372036854775808) DIV -1", "18446744073709551615 DIV -1", "-5 % 3", "5 % -3", "-1 % 0.9", "5.5 DIV 0.0", "RAND(3) + RAND(3)",
    ]
    out += each(("{0} + {1}", "{0} - {1}", "{0} * {1}"), NUMBERS[3:] + OTHERS[:6], NUMBERS[3:] + OTHERS[:6])
    return [e.replace("\x01", "|") for e in out]


def comparison():
    """`item_cmpfunc.cc`: comparisons, conditions and choices."""
    return each([f"{{0}} {op} {{1}}" for op in BINARY] + list(CALLS), OPERANDS, OPERANDS) + list(CONDITIONS)


def aggregates():
    """`item_sum.cc`, for the columns of sum_table.tsv."""
    columns = "iucfrgslbwdmtyezk"
    plain = "COUNT({0})|SUM({0})|AVG({0})|MIN({0})|MAX({0})|COUNT(DISTINCT {0})|SUM(DISTINCT {0})|AVG(DISTINCT {0})|BIT_AND({0})|BIT_OR({0})|BIT_XOR({0})"
    plain += "|STD({0})|VARIANCE({0})|VAR_SAMP({0})|STDDEV_SAMP({0})|GROUP_CONCAT({0})|GROUP_CONCAT(DISTINCT {0})|GROUP_CONCAT({0} ORDER BY {0})"
    plain += "|GROUP_CONCAT(i ORDER BY {0} DESC)|GROUP_CONCAT(DISTINCT {0} ORDER BY {0} DESC SEPARATOR '-')"
    used = "MIN({0}) + 1|MAX({0}) = 'abc'|CAST(MIN({0}) AS SIGNED)|CAST(SUM({0}) AS SIGNED)|CAST(AVG({0}) AS SIGNED)|AVG({0}) + 0e0|COALESCE(SUM({0}), 'none')"
    used += "|COALESCE(MAX({0}), 'none')|SUM({0} + 1)|-SUM({0})|LEAST(MAX({0}), 5)|IFNULL(VARIANCE({0}), 7)|CAST(BIT_OR({0}) AS DECIMAL(30,2))"
    return each(plain.split("|") + used.split("|"), columns) + [
        "COUNT(*)", "COUNT(1)", "COUNT(NULL)", "COUNT(DISTINCT i, u)", "COUNT(DISTINCT s, l)", "COUNT(DISTINCT 1)",
        "COUNT(DISTINCT 1, NULL)", "SUM(1)", "SUM(NULL)",
        "SUM('2x')", "SUM(1.5e0)", "AVG(2)", "AVG(1.23456)", "SUM(DISTINCT 2.5)", "MIN('a')", "MAX(NULL)", "SUM(i) / COUNT(*)",
        "SUM(i) DIV 2", "SUM(i) > 5 AND COUNT(*) > 1",
        "GROUP_CONCAT(i, ':', s ORDER BY i, s DESC)", "GROUP_CONCAT(s, l)", "GROUP_CONCAT(DISTINCT i, u ORDER BY 2, 1)", "GROUP_CONCAT(i ORDER BY 3)",
        "GROUP_CONCAT('x' ORDER BY i)", "GROUP_CONCAT(NULL)", "GROUP_CONCAT(i SEPARATOR '')",
        "GROUP_CONCAT(REPEAT_ ORDER BY i)".replace("REPEAT_", "s"), "SUM(1e308)",
        "SUM(i = 3)", "MAX(i) IS NULL", "CASE WHEN COUNT(i) THEN MIN(s) ELSE MAX(l) END", "BIT_XOR(1.5)", "BIT_AND('7')", "STD(1e200 * i)",
        "SUM(18446744073709551615)",
        "MIN(DATE'2020-01-01')", "MIN(DISTINCT s)", "MAX(DISTINCT i)", "AVG(DISTINCT i + u)", "MIN(i) + MAX(i)", "SUM(CASE WHEN i > 1 THEN 1 END)",
    ]


GROUPS = {"aggregates": aggregates, "comparison": comparison, "numeric": numeric}


def main():
    """Prints the group, each expression once."""
    print(*dict.fromkeys(GROUPS[sys.argv[1]]()), sep="\n")


if __name__ == "__main__":
    main()

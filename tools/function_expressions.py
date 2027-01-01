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


TEXTS = ("'abcabc'", "'Abc'", "''", "NULL", "'\u00e4\u00f6\u00fc \u20ac'", "_latin1'abC'", "_binary'abc'", "' a b '", "12.50", "-3", "1e5",
         "DATE'2020-01-01'", "TIME'10:11:12.5'", "0x4142", "'\U0001f600x'", "TRUE")


def lengths():
    """`item_func.cc`: what is counted or found in a string."""
    one = "LENGTH({0})|BIT_LENGTH({0})|CHAR_LENGTH({0})|ASCII({0})|ORD({0})|COERCIBILITY({0})|LENGTH({0}) + 1"
    parts = ("'b'", "''", "NULL", "'C'", "_binary'c'", "'\u20ac'", "1")
    out = each(one.split("|"), TEXTS)
    out += each(("LOCATE({1}, {0})", "INSTR({0}, {1})", "LOCATE({1}, {0}, 3)", "POSITION({1} IN {0})", "FIND_IN_SET({1}, {0})", "FIELD({1}, 'x', {0}, 'b')"),
                TEXTS, parts)
    out += each(("LOCATE('b', 'abcabc', {0})", "LOCATE('', 'abc', {0})"), ("0", "1", "3", "-1", "4", "5", "NULL", "'2'", "1.6", "18446744073709551615"))
    out += each(
        ("FIND_IN_SET({0}, 'a,b,,c')", "FIND_IN_SET({0}, 'a,B,c,')", "FIELD({0}, 'c', 'B', '', 1)"), ("'a'", "'b'", "'c'", "''", "NULL", "'a,b'", "1", "'x'"))
    return out + ["FIELD(1, 2, 1)", "FIELD(1.5, 1, 1.50)", "FIELD(2, '1', 2e0)", "FIELD(NULL, NULL, 1)", "FIELD(3, NULL, 3)", "FIND_IN_SET('b', '')"]


COUNTS = ("0", "1", "2", "-1", "5", "NULL", "'2'", "1.5", "18446744073709551615", "4294967297")
SHORT = ("'abc'", "'\u00e4\u20ac'", "''", "NULL", "_latin1'aB'", "_binary'xy'", "12.5", "DATE'2020-01-01'", "0x4100", "'a,b,c'")


def strings():
    """`item_strfunc.cc`"""
    one = "REVERSE({0})|LOWER({0})|UPPER({0})|TRIM({0})|LTRIM({0})|RTRIM({0})|SOUNDEX({0})|HEX({0})|HEX(UNHEX({0}))|TO_BASE64({0})|FROM_BASE64({0})|QUOTE({0})"
    one += "|CRC32({0})|HEX(COMPRESS({0}))|UNCOMPRESSED_LENGTH({0})|UNCOMPRESS({0})|UNCOMPRESS(COMPRESS({0}))|CHARSET({0})|COLLATION({0})|BIN({0})|OCT({0})"
    one += "|SHA2({0}, 256)|SHA2({0}, 224)|SHA2({0}, 384)|SHA2({0}, 0)|SHA2({0}, 1)|SHA2({0}, NULL)|HEX(WEIGHT_STRING({0}))|IS_UUID({0})|ETAG({0})"
    one += "|ETAG({0}, 'x')"
    one += "|HEX(AES_ENCRYPT({0}, 'key'))|AES_DECRYPT(AES_ENCRYPT({0}, 'key'), 'key')|AES_DECRYPT({0}, 'key')|HEX(CHAR({0}))|HEX(CHAR({0} USING utf8mb4))"
    one += "|HEX(CHAR({0}, 65))"
    one += "|CONVERT({0} USING latin1)|CONVERT({0} USING utf8mb4)|CONVERT({0} USING binary)|CONVERT({0} USING ascii)|CAST({0} AS CHAR)|CAST({0} AS CHAR(2))"
    one += "|CAST({0} AS BINARY)|CAST({0} AS BINARY(2))|CAST({0} AS BINARY(7))|CAST({0} AS CHAR(3) CHARACTER SET latin1)|{0} COLLATE utf8mb4_bin"
    one += "|{0} COLLATE latin1_bin"
    one += "|CONCAT({0})|CONCAT({0}, 'x')|CONCAT_WS(',', {0}, 'x')|CONCAT_WS({0}, 'a', 'b', NULL)|TRIM(LEADING 'a' FROM {0})|TRIM(TRAILING 'c' FROM {0})"
    one += "|CONCAT({0}, 1.5)"
    one += "|TRIM(BOTH 'ab' FROM {0})|TRIM({0} FROM 'abc')|LOWER({0}) + 1|CONCAT({0}) + 0|ELT({0}, 'a', 'b')|MAKE_SET({0}, 'a', 'b', NULL, 'c')"
    one += "|HEX(WEIGHT_STRING({0} AS CHAR(3)))"
    one += "|FORMAT({0}, 2)|FORMAT({0}, 0)|FORMAT({0}, 2, 'de_DE')|UUID_TO_BIN({0})|BIN_TO_UUID({0})|HEX(WEIGHT_STRING({0} AS BINARY(3)))"
    one += "|HEX(CONCAT({0}, 0x41))"
    out = each(one.split("|"), TEXTS + ("0", "1", "65", "255", "-5", "'4142'", "'1234567.891'", "1234567.891", "'YWJj'", "12345678901234567890"))
    many = "LEFT({0}, {1})|RIGHT({0}, {1})|SUBSTRING({0}, {1})|SUBSTRING({0}, {1}, 1)|SUBSTRING({0}, 2, {1})|REPEAT({0}, {1})|LPAD({0}, {1}, '-+')"
    many += "|RPAD({0}, {1}, '-+')"
    many += "|INSERT({0}, {1}, 1, 'XY')|INSERT({0}, 1, {1}, 'XY')|SUBSTRING_INDEX({0}, ',', {1})|ELT({1}, {0}, 'b')|LPAD({0}, {1}, '')|RPAD('ab', {1}, {0})"
    out += each(many.split("|"), SHORT, COUNTS)
    out += each(("SPACE({0})", "HEX(SPACE({0}))"), COUNTS[:7])
    out += each(
        ("SUBSTRING('abcdef', {0}, {1})", "SUBSTRING_INDEX('a.b.c.d', '.', {0})", "SUBSTRING_INDEX(_latin1'aaaa', 'aa', {0})",
         "SUBSTRING_INDEX(_latin1'a.b.c', '.', {0})"),
        COUNTS + ("-2", "-3", "3"), ("1", "3", "-1", "NULL"))
    out += each(
        ("REPLACE({0}, {1}, 'zz')", "REPLACE({0}, 'b', {1})", "CONCAT({0}, {1})", "INSERT({0}, 2, 1, {1})", "SUBSTRING_INDEX({0}, {1}, 1)",
         "TRIM({1} FROM {0})"),
        SHORT, SHORT)
    out += each(("CONV({0}, {1}, {2})",), ("'ff'", "'-17'", "255", "'zz9'", "18446744073709551615", "'99999999999999999999999'", "0x41", "''", "NULL"),
                ("10", "16", "-10", "2", "37"), ("10", "16", "-10", "2", "1"))
    out += each(("EXPORT_SET({0}, 'Y', 'N', {1}, {2})",), ("5", "-1", "NULL", "0"), ("','", "''", "NULL"), ("4", "0", "-1", "65", "NULL"))
    numbers = ("0", "1234.5", "-1234567.891", "'1234567.8915'", "1e20", "NULL", "-0.5", "999", "1000", "'abc'", "1e300", "99999999999999999999999999.99")
    out += each(("FORMAT({0}, {1})", "FORMAT({0}, {1}, 'de_CH')", "FORMAT({0}, {1}, 'hi_IN')", "FORMAT({0}, {1}, 'sr_RS')", "FORMAT({0}, {1}, 'nowhere')"),
                numbers, ("0", "3", "-1", "40", "NULL"))
    uuid = "'6ccd780c-baba-1026-9564-5b8c656024db'"
    out += [e.replace("?", uuid) for e in (
        "HEX(UUID_TO_BIN(?))", "HEX(UUID_TO_BIN(?, 1))", "BIN_TO_UUID(UUID_TO_BIN(?))", "BIN_TO_UUID(UUID_TO_BIN(?, 1), 1)",
        "BIN_TO_UUID(UUID_TO_BIN(?), TRUE)", "IS_UUID(?)")]
    out += [
        "IS_UUID('{6ccd780c-baba-1026-9564-5b8c656024db}')", "IS_UUID('6CCD780CBABA102695645B8C656024DB')", "LENGTH(UUID())", "LENGTH(RANDOM_BYTES(5))",
        "RANDOM_BYTES(0)",
        "RANDOM_BYTES(2000)", "RANDOM_BYTES(NULL)", "EXPORT_SET(5, 'Y', 'N')", "EXPORT_SET(5, 'ja', '', '-')", "CONCAT_WS(',', 'a', NULL, '', 'b')",
        "CONCAT_WS(NULL, 'a', 'b')",
        "'a' COLLATE nowhere", "1 COLLATE utf8mb4_bin", "_latin1'a' = 'A' COLLATE utf8mb4_bin", "'a' COLLATE utf8mb4_bin = 'A' COLLATE utf8mb4_general_ci",
        "HEX(CONVERT(x'ff41' USING utf8mb4))", "HEX(CAST(x'ff41' AS CHAR))", "HEX(CHAR(0xff USING utf8mb4))", "CHAR(256, NULL, 65 USING latin1)",
        "DATABASE()", "USER()", "CURRENT_USER()",
        "CURRENT_ROLE()", "LOAD_FILE('/etc/nothing')", "UNHEX('4x')", "UNHEX('414')", "UNHEX(414)", "REPEAT('abc', 100000000)", "SPACE(100000000)",
        "LPAD('a', 100000000, 'b')", "MAKE_SET(5, 'a', 'b', 'c')",
        "MAKE_SET(-1, 'a')", "MAKE_SET(NULL, 'a')", "ELT(0, 'a')", "ELT(3, 'a', 'b')", "ELT(2, 'a', 5)", "ELT(1, 1.5, 2)", "ELT(2, 1, 2) + 1",
        "SOUNDEX('Hello World')", "SOUNDEX('123')", "SOUNDEX('\u00e4\u00f6b')",
        "QUOTE('a\\'b\\\\c')", "QUOTE(x'00411a27')", "REPLACE(TO_BASE64(REPEAT('abc', 40)), '\\n', '|')", "FROM_BASE64('YW Jj\\n')", "FROM_BASE64('YWJ=')",
        "FROM_BASE64('YQ==')", "FROM_BASE64('YQ=')", "FROM_BASE64('YWJj!')",
        "TRIM('  a ')", "TRIM(BOTH FROM ' a ')", "TRIM(LEADING FROM ' a ')", "TRIM('\u20ac' FROM '\u20aca\u20ac')", "TRIM(TRAILING 'bc' FROM 'abcbc')",
        "INSERT('Quadratic', 3, 100, 'What')", "INSERT('abc', 0, 1, 'x')",
        "HEX(AES_ENCRYPT('a', 'k', 'iv'))", "HEX(AES_ENCRYPT('text', 'a very long key of more than 16 bytes'))", "HEX(AES_ENCRYPT('a', 'b', '', 'hkdf'))",
        "HEX(AES_ENCRYPT('a', 'b', '', 'hkdf', 'salt', 'info'))",
        "HEX(AES_ENCRYPT('a', 'b', '', 'pbkdf2_hmac', 'salt', '2000'))", "HEX(AES_ENCRYPT('a', 'b', '', 'pbkdf2_hmac', 'salt', '20'))",
        "HEX(AES_ENCRYPT('a', 'b', '', 'md5'))", "HEX(AES_ENCRYPT('a', 'b', '', NULL))",
        "UNCOMPRESS('abcdefgh')", "UNCOMPRESS('abc')", "UNCOMPRESSED_LENGTH(COMPRESS(REPEAT('a', 300)))", "CAST('abc' AS CHAR(0))", "CAST(1.5e0 AS CHAR)",
        "CAST(-5 AS CHAR(1))", "SHA2('abc', 512)", "VERSION()", "ICU_VERSION()",
        "LOWER('\u00c4\u0130')", "UPPER('\u00e4\u00df\u0131')", "UPPER(_latin1 x'e4')", "CHARSET(USER())", "COLLATION(1)", "CHARSET(DATE'2020-01-01')",
        "COERCIBILITY(CONCAT(1, 2))", "COERCIBILITY(CONVERT('a' USING latin1))",
        "COERCIBILITY('a' COLLATE utf8mb4_bin)", "COERCIBILITY(USER())", "COERCIBILITY(HEX(1))", "CONCAT(_latin1'a', 'b' COLLATE utf8mb4_bin)",
        "CONCAT(_binary'a', 'b')", "INSERT(NULL, 1, 1, 'a')", "FORMAT(1234.5, 2, NULL)",
    ]
    return out


MOMENTS = ("'2024-02-29'", "'2023-12-31 23:59:59.999999'", "DATE'2020-01-01'", "TIME'10:11:12.5'", "TIME'-838:59:59'", "TIMESTAMP'2021-06-15 12:30:45'",
           "20200131",
           "20200131101112.5", "101112", "'10:11:12.123456'", "'-1:2:3'", "'2020-00-00'", "'0000-00-00'", "'2020-02-30'", "'abc'", "''", "NULL", "0",
           "'9999-12-31'",
           "'2020-1-2'", "'2020-01-01T10:11:12+02:00'", "1e7", "'1 10:11:12'", "12.5", "'20:59x'")
UNITS = ("YEAR", "QUARTER", "MONTH", "WEEK", "DAY", "HOUR", "MINUTE", "SECOND", "MICROSECOND", "YEAR_MONTH", "DAY_HOUR", "DAY_MINUTE", "DAY_SECOND",
         "HOUR_MINUTE",
         "HOUR_SECOND", "MINUTE_SECOND", "DAY_MICROSECOND", "HOUR_MICROSECOND", "MINUTE_MICROSECOND", "SECOND_MICROSECOND")


def times():
    """`item_timefunc.cc`"""
    one = "TO_DAYS({0})|TO_SECONDS({0})|DAYOFYEAR({0})|DAYOFMONTH({0})|DAYOFWEEK({0})|WEEKDAY({0})|MONTH({0})|QUARTER({0})|HOUR({0})|MINUTE({0})|SECOND({0})"
    one += "|MICROSECOND({0})"
    one += "|TIME_TO_SEC({0})|YEAR({0})|WEEK({0})|WEEK({0}, 3)|YEARWEEK({0})|YEARWEEK({0}, 1)|WEEKOFYEAR({0})|MONTHNAME({0})|DAYNAME({0})|LAST_DAY({0})"
    one += "|UNIX_TIMESTAMP({0})"
    one += "|CAST({0} AS DATE)|CAST({0} AS TIME)|CAST({0} AS TIME(3))|CAST({0} AS DATETIME)|CAST({0} AS DATETIME(2))|CAST({0} AS YEAR)|DATE({0})|TIME({0})"
    one += "|TIMESTAMP({0})|FROM_DAYS({0})"
    one += "|SEC_TO_TIME({0})|FROM_UNIXTIME({0})|DATE_FORMAT({0}, '%Y-%m-%d %H:%i:%s.%f')|TIME_FORMAT({0}, '%H %k %h %I %l %i %s %p %r %T')"
    one += "|TIMEDIFF({0}, '10:00:00')"
    one += "|TIMEDIFF({0}, '2020-01-01 10:00:00')|ADDTIME({0}, '1:00:00.5')|SUBTIME({0}, '1:00:00')|TIMESTAMP({0}, '1:00:00')"
    one += "|CONVERT_TZ({0}, '+00:00', '+02:30')|DATEDIFF({0}, '2020-01-01')"
    one += "|CAST({0} AS DATE) + 0|CAST({0} AS DATETIME) + 0|CAST({0} AS TIME) + 0|DATE({0}) = '2020-01-01'|TIMESTAMPDIFF(MONTH, {0}, '2024-01-31')"
    one += "|CONCAT(TIMESTAMP({0}))|LAST_DAY({0}) + 1"
    one += "|DATE_FORMAT({0}, '%a %b %c %D %e %j %M %p %U %u %V %v %W %w %X %x %y %% %q')|TIME_FORMAT({0}, '%f %j')|CAST({0} AS TIME) = '10:11:12.5'"
    one += "|MAKETIME({0}, 1, 2)|MAKEDATE(2020, {0})"
    out = each(one.split("|"), MOMENTS)
    out += each([f"EXTRACT({unit} FROM {{0}})" for unit in UNITS], MOMENTS[:10] + MOMENTS[14:17] + MOMENTS[19:22])
    out += each([f"{{0}} + INTERVAL {{1}} {unit}" for unit in UNITS], MOMENTS[:4] + MOMENTS[5:10], ("1", "-1.5", "'1:2'", "'a'", "NULL", "99999999"))
    out += each([f"{{0}} - INTERVAL {{1}} {unit}" for unit in UNITS],
                ("'2020-03-31'", "TIMESTAMP'2020-01-01 00:00:00.25'", "TIME'01:00:00'", "'0001-01-01'"), ("1", "'1 2:3:4.5'", "'-3'"))
    out += each([f"TIMESTAMPDIFF({unit}, {{0}}, {{1}})" for unit in UNITS[:9]], ("'2020-01-31 10:00:00'", "'2024-02-29'", "DATE'2019-12-31'", "NULL"),
                ("'2020-02-29 09:59:59.5'", "'2019-03-01'", "TIME'10:00:00'"))
    texts = ("'2020-01-31 10:11:12'", "'31.01.20'", "'Jan 5 2020'", "'10:11:12 PM'", "'2020 5 Sunday'", "'2020 60'", "'abc'", "''", "'13:00:00 AM'",
             "'2020-02-30'", "'12.5'", "NULL", "'00:00:00'", "'5th May 2020 x'")
    formats = ("'%Y-%m-%d %H:%i:%s'", "'%d.%m.%y'", "'%b %e %Y'", "'%r'", "'%h:%i:%s %p'", "'%Y %U %W'", "'%Y %j'", "'%T'", "'%s.%f'", "'%D %M %Y'",
               "'%X %V %a'", "'%q'", "NULL", "''", "'%H:%i:%s'")
    out += each(("STR_TO_DATE({0}, {1})",), texts, formats)
    out += each(("PERIOD_ADD({0}, {1})", "PERIOD_DIFF({0}, {1})"), ("202001", "2001", "202013", "0", "NULL", "9912"), ("1", "-13", "201912", "NULL"))
    out += each(("MAKEDATE({0}, {1})",), ("2020", "20", "99", "-1", "9999", "10000", "NULL"), ("1", "366", "0", "367", "100000"))
    out += each(
        ("MAKETIME({0}, {1}, {2})",), ("10", "-1", "838", "839", "-900", "99999999999", "18446744073709551615"), ("0", "59", "60"), ("0", "59.9999999", "5.5",
                                                                                                                                     "60", "-1"))
    out += each(("SEC_TO_TIME({0})", "FROM_UNIXTIME({0})", "FROM_UNIXTIME({0}, '%Y %D %M')", "FROM_DAYS({0})"),
                ("3661.5", "-1", "3020399", "3020400", "1e10", "32536771199", "32536771200", "1600000000.123456789", "0.9999999", "'12.5'", "737791",
                 "366", "365", "3652424", "3652425", "4000000000000"))
    out += each(
        ("WEEK({0}, {1})", "YEARWEEK({0}, {1})"), ("'2020-01-01'", "'2023-01-01'", "'2021-12-31'", "'2024-12-30'"), ("0", "1", "2", "3", "4", "5", "6", "7",
                                                                                                                     "-1", "8", "NULL"))
    out += each(
        ("GET_FORMAT(DATE, {0})", "GET_FORMAT(TIME, {0})", "GET_FORMAT(DATETIME, {0})", "GET_FORMAT(TIMESTAMP, {0})"), ("'USA'", "'jis'", "'EUR'",
                                                                                                                        "'INTERNAL'", "'x'", "NULL"))
    out += each(
        ("CONVERT_TZ('2020-06-01 12:00:00', {0}, {1})",), ("'+00:00'", "'-05:00'", "'nowhere'", "NULL", "'+14:00'"), ("'+01:00'",
                                                                                                                      "'+15:00'"))
    out += ["NOW()", "NOW(3)", "NOW(6) + 0", "NOW(7)", "CURDATE()", "CURDATE() + 0", "CURTIME()", "CURTIME(2)", "UTC_DATE()", "UTC_TIME()", "UTC_TIME(3)",
            "UTC_TIMESTAMP()", "UTC_TIMESTAMP(6)",
            "UNIX_TIMESTAMP()", "UNIX_TIMESTAMP() + 0.5", "UNIX_TIMESTAMP('2020-01-01 00:00:00.123')", "UNIX_TIMESTAMP('1969-01-01')",
            "UNIX_TIMESTAMP('4000-01-01')", "NOW() = CURDATE()", "NOW() > '2000-01-01'",
            "CURDATE() - INTERVAL 1 DAY", "NOW() + INTERVAL 1 MICROSECOND", "ADDTIME('10:00:00', '839:00:00')", "ADDTIME('9999-12-31 23:00:00', '2:00:00')",
            "SUBTIME('0001-01-01', '2:00:00')",
            "ADDTIME(TIME'838:59:59', '1:00:00')", "TIMEDIFF('2020-01-01', '10:00:00')", "TIMEDIFF('2020-01-01 00:00:00', '2010-01-01 00:00:00')",
            "TIMEDIFF(TIME'10:00:00', TIME'11:00:00.5')",
            "CAST('2020-01-01 23:59:59.9999999' AS DATETIME)", "CAST('9999-12-31 23:59:59.9' AS DATETIME)", "CAST('23:59:59.9' AS TIME)",
            "CAST('70' AS YEAR)", "CAST(1900 AS YEAR)", "CAST('x' AS YEAR)",
            "TIMESTAMP'2020-01-01 10:00:00' AT TIME ZONE '+00:00'", "DATE_FORMAT('2020-01-01', '')", "DATE_FORMAT('2020-01-01', NULL)",
            "DATE_FORMAT('2020-01-01', 5)", "SYSDATE() > '2020-01-01'", "SYSDATE(9)",
            "'2020-01-01' + INTERVAL 5 DAY = '2020-01-06'", "DATE'2020-01-01' + INTERVAL 1 DAY IN ('2020-01-02', '2020-01-03')",
            "GREATEST(NOW(), '2030-01-01')", "COALESCE(NULL, NOW())", "IF(1, CURDATE(), NOW())",
            "NOW() BETWEEN '2020-01-01' AND '2021-01-01'", "HEX(WEIGHT_STRING(TIME'10:11:12'))", "HEX(WEIGHT_STRING(NOW()))", "CAST(NOW() AS CHAR(4))",
            "CAST(TIME'10:11:12.6' AS SIGNED)", "CAST(NOW(6) AS DECIMAL(20,3))"]
    return out


def addresses():
    """`item_inetfunc.cc`"""
    texts = ("1.2.3.4", "255.255.255.255", "256.1.1.1", "1.2", "1.2.3", "127", "1.2.3.4.5", "1.2.3.", ".1.2.3", "01.002.3.4", "0001.2.3.4", "1..2.3",
             "", "a.b.c.d", "::",
             "::1", "1::",
             "fe80::1:2:3:4", "2001:DB8::ff00:42:8329", "1:2:3:4:5:6:7:8", "1:2:3:4:5:6:7:8:9", "1:2:3:4:5:6:7::", "::ffff:1.2.3.4", "::1.2.3.4",
             "1:2:3:4:5:6:1.2.3.4",
             "1:2:3:4:5:6:7:1.2.3.4", "1:", ":1", "1:::2", "1::2::3", "12345::", "g::", "::1.2.3", " ::1", "1:2")
    binary = ("x'01020304'", "x'00000000000000000000000000000001'", "x'00000000000000000000000001020304'", "x'00000000000000000000ffff01020304'",
              "x'00010000000000000001000000000001'", "x'00010002000300040005000600070008'", "x'00000000000000000000000000000000'", "x'0102'",
              "x'00010000000300000005000600070008'", "x'20010db8000000000000ff0000428329'")
    out = each("INET_ATON({0})|INET6_ATON({0})|HEX(INET6_ATON({0}))|IS_IPV4({0})|IS_IPV6({0})|INET6_NTOA(INET6_ATON({0}))|INET6_NTOA({0})".split("|"),
               [f"'{t}'" for t in texts] + ["NULL", "5", "1.5"])
    out += each("INET6_NTOA({0})|IS_IPV4_COMPAT({0})|IS_IPV4_MAPPED({0})|IS_IPV4({0})".split("|"), binary + ("'::1'", "NULL", "1"))
    return out + each(("INET_NTOA({0})",), ("0", "1", "4294967295", "4294967296", "-1", "NULL", "'16909060'", "167773449.6", "'x'"))


def regexps():
    """`item_regexp_func.cc`"""
    texts = ("'abcABC'", "'a1b22 c333'", "'foo\\\\nbar'", "'\u00e4\u00d6\u20ac x'", "''", "NULL", "'aaaa'", "'2020-01-31'", "12.5", "'(a)[b]{c}'")
    patterns = ("a", "^a.*c$", "[a-c]+", "[^a-c]", "b|c", "(a)(b)", "a{2}", "a{2,3}?", "a*", "(?i)ABC", "\\\\d+", "\\\\D", "\\\\w+", "\\\\s", "\\\\bbar",
                "x?", "^", "$", ".", "[[:alpha:]]+",
                "[[:digit:]]{2,}", "[[:space:]]", "(\\\\d{4})-(\\\\d{2})", "(.)\\\\1", "(?=b)", "(?<=a)b", "(?<!a)b", "(?:ab)+", "a++b", "(a|ab)(c|bcd)*",
                "\\\\(a\\\\)", "[(]a[)]",
                "\\\\p{Lu}", "\\\\x{e4}", "\\\\u00e4", "[\\\\d-]+", "[a-z&&[^b]]+", "\\\\Qa.b\\\\E", "(?<n>a)\\\\k<n>", "(?s).+", "(?m)^bar$", "A", "\u00e4",
                "(a*)*", "(a+)+$")
    wrong = ("(", ")", "[", "a{", "a{3,2}", "*a", "\\\\", "[b-a]", "(?<=a*)b", "\\\\2", "(?z)", "a{x}", "[[:nothing:]]", "", "\\\\p{Nothing}",
             "x{99999999999}", "}", "]", "(?<1>a)", "a**")
    out = each(("{0} REGEXP {1}", "REGEXP_INSTR({0}, {1})", "REGEXP_SUBSTR({0}, {1})", "REGEXP_REPLACE({0}, {1}, '<$0>')"), texts, [f"'{p}'" for p in patterns])
    out += each(("'abc' REGEXP {0}", "REGEXP_SUBSTR('abc', {0})"), [f"'{p}'" for p in wrong] + ["NULL", "5", "_binary'a'"])
    out += each(("REGEXP_INSTR('abcabcabc', 'b.', {0}, {1})", "REGEXP_INSTR('abcabcabc', 'b.', {0}, {1}, 1)", "REGEXP_SUBSTR('abcabcabc', '.c', {0}, {1})",
                 "REGEXP_REPLACE('abcabcabc', 'c|b', 'X', {0}, {1})"), ("1", "3", "9", "10", "0", "-1", "NULL"), ("0", "1", "2", "4", "-1", "NULL"))
    out += each(
        ("REGEXP_REPLACE('John Smith', '(\\\\w+) (\\\\w+)', {0})",), ("'$2, $1'", "'$3'", "'\\\\\\\\$1'", "'$'", "'${{x}}'", "'$1$1'", "''", "NULL",
                                                                      "'\u20ac'"))
    out += each(
        ("REGEXP_LIKE('Abc\\\\nd', {0}, {1})",), ("'abc$'", "'ABC'", "'c.d'", "'^d'"), ("'c'", "'i'", "'m'", "'n'", "'u'", "'im'", "'x'", "''", "NULL",
                                                                                        "'cic'"))
    return out + ["REGEXP_INSTR('abc', 'b', 1, 1, 2)", "REGEXP_INSTR('abc', 'b', 1, 1, 0, 'i')", "'abc' COLLATE utf8mb4_bin REGEXP 'B'",
                  "_binary'abc' REGEXP _binary'B'", "'abc' NOT REGEXP 'b'",
                  "REGEXP_REPLACE(_latin1'abc', 'b', 'x')", "REGEXP_SUBSTR(_binary'abc', _binary'b')", "'a' RLIKE 'A'", "REGEXP_LIKE('a', 'b', 'c', 'd')",
                  "'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaab' REGEXP '^(a|aa)+$'"]


JSON_DOCUMENTS = (
    "'null'", "'true'", "'1'", "'-1.5'", "'1e400'", "'18446744073709551615'", "'\"a\"'", "'[1, \"2\", {\"a\": [3, 4]}]'", "'{\"a\": 1, \"b\": {\"c\": [5]}}'",
    "'{\"a\":'", "'abc'", "''", "NULL", "1", "x'41'", "_latin1'\"\xe4\"'", "CAST('{\"a\": [1, 2]}' AS JSON)", "CAST(1.5 AS JSON)",
    "JSON_ARRAY(DATE'2020-01-01')",
)
JSON_VALUES = (
    "1", "-1", "18446744073709551615", "1.50", "2.5e0", "'a'", "'[1]'", "NULL", "TRUE", "FALSE", "1 = 1", "x'4142'", "b'101'", "DATE'2020-01-01'",
    "TIME'-10:11:12.5'",
    "TIMESTAMP'2020-01-01 23:59:59.999999'", "CAST('[1, {\"a\": 2}]' AS JSON)", "CAST(2020 AS YEAR)", "_latin1'\xe4'", "_binary'ab'",
    "CAST('2020-01-01' AS DATETIME)",
)
JSON_PATHS = ("'$'", "'$.a'", "'$.b.c[0]'", "'$[1]'", "'$[last]'", "'$[*]'", "'$**.a'", "'$.x'", "'$.'", "NULL", "1", "'$[2].a[5]'")
JSON_SCALARS = (
    "'1'", "'-7.5'", "'1e30'", "'1e-3'", "'9223372036854775808'", "'true'", "'null'", "'\"12\"'", "'\"1.5x\"'", "'\"\"'", "'\"2020-01-01\"'",
    "'\"2020-01-01 10:11:12.5\"'",
    "'\"10:11:12\"'", "'\"2020-02-30\"'", "'[1]'", "'{}'", "'\"abc\"'", "'\"-1\"'", "'\"99999999999999999999\"'",
)
JSON_OTHERS = (
    "JSON_ARRAY()", "JSON_OBJECT()", "JSON_OBJECT('a', 1, 'b', NULL, 'a', 2)", "JSON_OBJECT(NULL, 1)", "JSON_OBJECT('a')", "JSON_OBJECT(1, 2, x'41', 3)",
    "JSON_OBJECT(1, 2)",
    "JSON_CONTAINS('[1, 2, [3]]', '[3]')", "JSON_CONTAINS('{\"a\": 1, \"b\": 2}', '1', '$.a')", "JSON_CONTAINS('{\"a\": 1}', '1', '$.x')",
    "JSON_CONTAINS('1', '1', '$**.a')",
    "JSON_CONTAINS('[1]', NULL)", "JSON_CONTAINS('[1]', 1)", "JSON_CONTAINS('{\"a\": {\"b\": [1, 2]}}', '{\"a\": {\"b\": 2}}')", "JSON_CONTAINS('[1.0]', '1')",
    "JSON_CONTAINS_PATH('{\"a\": 1}', 'one', '$.a', '$.b')", "JSON_CONTAINS_PATH('{\"a\": 1}', 'ALL', '$.a', '$.b')", "JSON_CONTAINS_PATH('{}', 'two', '$.a')",
    "JSON_CONTAINS_PATH('{\"a\": 1}', NULL, '$.a')", "JSON_CONTAINS_PATH('{\"a\": 1}', 'all', '$.b', NULL)",
    "JSON_CONTAINS_PATH('{\"a\": 1}', 'one', '$.a', NULL)",
    "JSON_SEARCH('{\"a\": \"abc\", \"b\": [\"xbc\", {\"c\": \"abc\"}]}', 'all', '%bc')", "JSON_SEARCH('[\"abc\", \"abd\"]', 'one', 'ab_')",
    "JSON_SEARCH('[\"a%\", \"ab\"]', 'all', 'a|%', '|')",
    "JSON_SEARCH('{\"a b\": \"x\", \"c\": \"x\"}', 'all', 'x', NULL, '$.*')",
    "JSON_SEARCH('{\"a\": [\"x\"], \"c\": \"x\"}', 'one', 'x', NULL, '$.c', '$.a')", "JSON_SEARCH('[\"x\"]', 'all', NULL)",
    "JSON_SEARCH('[\"x\", [\"x\"]]', 'all', 'x', '', '$**[0]')", "JSON_SEARCH('[\"x\"]', 'all', 'x', 'ab')", "JSON_SEARCH('[\"X\"]', 'all', 'x')",
    "JSON_SEARCH('[1]', 'all', '1')", "JSON_SEARCH(NULL, 'all', 'x')",
    "JSON_REMOVE('{\"a\": 1, \"b\": [1, 2]}', '$.b[0]', '$.a')", "JSON_REMOVE('[1]', '$')", "JSON_REMOVE('[1]', '$[0]', NULL)",
    "JSON_REMOVE('{\"a\": 1}', '$.a[0]')", "JSON_REMOVE('[1, 2]', '$[last]', '$[5]')",
    "JSON_MERGE('[1]', '2')", "JSON_MERGE_PRESERVE('{\"a\": 1}', '{\"a\": {\"b\": 2}, \"c\": 3}')", "JSON_MERGE_PRESERVE('1', NULL)",
    "JSON_MERGE_PRESERVE('1', '{')", "JSON_MERGE_PRESERVE('1', 2)",
    "JSON_MERGE_PATCH('{\"a\": {\"b\": 1}, \"c\": 2}', '{\"a\": {\"b\": null, \"d\": 3}, \"c\": null}')", "JSON_MERGE_PATCH('{}', NULL, '1')",
    "JSON_MERGE_PATCH(NULL, '{}')", "JSON_MERGE_PATCH('1', '{\"a\": null}')",
    "JSON_OVERLAPS('[1, 2]', '[2, 3]')", "JSON_OVERLAPS('[1]', '1.0')", "JSON_OVERLAPS('{\"a\": 1}', '{\"a\": 1, \"b\": 2}')",
    "JSON_OVERLAPS('[1, [2]]', '[2]')", "JSON_OVERLAPS('1', NULL)",
    "1 MEMBER OF ('[1, 2]')", "'1' MEMBER OF ('[1, 2]')", "CAST('[1]' AS JSON) MEMBER OF ('[[1]]')", "NULL MEMBER OF ('[null]')", "1 MEMBER OF ('1')",
    "'a' MEMBER OF (1)", "TRUE MEMBER OF ('[true]')",
    "JSON_LENGTH('{\"a\": [1, 2]}', '$.a')", "JSON_LENGTH('{\"a\": [1, 2]}', '$.b')", "JSON_LENGTH('[1, 2]', '$[*]')",
    "JSON_KEYS('{\"a\": {\"b\": 1}}', '$.a')", "JSON_KEYS('{\"a\": 1}', '$.*')", "JSON_KEYS('[1]', '$[0]')",
    "JSON_EXTRACT('[1, 2, 3]', '$[0]', '$[2]')", "JSON_EXTRACT('[1]', '$[5]', '$[0]')", "JSON_EXTRACT('{\"a\": \"b\"}', '$.a') = 'b'",
    "JSON_EXTRACT('{\"a\": 1}', '$.a') + 1",
    "HEX(JSON_UNQUOTE('\"a\\\\nb\"'))", "JSON_UNQUOTE('\"abc')", "JSON_UNQUOTE('\"a\"b\"')", "JSON_UNQUOTE(1)", "JSON_UNQUOTE('\"\\\\ud83d\"')",
    "JSON_QUOTE('a\"b\\\\c\\n')", "JSON_QUOTE(1)", "JSON_QUOTE(x'41')",
    "CAST('1' AS JSON) = 1", "CAST('1' AS JSON) = '1'", "CAST('\"a\"' AS JSON) = 'A'", "CAST('1' AS JSON) < CAST('[1]' AS JSON)",
    "CAST('1' AS JSON) IN (1, 2)", "1 IN (CAST('1' AS JSON), 'a')", "CAST('null' AS JSON) = NULL",
    "CAST('1' AS JSON) BETWEEN 0 AND 2", "GREATEST(CAST('1' AS JSON), 2)", "CAST('null' AS JSON) IS NULL", "NOT CAST('0' AS JSON)",
    "CAST('1' AS JSON) IS TRUE", "CAST('{\"a\": 1}' AS JSON) = CAST('{\"a\": 1.0}' AS JSON)",
    "COALESCE(NULL, CAST('[1]' AS JSON))", "IF(1, CAST('[1]' AS JSON), NULL)", "IF(1, CAST('[1]' AS JSON), 'a')", "CASE WHEN 1 THEN CAST('1' AS JSON) END",
    "NULLIF(CAST('1' AS JSON), 1)", "IFNULL(NULL, CAST('1' AS JSON))",
    "CONCAT(CAST('[1]' AS JSON), 'a')", "CAST('\"a\"' AS JSON) LIKE '%a%'", "LENGTH(CAST('[1]' AS JSON))", "CHARSET(CAST('[1]' AS JSON))",
    "COLLATION(JSON_UNQUOTE('a'))", "CAST(JSON_OBJECT('a', TIME'10:00:00') AS CHAR)",
    "CAST(CAST(DATE'2020-01-01' AS JSON) AS DATE)", "CAST(CAST(TIME'10:11:12' AS JSON) AS TIME(2))",
    "CAST(JSON_EXTRACT(JSON_ARRAY(TIMESTAMP'2020-01-01 10:11:12.5'), '$[0]') AS DATETIME(1))",
    "CAST(CAST(DATE'2020-01-01' AS JSON) AS SIGNED)", "CAST(CAST(1.25 AS JSON) AS DECIMAL(5,1))", "YEAR(CAST('\"2020-01-01\"' AS JSON))",
)
JSON_SCHEMAS = (
    "'{\"type\": \"object\", \"required\": [\"a\"], \"properties\": {\"a\": {\"type\": \"integer\", \"minimum\": 2}}, \"additionalProperties\": false}'",
    "'{\"items\": [{\"type\": \"string\"}, {\"enum\": [1, null]}], \"additionalItems\": false, \"uniqueItems\": true, \"minItems\": 1}'",
    "'{\"definitions\": {\"x/y\": {\"maxLength\": 2, \"pattern\": \"^a\"}}, \"properties\": {\"a\": {\"$ref\": \"#/definitions/x~1y\"}}, "
    "\"patternProperties\": {\"^b\": {\"type\": \"number\"}}}'",
    "'{\"anyOf\": [{\"type\": \"object\"}, {\"multipleOf\": 0.5}], \"not\": {\"maximum\": 1}}'",
    "'{\"dependencies\": {\"a\": [\"b\"], \"c\": {\"maxProperties\": 1}}}'", "'{\"$ref\": \"http://x\"}'",
    "'{\"$ref\": \"#\"}'", "'[]'", "'{'", "NULL", "1",
)
JSON_INSTANCES = (
    "'{\"a\": 1}'", "'{\"a\": 5}'", "'{\"b\": 1, \"a\": \"x\"}'", "'{\"a\": \"abc\", \"c d\": 1}'", "'{\"b1\": \"x\"}'", "'[\"a\", 1, 2]'", "'[\"a\", 2]'",
    "'[]'", "'[1.0, 1]'", "'0.3'", "'7.5'", "'{\"a\": [}'", "'[1'",
    "'{\"a\": 1} x'", "NULL", "1",
)
JSON_RETURNING = ("", " RETURNING SIGNED", " RETURNING UNSIGNED", " RETURNING DECIMAL(4,1)", " RETURNING DOUBLE", " RETURNING FLOAT", " RETURNING CHAR(3)",
                  " RETURNING CHAR(5) CHARACTER SET latin1",
                  " RETURNING BINARY(4)", " RETURNING DATE", " RETURNING TIME", " RETURNING DATETIME(1)", " RETURNING YEAR", " RETURNING JSON",
                      " RETURNING POINT")  # fmt: skip
JSON_RESPONSES = (
    "SIGNED NULL ON EMPTY", "SIGNED ERROR ON EMPTY", "SIGNED DEFAULT 7 ON EMPTY", "SIGNED DEFAULT '7' ON EMPTY", "SIGNED DEFAULT 7.5 ON EMPTY",
    "UNSIGNED DEFAULT -1 ON EMPTY", "UNSIGNED DEFAULT 'a' ON EMPTY",
    "DATE DEFAULT '2020-01-01' ON EMPTY", "DATE DEFAULT '2020-13-01' ON EMPTY", "TIME DEFAULT '10:11:12.5' ON EMPTY",
    "TIME(1) DEFAULT '10:11:12.5' ON EMPTY", "DATETIME DEFAULT '2020-01-01 10:11:12' ON EMPTY",
    "CHAR(3) DEFAULT 'abc' ON EMPTY", "CHAR(3) DEFAULT 'abcd' ON EMPTY", "DECIMAL(3,1) DEFAULT 1.5 ON EMPTY", "DECIMAL(3,1) DEFAULT 1.55 ON EMPTY",
    "DECIMAL(3,1) DEFAULT 100 ON EMPTY", "JSON DEFAULT '[1]' ON EMPTY",
    "JSON DEFAULT '[' ON EMPTY", "YEAR DEFAULT 2020 ON EMPTY", "YEAR DEFAULT 1800 ON EMPTY", "DOUBLE DEFAULT 1.5 ON EMPTY", "FLOAT DEFAULT 1e50 ON EMPTY",
    "SIGNED ERROR ON ERROR", "SIGNED DEFAULT 3 ON ERROR",
    "SIGNED DEFAULT 3 ON EMPTY DEFAULT 4 ON ERROR", "SIGNED ERROR ON EMPTY ERROR ON ERROR",
)


def json():
    """`item_json_func.cc`, and what other functions do with JSON."""
    one = "JSON_VALID({0})|JSON_TYPE({0})|JSON_LENGTH({0})|JSON_DEPTH({0})|JSON_KEYS({0})|JSON_UNQUOTE({0})|HEX(JSON_PRETTY({0}))|JSON_STORAGE_SIZE({0})"
    one += "|JSON_STORAGE_FREE({0})|CAST({0} AS JSON)"
    out = each(one.split("|"), JSON_DOCUMENTS)
    out += each(("CAST({0} AS JSON)", "JSON_ARRAY({0})", "JSON_OBJECT('k', {0})", "JSON_TYPE(CAST({0} AS JSON))", "JSON_QUOTE({0})", "JSON_VALID({0})"),
                JSON_VALUES)
    out += each(("JSON_EXTRACT({0}, {1})",), ("'{\"a\": 1, \"b\": {\"c\": [5]}}'", "'[1, \"2\", {\"a\": [3, 4]}]'", "'5'"), JSON_PATHS)
    names = ("JSON_SET", "JSON_INSERT", "JSON_REPLACE", "JSON_ARRAY_APPEND", "JSON_ARRAY_INSERT")
    out += [f"{name}({{0}}, {{1}}, 9)".format(doc, path) for name in names for doc in ("'{\"a\": 1, \"b\": {\"c\": [5]}}'",
                                                                                       "'[1, \"2\", {\"a\": [3, 4]}]'", "'5'") for path in JSON_PATHS]
    out += [f"{name}('[1, [2]]', '$[1]', {value})" for name in names for value in JSON_VALUES]
    casts = ("SIGNED", "UNSIGNED", "DECIMAL(10,2)", "DOUBLE", "CHAR", "DATE", "TIME", "DATETIME(3)", "YEAR", "BINARY")
    out += [f"CAST(CAST({value} AS JSON) AS {cast})" for value in JSON_SCALARS for cast in casts]
    out += [f"CAST({value} AS JSON) {op}" for value in JSON_SCALARS for op in ("+ 0", "= 1", "| 0", "> '1'")]
    out += [f"JSON_VALUE({value}, '$'{cast})" for value in JSON_SCALARS for cast in JSON_RETURNING]
    out += [f"JSON_VALUE('{{\"a\": [1, 2], \"b\": \"x\"}}', '{path}' RETURNING {response})" for path in ("$.x", "$.b", "$.a[*]", "$.a[1]")
            for response in JSON_RESPONSES]
    out += ["JSON_VALUE('{', '$' DEFAULT 'x' ON ERROR)", "JSON_VALUE('{', '$' ERROR ON ERROR)", "JSON_VALUE('{', '$')",
            "JSON_VALUE(NULL, '$' ERROR ON ERROR)", "JSON_VALUE(1, '$')"]
    out += each(("JSON_SCHEMA_VALID({0}, {1})", "JSON_SCHEMA_VALIDATION_REPORT({0}, {1})"), JSON_SCHEMAS, JSON_INSTANCES)
    out += each(("FORMAT_BYTES({0})", "FORMAT_PICO_TIME({0})"), ("0", "-1", "1023", "1024", "123456789", "-5e15", "1e30", "1.7e19", "86400000000000000",
                                                                 "61e12", "'12'", "NULL", "999.9"))
    return out + list(JSON_OTHERS)


def vectors():
    """`Item_func_to_vector` and its kin of `item_strfunc.cc`"""
    texts = ("[1,2]", "  [1  ,    2.0]   ", "[1.5,-2e3]", "[1e-7,3.14159265358979]", "", "[]", "[1", "1]", "[1,,2]", "[1,2]x", "[a]", "[1e40]", "[nan]",
             "[inf]", "[-0]", "[+1]", "[1 2]", "[.5]", "[5.]", "[1,]", "[,1]", "[1e-50]", "[3.4028235e38]", "[3.5e38]", "[16777217]", "[0.1,0.2,0.3]")
    values = ("NULL", "1", "1.5", "TRUE", "DATE'2020-01-01'", "CAST('[1]' AS JSON)", "_latin1'[1]'", "_binary'[1]'", "x'5B315D'")
    binary = ("x'0000803F'", "x'0000803F000000C0'", "x'0000C07F'", "x'0000807F'", "x'00'", "''", "'abc'", "'abcd'", "_binary'abcd'", "NULL", "1", "1.5",
              "TO_VECTOR('[1,2,3]')")
    out = each(("HEX(TO_VECTOR({0}))", "FROM_VECTOR(TO_VECTOR({0}))", "VECTOR_DIM(STRING_TO_VECTOR({0}))"), [f"'{t}'" for t in texts] + list(values))
    out += each(("FROM_VECTOR({0})", "VECTOR_TO_STRING({0})", "VECTOR_DIM({0})"), binary)
    vector = "TO_VECTOR('[1,2]')"
    return out + each(("LENGTH({0})", "{0} = {0}", "{0} + 1", "CONCAT({0}, 'x')", "HEX(CAST({0} AS BINARY))", "COALESCE({0}, 1)", "IFNULL(NULL, {0})",
                       "UPPER({0})", "ABS({0})", "{0} IS NULL", "JSON_ARRAY({0})", "GREATEST({0}, {0})"), (vector,))


SHAPES = (
    "point(1 1)", "point(-5 2.5)", "multipoint((1 1),(2 3),(9 4))", "linestring(0 0,1.5 2,3 1,7.25 1.125)", "linestring(0 0,0 10,10 10,10 0,0 0)",
    "linestring(0 0,10 10,0 10,10 0)", "multilinestring((1 2,3 4),(5 6,7 8,5 6.5))", "polygon((0 0,10 0,10 10,0 10,0 0))",
    "polygon((0 0,0 10,10 10,10 0,0 0),(1 1,1 4,4 4,4 1,1 1))", "polygon((1 1,4 1,4 4,1 4,1 1))", "polygon((5 5,15 5,15 15,5 15,5 5))",
    "polygon((0 0,10 10,0 10,10 0,0 0))", "multipolygon(((0 0,0 1.5,1.25 1,0 0)),((5 5,5 6,6.1 6.3,5 5)))",
    "geometrycollection(point(20 20),linestring(1 1,5 9),polygon((3 3,3 4,4 4,3 3)))", "geometrycollection()",
)

GEOMETRY_TEXTS = (
    "POINT(1 2)", " point ( 1.50 -2e3 ) ", "point(1)", "point(1 1) x", "point(1,1)", "linestring(1 1)", "linestring(1 1,1 1)", "polygon((0 0,1 1,2 2))",
    "polygon((0 0,1 1,2 2,0 1))", "multipoint(1 2,3 4)", "multipoint((1 2),(3 4))", "multipoint(1 2,(3 4))", "geomcollection(point(1 1))",
    "geometrycollection empty", "geometrycollection(point(1 1),geometrycollection(linestring(1 1,2 2),geometrycollection()))", "", "circle(1 1)",
    "point(1e400 1)", "multipolygon(((0 0,0 1,1 1,0 0)),((5 5,5 6,6 6,5 5)))", "multilinestring((1 2,3 4),(5 6))",
)


def geometries():
    """`item_geofunc.cc`"""
    shapes = [f"ST_GeomFromText('{shape}')" for shape in SHAPES]
    out = each(("ST_AsText(ST_GeomFromText({0}))", "HEX(ST_AsBinary(ST_GeomFromText({0}, 4326)))"), [f"'{t}'" for t in GEOMETRY_TEXTS] + ["NULL", "1"])
    numbers = ("Dimension", "NumGeometries", "NumInteriorRings", "NumPoints", "IsEmpty", "IsClosed", "IsValid", "IsSimple", "Area", "Length", "GeometryType",
               "SRID", "X", "Latitude")
    made = ("StartPoint", "EndPoint", "ExteriorRing", "Envelope", "SwapXY", "Centroid", "ConvexHull", "Validate")
    out += [f"ST_{name}({shape})" for name in numbers for shape in shapes]
    out += [f"ST_AsText(ST_{name}({shape}))" for name in made for shape in shapes]
    out += [f"ST_AsText(ST_{name}({shape}, {n}))" for name in ("PointN", "GeometryN", "InteriorRingN") for shape in shapes for n in (1, 2)]
    out += each(("ST_AsGeoJSON({0})", "ST_AsText(ST_Simplify({0}, 1.5))", "ST_AsText(ST_LineInterpolatePoint({0}, 0.3))",
                 "ST_AsText(ST_LineInterpolatePoints({0}, 0.3))", "ST_AsText(ST_PointAtDistance({0}, 2.5))"), shapes)
    relations = ("Contains", "Within", "Equals", "Disjoint", "Intersects", "Touches", "Crosses", "Overlaps")
    pairs = [shapes[i] for i in (2, 3, 4, 7, 8, 9, 10, 12, 13)]
    for a in pairs:
        out += ["CONCAT_WS(',', " + ", ".join(f"ST_{r}({a}, {b})" for r in relations) + ")" for b in pairs]
        out += ["CONCAT_WS(',', " + ", ".join(f"MBR{r}({a}, {b})" for r in relations) + f", MBRCovers({a}, {b}), ST_Distance({a}, {b}))" for b in pairs]
    types = ("POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "MULTILINESTRING", "MULTIPOLYGON", "GEOMETRYCOLLECTION")
    out += [f"ST_AsText(CAST({shape} AS {t}))" for shape in shapes for t in types]
    out += [f"ST_{name}Distance({a}, {b})" for name in ("Hausdorff", "Frechet") for a in shapes[3:7] for b in shapes[3:7]]
    return out + list(GEOMETRY_OTHERS)


GEOMETRY_OTHERS = (
    "HEX(POINT(1, 2))", "POINT(1)", "POINT(NULL, 1)", "POINT('a', 1)", "ST_AsText(LINESTRING(POINT(1, 1), POINT(2, 2)))", "LINESTRING(POINT(1, 1))",
    "ST_AsText(POLYGON(LINESTRING(POINT(0, 0), POINT(0, 1), POINT(1, 1), POINT(0, 0))))", "POLYGON(LINESTRING(POINT(0, 0), POINT(0, 1)))",
    "ST_AsText(MULTIPOINT(POINT(1, 1), POINT(2, 2)))", "MULTIPOINT(1)", "ST_AsText(GEOMETRYCOLLECTION(POINT(1, 1), GEOMETRYCOLLECTION()))",
    "GEOMETRYCOLLECTION(NULL)", "ST_AsText(ST_GeomFromText('point(10 20)', 4326, 'axis-order=long-lat'))", "ST_GeomFromText('point(1 1)', 99999)",
    "ST_AsText(ST_GeomFromText('point(10 20)', 4326), 'axis-order=long-lat')", "ST_GeomFromText('point(10 20)', 4326, 'axis-order=x')",
    "ST_GeomFromText('point(10 20)', 4326, 'axis=long-lat')", "ST_GeomFromText('point(10 20)', 4326, 'a=b,,c=d')", "ST_GeomFromText('point(1 1)', -1)",
    "ST_GeomFromText('point(100 200)', 4326)", "ST_GeomFromText('point(91 20)', 4326)", "ST_GeomFromText('point(-90 180)', 4326)",
    "ST_X(ST_GeomFromText('point(10 20)', 4326))", "ST_Latitude(ST_GeomFromText('point(10 20)', 4326))", "ST_Longitude(ST_GeomFromText('point(10 20)', 4326))",
    "ST_AsText(ST_X(POINT(1, 2), 5))", "ST_AsText(ST_Longitude(ST_GeomFromText('point(10 20)', 4326), 30))", "ST_X(ST_GeomFromText('point(10 20)', 4326), 300)",
    "ST_SRID(ST_SRID(POINT(1, 2), 4326))", "ST_SRID(POINT(1, 200), 4326)", "ST_SRID(POINT(1, 2), 5)",
    "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326))", "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326), 'foot')",
    "ST_Length(ST_GeomFromText('linestring(0 0,10 10)'), 'metre')", "ST_Length(ST_GeomFromText('linestring(0 0,10 10)', 4326), 'nosuch')",
    "ST_Distance(ST_GeomFromText('point(10 20)', 4326), ST_GeomFromText('point(11 21)', 4326))", "ST_Distance_Sphere(POINT(1, 2), POINT(3, 4))",
    "ST_Distance_Sphere(ST_GeomFromText('point(10 20)', 4326), ST_GeomFromText('point(11 21)', 4326), 1000)", "ST_Distance_Sphere(POINT(1, 200), POINT(3, 4))",
    "ST_Distance(POINT(1, 1), ST_SRID(POINT(1, 1), 4326))", "ST_AsText(ST_MakeEnvelope(POINT(0, 0), POINT(1, 2)))",
    "ST_MakeEnvelope(POINT(0, 0), ST_SRID(POINT(1, 2), 4326))",
    "ST_GeoHash(POINT(-5.6, 42.6), 5)", "ST_GeoHash(-5.6, 42.6, 25)", "ST_GeoHash(1, 91, 5)", "ST_GeoHash(1, 1, 0)", "ST_GeoHash(NULL, 1, 5)",
    "ST_LatFromGeoHash('ezs42')", "ST_LongFromGeoHash('EZS42')", "ST_LatFromGeoHash('a')", "ST_LatFromGeoHash(1)", "ST_AsText(ST_PointFromGeoHash('ezs42', 0))",
    "ST_PointFromGeoHash('ezs42', 'a')", "ST_PointFromGeoHash('', 0)", "ST_X(1)", "ST_X('abc')", "ST_AsText(NULL)", "ST_Area('')", "POINT(1, 2) = POINT(1, 2)",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2]}'))", "ST_GeomFromGeoJSON('{\"type\": \"Point\"}')",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2, 3]}', 2, 0))",
    "ST_GeomFromGeoJSON('{\"type\": \"Point\", \"coordinates\": [1, 2, 3]}')",
    "ST_AsText(ST_GeomFromGeoJSON('{\"type\": \"Feature\", \"properties\": null, \"geometry\": {\"type\": \"LineString\", "
    "\"coordinates\": [[1, 2], [3, 4]]}}'))",
    "ST_GeomFromGeoJSON('[1]')", "ST_AsGeoJSON(ST_GeomFromText('point(1.23456 2.98765)'), 2)", "ST_AsGeoJSON(ST_GeomFromText('point(1 2)', 4326), 5, 7)",
    "ST_AsGeoJSON(POINT(1, 2), -1)", "ST_AsGeoJSON(POINT(1, 2), 1, 8)", "ST_AsText(ST_GeomFromWKB(ST_AsBinary(POINT(1, 2)), 4326))", "ST_GeomFromWKB('abc')",
    "ST_AsText(ST_GeomFromWKB(x'00000000013FF00000000000004000000000000000'))", "ST_LineFromText('point(1 1)')", "ST_GeomCollFromText('multipoint(1 1)')",
)


GROUPS = {"geometries": geometries, "vectors": vectors, "aggregates": aggregates, "json": json, "regexps": regexps, "addresses": addresses,
          "times": times, "strings": strings, "lengths": lengths, "comparison": comparison, "numeric": numeric}


def main():
    """Prints the group, each expression once."""
    print(*dict.fromkeys(GROUPS[sys.argv[1]]()), sep="\n")


if __name__ == "__main__":
    main()

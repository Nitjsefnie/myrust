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


GROUPS = {"aggregates": aggregates, "strings": strings, "lengths": lengths, "comparison": comparison, "numeric": numeric}


def main():
    """Prints the group, each expression once."""
    print(*dict.fromkeys(GROUPS[sys.argv[1]]()), sep="\n")


if __name__ == "__main__":
    main()

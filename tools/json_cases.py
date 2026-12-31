"""Asks MySQL how it stores, prints, compares and searches JSON documents, as cases for the tests of crate `json`.

Usage: json_cases.py OUTPUT PREFIX...   (PREFIX runs a command where the server is, e.g. docker exec -i CONTAINER; the server: see mysql_connection.py)

The bytes of a document are read from the data file of a MyISAM table, where it lies in one piece. Lines, separated by tabs:
`D`: the document as an expression of SQL, its text, its bytes in hexadecimal, `JSON_PRETTY` in hexadecimal, `JSON_DEPTH`, `JSON_LENGTH`.
`O`: for the document of that number, how each of the others compares with it (`<`, `=`, `>`). `C`: likewise `JSON_CONTAINS`.
`P`: a path, and what `JSON_EXTRACT` finds in each document that has it, as number:text; or `!` and where the path is wrong.
`A`: changes made in place: the document, `S`, `R` or `D` for JSON_SET, JSON_REPLACE, JSON_REMOVE, path, value, the text after it, the bytes in the
file afterwards.
"""

import subprocess
import sys

from mysql_connection import Connection, text_values

TEXTS = [
    "null", "true", "false", "0", "-1", "1", "32767", "32768", "-32768", "-32769", "65535", "65536", "2147483647", "2147483648", "-2147483648",
    "-2147483649", "4294967295", "4294967296", "9223372036854775807", "9223372036854775808", "-9223372036854775808", "18446744073709551615",
    "18446744073709551616", "-9223372036854775809", "1.0", "0.1", "-0.0", "1e10", "1e15", "123456789012345678", "1.5e300", "2.2250738585072014e-308",
    "9007199254740993", "9007199254740992.0", "3.14159", "0.30000000000000004", '""', '"a"', '"A"', '"abc"', '"ab\\u0000c"',
    '"\\"\\\\\\/\\b\\f\\n\\r\\t\\u001f"',
    '"\\u00e4\\ud83d\\ude00"', '"1"', "[]", "[1]", "[[]]", "{}", '{"a": 1}', '{"b": 1, "a": 2, "aa": 3, "": 4}', '{"a": 1, "a": 2}', "[1, 2, 3]",
    '[1, "2", null, true, {"a": [1, {"b": 2}]}]', '{"a": {"b": {"c": [1, 2, {"d": null}]}}}', "[70000, -70000, 40000, 65536]", '{"k": 70000}', "[1.5, [2]]",
    '[[1, 2], [3, [4, 5]], {"x": [6]}]', '{"x": [1, 2], "y z": {"x": 3}, "$": 4, "0": 5}', '["a", "b", ["c"]]', "[1, 1, 2]", '{"a": [1, 2], "b": "text"}',
    " [ 1 ,\t2 ] ",
]  # fmt: skip
EXPRESSIONS = [
    "CAST(1.10 AS JSON)", "CAST(-0.00 AS JSON)", "CAST(12345678901234567890.123456789 AS JSON)", "CAST(9223372036854775807.5 AS JSON)",
    "CAST(DATE'2024-02-29' AS JSON)", "CAST(TIME'-838:59:59' AS JSON)", "CAST(TIME'10:11:12.123456' AS JSON)", "CAST(TIMESTAMP'2024-02-29 01:02:03.4' AS JSON)",
    "CAST(CAST('2000-01-01' AS DATETIME) AS JSON)", "CAST(x'00ff' AS JSON)", "CAST(b'101' AS JSON)", "JSON_ARRAY(1.0, x'41', DATE'2000-01-01', 1e0)",
    "CAST(_binary'abc' AS JSON)", "CAST(ST_GeomFromText('POINT(1 2)') AS JSON)",
    "JSON_OBJECT('a', REPEAT('x', 200))", "JSON_ARRAY(REPEAT('x', 20000), 70000)", "JSON_ARRAY(REPEAT('x', 70000), 70000, 1, JSON_ARRAY(70000))",
    "JSON_OBJECT('b', REPEAT('x', 65536), 'a', JSON_OBJECT('c', 40000))", "JSON_ARRAY(JSON_ARRAY(REPEAT('x', 65520)))", "JSON_ARRAY(REPEAT('x', 65522))",
    "JSON_ARRAY(REPEAT('x', 65523))", "JSON_ARRAY(REPEAT('x', 127), REPEAT('y', 128))",
]  # fmt: skip
PATHS = [
    "$", "$.a", "$.a.b", "$.*", "$[0]", "$[1]", "$[last]", "$[last-1]", "$[*]", "$[0 to 1]", "$[last-1 to last]", "$[1 to last]", "$**.a", "$**.b",
    "$**[0]", "$**[*]",
    "$[0][0]", "$[0][0][0]", "$.a[0]", "$.a[last]", '$."y z".x', "$.x[1]", "$**.x", "$**.*", "$**[0 to 1]", "$[*][*]", '$."0"', "$.$", "$**[0]**[0]",
    "$**.a**[last]",
    '$.""', "$ . a [ 0 ]", "$.a[ 1 to 2 ]", "$**[1 to 1]", "$[0 to 0].a",
    "", "a", "$a", "$.", "$[", "$[]", "$[a]", "$[1", "$[2 to 1]", "$[1to 2]", "$[last to 1]", "$[last-1 to last-2]", "$[4294967296]", "$**", "$***.a",
    "$*", "$.0", "$.a b",
    '$."a', '$."\\u00e4"', "$.ä", "$.a-b", "$..a", "$[-1]", "$[last+1]", "$.a[", '$."a\\q"', "$.a\u0300", "$.\u0300", "$.€", "$[last - 0]", "$[1 to last-1]",
]  # fmt: skip
UPDATES = [
    ('{"a": "abcdef", "b": [1, 2, 70000], "c": {"d": 1.5}}', "a"),
    ('[1, "text", {"k": "v"}, [1, 2, 3], "last"]', "b"),
]
CHANGES = [
    ("S", "$.a", "'xy'"), ("R", "$.a", "'abcdefgh'"), ("S", "$.b[0]", "7"), ("R", "$.b[2]", "1"), ("D", "$.b[1]", ""), ("D", "$.a", ""), ("S", "$.c.d",
                                                                                                                                          "2.5e0"),
    ("R", "$.x", "1"), ("S", "$[1]", "'t'"), ("S", "$[1]", "'te'"), ("R", "$[3][1]", "null"), ("D", "$[2].k", ""), ("D", "$[0]", ""), ("R", "$[2]",
                                                                                                                                       "'abc'"), ("S",
                                                                                                                                                  "$[last]", "'LAST'"),
    ("R", "$.b", "JSON_ARRAY(5)"), ("R", "$[9]", "1"), ("R", "$[0][0]", "9"),
]  # fmt: skip


def text(value: bytes | None) -> str:
    """A value of the server, none of which is NULL here."""
    assert value is not None
    return value.decode()


class Cases:
    """The connection, and the file of the table."""

    def __init__(self, prefix: list[str]) -> None:
        self.prefix = prefix
        self.connection = Connection()
        self.connection.run("CREATE DATABASE IF NOT EXISTS item", "USE item", "SET NAMES utf8mb4", "SET sql_log_bin=0, time_zone='+00:00'")
        self.connection.run("SET group_concat_max_len=1000000000")

    def changed(self, document: str, change: str) -> tuple[bytes, list[str]]:
        """The bytes of a document that is changed in a table of InnoDB, where that is done in place; its text and what `JSON_STORAGE_FREE` says."""
        connection = self.connection
        connection.run("DROP TABLE IF EXISTS ju", "CREATE TABLE ju(m BINARY(12) NOT NULL PRIMARY KEY, j JSON NOT NULL) ENGINE=InnoDB")
        connection.run(f"INSERT INTO ju VALUES ('markmark0815', {document})", f"UPDATE ju SET j = {change}", "FLUSH TABLES ju FOR EXPORT")
        file = subprocess.run([*self.prefix, "cat", "/var/lib/mysql/item/ju.ibd"], check=True, capture_output=True).stdout
        connection.run("UNLOCK TABLES")
        row = connection.values("SELECT j, JSON_STORAGE_FREE(j), JSON_STORAGE_SIZE(j) FROM ju")[0]
        at = file.index(b"markmark0815") + 12 + 13
        return file[at: at + int(text(row[2]))], [text(v) for v in row[:2]]

    def stored(self, documents: list[str]) -> list[bytes]:
        """The bytes of the documents, from a new table with them."""
        self.connection.run("DROP TABLE IF EXISTS jd", "CREATE TABLE jd(id INT NOT NULL, m BINARY(12) NOT NULL, j JSON NOT NULL) ENGINE=MyISAM")
        for number, document in enumerate(documents):
            self.connection.run(f"INSERT INTO jd VALUES ({number}, 'mark{number:07}#', {document})")
        return self.read(len(documents))

    def read(self, count: int) -> list[bytes]:
        """The bytes that lie in the table now."""
        self.connection.run("FLUSH TABLES jd")
        file = subprocess.run([*self.prefix, "cat", "/var/lib/mysql/item/jd.MYD"], check=True, capture_output=True).stdout
        found = []
        for number in range(count):
            at = file.index(f"mark{number:07}#".encode()) + 12
            length = int.from_bytes(file[at: at + 4], "little")
            found.append(file[at + 4: at + 4 + length])
        return found


def quoted(value: str) -> str:
    """A string of SQL."""
    return "'" + value.replace("\\", "\\\\").replace("'", "''").replace("\t", "\\t") + "'"


def main() -> None:
    """All documents."""
    cases = Cases(sys.argv[2:])
    documents = [quoted(t) for t in TEXTS] + EXPRESSIONS
    lines = []
    stored = cases.stored(documents)
    rows = cases.connection.values("SELECT j, HEX(JSON_PRETTY(j)), JSON_DEPTH(j), JSON_LENGTH(j), JSON_STORAGE_SIZE(j) FROM jd ORDER BY id")
    for document, row, binary in zip(documents, rows, stored):
        values = [text(v) for v in row]
        assert int(values[4]) == len(binary), document
        if len(values[0]) > 1000:
            values[0] = values[1] = ""
        lines.append("\t".join(["D", document, values[0], binary.hex() if len(binary) < 1000 else str(len(binary)), *values[1:4]]))
    order = "GROUP_CONCAT(IF(a.j < b.j, '<', IF(a.j = b.j, '=', '>')) ORDER BY b.id SEPARATOR '')"
    contains = "GROUP_CONCAT(JSON_CONTAINS(a.j, b.j) ORDER BY b.id SEPARATOR '')"
    for number in range(len(documents)):
        row = cases.connection.values(f"SELECT {order}, {contains} FROM jd a, jd b WHERE a.id={number}")[0]
        lines.append(f"O\t{number}\t{text(row[0])}")
        lines.append(f"C\t{number}\t{text(row[1])}")
    for path in PATHS:
        result = cases.connection.query(f"SELECT id, JSON_EXTRACT(j, {quoted(path)}) x FROM jd WHERE id < {len(TEXTS)} HAVING x IS NOT NULL ORDER BY id")
        if result.error:
            lines.append(f"P\t{path}\t!{result.error.rsplit('position ', 1)[-1].split('.', 1)[0]}")
        else:
            lines.append("\t".join(["P", path, *(f"{text(r[0])}:{text(r[1])}" for r in map(text_values, result.rows))]))
    names = {"S": "JSON_SET", "R": "JSON_REPLACE", "D": "JSON_REMOVE"}
    for document, _ in UPDATES:
        for how, path, value in CHANGES:
            before = cases.stored([quoted(document)])[0]
            comma = ", " if value else ""
            after, row = cases.changed(quoted(document), f"{names[how]}(j, {quoted(path)}{comma}{value})")
            lines.append("\t".join(["A", before.hex(), how, path, value, row[0], after.hex(), row[1]]))
    with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as file:
        file.write("\n".join(lines) + "\n")


main()

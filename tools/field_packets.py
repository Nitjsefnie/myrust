"""Records the packets in which a MySQL server sends columns of each type, as cases for the tests of crate `protocol`.

Usage: field_packets.py OUTPUT   (the server: see mysql_connection.py)

A line `T`: the type, the character set of the results, and the packet that describes the column. For each value a line `V`: the text
that was stored (x'…' are bytes), and the row in the text protocol and in the binary one.
"""

import sys

from field_cases import STRINGS, TYPES
from field_ops import MORE
from mysql_connection import Connection

VECTORS = ["x'0000803F0000004000004040'", "x''", "x'000080BF'"]
OTHER_TYPES = [
    "tinyint zerofill", "smallint(8) zerofill", "bigint zerofill", "float zerofill", "double(12,4) zerofill", "int(200) zerofill",
    "text character set latin1", "char(5) character set koi8r", "varchar(6) character set utf8mb3", "varchar(6) character set cp1251",
    "bit(1)", "int not null", "varchar(5) character set utf8mb4 not null", "timestamp(3)", "time(6)", "date not null",
    "enum('ä','ю') character set utf8mb4", "set('ä','ю') character set utf8mb4", "longtext character set utf8mb4", "vector(3)", "vector(5) not null",
]  # fmt: skip


def lines_for(connection: Connection, sql_type: str, results: str) -> list[str]:
    """The lines of one type."""
    texts = [v if v is None else f"'{v}'" for v in [None, *STRINGS, *MORE, "ä", "ю", "ä,ю", "x" * 251, "ä" * 140]]
    values = [None, *VECTORS] if "vector" in sql_type else texts
    connection.run("DROP TABLE IF EXISTS f", f"CREATE TABLE f(id INT NOT NULL, c {sql_type}) ENGINE=MyISAM CHARSET=utf8mb4")
    kept = {}
    for i, value in enumerate(values):
        if value is None and "not null" in sql_type:
            continue
        inserted = connection.query(f"INSERT INTO f VALUES({i},{value or 'NULL'})")
        if not inserted.error:
            kept[len(kept)] = value
    connection.run(f"SET character_set_results={results}")
    query = "SELECT c FROM f ORDER BY id"
    text, binary = connection.query(query), connection.prepared(query)
    connection.run("SET character_set_results=utf8mb4")
    assert text.columns == binary.columns and len(text.rows) == len(binary.rows) == len(kept)
    out = ["\t".join(["T", sql_type, results, text.columns[0].hex()])]
    known = set()
    for i, (text_row, binary_row) in enumerate(zip(text.rows, binary.rows)):
        if text_row not in known:
            known.add(text_row)
            stored = kept[i]
            out.append("\t".join(["V", "NULL" if stored is None else stored.strip("'"), text_row.hex(), binary_row.hex()]))
    return out


def main() -> None:
    """All types, and the ones with text in several character sets."""
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0", "SET time_zone='+01:00'")
    lines = []
    for sql_type in [*TYPES, *OTHER_TYPES]:
        text = any(t in sql_type for t in ("char", "text", "enum", "set("))
        for results in ("utf8mb4", "latin1", "koi8r", "NULL", "`binary`") if text else ("utf8mb4", "NULL"):
            lines += lines_for(connection, sql_type, results)
    connection.run("DROP TABLE f")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

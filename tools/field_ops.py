"""Asks a MySQL server how it orders, hashes, packs and converts the values of columns, and writes the answers as cases for crate `handler`.

Usage: field_ops.py OUTPUT PREFIX...   (PREFIX runs a command where the server is, e.g. docker exec -i CONTAINER)

Lines `E`: a column, and its type in SHOW COLUMNS or the error of CREATE TABLE. Lines `M`: the type of the UNION of two columns.
Lines `A`: whether ALTER TABLE can make one column the other in place. Then for each type a line `T`: the type, the type in SHOW COLUMNS,
the metadata in the binary log. For each value a line `V`: the text that was stored, its rank in ORDER BY, its partition of 31 by KEY,
its bytes in the binary log, and what CAST makes of it, as DATE, DATETIME(6) and TIME(6), each with the warnings.
"""

import subprocess
import sys

from field_cases import STRINGS, TYPES

MORE = "0.0|-0|-1.5|-99999|ab|aB|Ab |abc |ABC|b|ß|ss|a\\0|a\\0b|\\0|ä|Ä|10:11|10:11:12.7|2024-02-29 23:59:59.9999995|99991231|bb,c|a,c".split("|")
VALUES = [None, *STRINGS, *MORE]
COLLATED = (
    "char(5) character set utf8mb4 collate utf8mb4_general_ci|varchar(6) character set utf8mb4 collate utf8mb4_bin"
    "|char(6) character set latin1 collate latin1_bin|varchar(6) character set utf8mb3"
    "|text character set utf8mb4 collate utf8mb4_unicode_ci|varchar(6) character set latin1 collate latin1_german2_ci"
    "|char(6) character set utf8mb4 collate utf8mb4_0900_bin|text character set latin1|bit(8)|bit(1)|decimal(3,3)|decimal(20,0)"
    "|set('1','2','3','4','5','6','7','8','9') character set latin1"
).split("|")
PARTITIONS = 31
COLUMNS = (
    "int(256)|int(255)|int(0)|int(4294967296)|int|bigint(7)|decimal(66,2)|decimal(65,31)|decimal(65,30)|decimal(5,6)|decimal(0,0)|decimal(0,3)"
    "|decimal|decimal(10)|float(54)|float(53)|float(25)|float(24)|float(0)|float(255,31)|float(5,6)|float(256,3)|float(255,30)|double(5,6)"
    "|double(255,30)|double(256,2)|char(256)|char(255)|char(0)|char|binary(256)|binary(0)|varchar(65536) default 'x'|varchar(0)|time(7)|time(6)"
    "|datetime(7)|timestamp(7)|timestamp(6) null|bit(65)|bit(64)|bit(0)|text default 'x'|text default ''|text not null default ''|json default ''"
    "|geometry default 'x'|json|varchar(10) auto_increment|date auto_increment|decimal(10,2) auto_increment|bit(3) auto_increment|vector(16384)"
    "|vector(16383)|vector(16385)|vector|vector(3) default 'x'|vector(3)|tinyblob|text character set latin1|enum('a','b''c')|set('x\\\\y','z')"
    "|int zerofill|bigint(5) zerofill|smallint unsigned|mediumint(9) unsigned zerofill|float(7,3) zerofill|varchar(7) character set utf8mb4"
    "|varbinary(7)|char(3) character set binary|tinyint(1)|tinyint(1) unsigned|geometry|point|multipolygon|geometrycollection"
).split("|")
MERGED = (
    "tinyint|smallint|int|float|double|timestamp|bigint|mediumint|date|time|datetime|year|varchar(3)|bit(3)|json|decimal(5,2)|enum('a')|set('a')"
    "|tinyblob|mediumblob|longblob|blob|char(3)|geometry"
).split("|")
ALTERED = [
    ("tinyint", "tinyint unsigned"), ("int", "int(5)"), ("int", "bigint"), ("int", "int zerofill"), ("float", "float(7,2)"), ("float", "double"),
    ("decimal(5,2)", "decimal(6,2)"), ("decimal(5,2)", "decimal(6,3)"), ("decimal(5,2)", "decimal(5,2) unsigned"), ("time", "time(3)"),
    ("decimal(5,2)", "decimal(5,2) zerofill"), ("datetime", "timestamp"), ("datetime(3)", "datetime(3)"), ("year", "tinyint"), ("bit(3)", "bit(4)"),
    ("varchar(5)", "varchar(6)"), ("varchar(6)", "varchar(5)"), ("varchar(60)", "varchar(64)"), ("varchar(64)", "varchar(300)"), ("varchar(5)", "char(5)"),
    ("varchar(5) character set latin1", "varchar(5) character set utf8mb4"), ("varchar(5) character set utf8mb3", "varchar(5) character set utf8mb4"),
    ("varchar(80) character set utf8mb3", "varchar(80) character set utf8mb4"), ("char(5) character set utf8mb3", "char(5) character set utf8mb4"),
    ("varchar(5) character set latin1", "varchar(5) character set latin1 collate latin1_bin"), ("varchar(5) character set latin1", "varbinary(5)"),
    ("text character set utf8mb3", "text character set utf8mb4"), ("char(5)", "char(6)"), ("text", "mediumtext"), ("tinytext", "tinytext"),
    ("text", "blob"), ("enum('a','b')", "enum('a','b','c')"), ("enum('a','b')", "enum('a','c')"), ("enum('a','b')", "enum('a')"), ("json", "text"),
    ("enum('a','b')", "enum('A','b')"), ("set('a','b')", "set('a','b','c')"),
    ("set('1','2','3','4','5','6','7','8')", "set('1','2','3','4','5','6','7','8','9')"),
    ("enum('a')", "set('a')"), ("vector(3)", "vector(4)"), ("point", "geometry"), ("binary(3)", "binary(4)"), ("varbinary(3)", "varbinary(4)"),
]  # fmt: skip


def run(prefix: list[str], *command: str, data: str = "") -> bytes:
    """What a command prints where the server is."""
    done = subprocess.run([*prefix, *command], input=data.encode(), capture_output=True, check=True)
    return done.stdout


def packed_values(log: bytes) -> tuple[bytes, list[bytes]]:
    """The metadata of the second column of core.g, and its packed values, from the events of the binary log."""
    metadata, values, at, table_id = b"", [], 0, b""
    while at + 19 <= len(log):
        size = int.from_bytes(log[at + 9:at + 13], "little")
        body = log[at + 19:at + size - 4]
        if log[at + 4] == 19 and body[8:16] == b"\x04core\x00\x01g":
            table_id = body[:6]
            assert body[17] == 2, "two columns"
            metadata = body[21:21 + body[20]]
        elif log[at + 4] == 30 and body[:6] == table_id:
            row = body[8 + int.from_bytes(body[8:10], "little") + 2:]
            assert row[0] & 2 == 0
            values.append(row[5:])
        at += size
    return metadata, values


def quoted(value: str | None) -> str:
    """A literal."""
    return "NULL" if value is None else f"'{value}'"


def answers_for(prefix: list[str], sql_type: str) -> list[str]:
    """The lines for one type."""
    hashed = "text" not in sql_type and "blob" not in sql_type
    rows = ",".join(f"({i},{quoted(v)})" for i, v in enumerate(VALUES))
    sql = [
        "USE core; SET NAMES utf8mb4; SET time_zone='+01:00'; SET timestamp=1709200000; SET sql_mode=''; DROP TABLE IF EXISTS f, g, p;",
        f"CREATE TABLE f(id INT NOT NULL, c {sql_type} NULL) ENGINE=MyISAM; CREATE TABLE g LIKE f; INSERT INTO f VALUES{rows};",
        "SELECT 'TYPE', COLUMN_TYPE FROM information_schema.columns WHERE table_schema='core' AND table_name='f' AND column_name='c';",
        "SELECT 'RANK', id, DENSE_RANK() OVER (ORDER BY c) FROM f ORDER BY id;",
    ]
    if hashed:
        sql.append(f"CREATE TABLE p(id INT NOT NULL, c {sql_type} NULL) ENGINE=InnoDB PARTITION BY KEY(c) PARTITIONS {PARTITIONS};")
        sql.append("INSERT INTO p SELECT * FROM f;")
        sql += [f"SELECT 'PART', id, {n} FROM p PARTITION(p{n});" for n in range(PARTITIONS)]
    sql.append("SHOW BINARY LOG STATUS;")
    for i in range(1, len(VALUES)):
        sql.append(f"INSERT INTO g SELECT * FROM f WHERE id={i};")
    sql.append("SHOW BINARY LOG STATUS;")
    for i in range(len(VALUES)):
        for name in ("DATE", "DATETIME(6)", "TIME(6)"):
            sql.append(f"SELECT 'CAST', CAST(c AS {name}) FROM f WHERE id={i}; SHOW WARNINGS;")
    client = ["mysql", "-uroot", "-N", "--batch", "--default-character-set=utf8mb4"]
    lines = [line.split("\t") for line in run(prefix, *client, data="\n".join(sql)).decode().splitlines()]
    ranks = {line[1]: line[2] for line in lines if line[0] == "RANK"}
    parts = {line[1]: line[2] for line in lines if line[0] == "PART"}
    start, end = (line for line in lines if line[0].startswith("binlog."))
    assert start[0] == end[0], "the binary log was rotated: run it again"
    log = run(prefix, "sh", "-c", f"tail -c +{int(start[1]) + 1} /var/lib/mysql/{start[0]} | head -c {int(end[1]) - int(start[1])}")
    metadata, packed = packed_values(log)
    assert len(packed) == len(VALUES) - 1, len(packed)
    casts: list[str] = []
    for line in lines:
        if line[0] == "CAST":
            casts += [line[1], ""]
        elif line[0] in ("Warning", "Note", "Error"):
            casts[-1] += (" | " if casts[-1] else "") + " ".join(line)
    show = next(line[1] for line in lines if line[0] == "TYPE")
    out = ["\t".join(["T", sql_type, show, metadata.hex()])]
    known = set()
    for i, value in enumerate(VALUES):
        if i and packed[i - 1] in known:
            continue
        known.add(packed[i - 1] if i else None)
        text = "NULL" if value is None else value
        answer = [ranks[str(i)], parts.get(str(i), "-"), packed[i - 1].hex() if i else "-", *casts[i * 6:i * 6 + 6]]
        out.append("\t".join(["V", text, *answer]))
    return out


def columns(prefix: list[str]) -> list[str]:
    """The lines about columns without values."""
    shown = "SELECT 'TYPE', COLUMN_TYPE FROM information_schema.columns WHERE table_schema='core' AND table_name='e'; DROP TABLE IF EXISTS e;"
    sql = ["USE core; SET NAMES utf8mb4; DROP TABLE IF EXISTS e, u;"]
    cases = []
    for mode in ("STRICT_ALL_TABLES", ""):
        for column in COLUMNS:
            sql.append(f"SELECT 'CASE'; SET sql_mode='{mode}'; CREATE TABLE e(c {column}) CHARSET=latin1; SHOW WARNINGS; {shown}")
            cases.append(("E", column, mode))
    sql.append("CREATE TABLE u(" + ",".join(f"c{i} {t}" for i, t in enumerate(MERGED)) + ");")
    for i, a in enumerate(MERGED):
        for j, b in enumerate(MERGED):
            sql.append(f"SELECT 'CASE'; CREATE TABLE e SELECT c{i} FROM u UNION ALL SELECT c{j} FROM u; {shown}")
            cases.append(("M", a, b))
    for old, new in ALTERED:
        sql.append(f"SELECT 'CASE'; CREATE TABLE e(c {old}); ALTER TABLE e MODIFY c {new}, ALGORITHM=INPLACE; SHOW WARNINGS; DROP TABLE e;")
        cases.append(("A", old, new))
    sql.append("DROP TABLE u;")
    command = [*prefix, "mysql", "-uroot", "-N", "--batch", "--force", "--default-character-set=utf8mb4"]
    done = subprocess.run(command, input="\n".join(sql).encode(), capture_output=True, check=False)
    answers = done.stdout.decode().split("CASE\n")[1:]
    assert len(answers) == len(cases), done.stderr[-300:]
    return ["\t".join([*case, " | ".join(answer.replace("TYPE\t", "").replace("\t", " ").splitlines())]) for case, answer in zip(cases, answers)]


def main() -> None:
    """All types."""
    prefix = sys.argv[2:]
    run(prefix, "mysql", "-uroot", "-e", "CREATE DATABASE IF NOT EXISTS core")
    lines = columns(prefix)
    lines += [line for sql_type in [*TYPES, *COLLATED] for line in answers_for(prefix, sql_type)]
    run(prefix, "mysql", "-uroot", "-e", "DROP TABLE core.f, core.g, core.p")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

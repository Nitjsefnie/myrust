"""Asks a MySQL server how it lays out the temporary tables of random queries, as cases for the tests of crate `handler`.

Usage: tmp_table_cases.py OUTPUT   (the server: see mysql_connection.py)

`T`: the types of the columns c0, c1, … of a table. Then queries on it: `G`: SELECT <columns>, COUNT(*) … GROUP BY, `D`: SELECT DISTINCT, `E` and `I`: EXCEPT
and INTERSECT of the table with itself; the engine of internal_tmp_mem_storage_engine, tmp_table_size, the columns that are selected and those of
GROUP BY; then `tmp_table_info` of the optimizer trace: columns, row_length, key_length, unique_constraint, makes_grouped_rows,
cannot_insert_duplicates, location, record_format or row_limit_estimate.
"""

import json
import random
import sys

from mysql_connection import Connection

TYPES = (
    "tinyint|smallint unsigned|int|bigint|float|double|double(9,3)|decimal(9,3)|decimal(30,2)|year|date|time|time(4)|datetime(6)|timestamp|bit(5)|bit(17)"
    "|char(3) character set latin1|char(9) character set utf8mb4|char(200) character set utf8mb4|varchar(5) character set utf8mb4"
    "|varchar(200) character set latin1|varchar(512) character set utf8mb4|varchar(513) character set latin1|varchar(3000) character set latin1"
    "|varchar(3080) character set latin1|binary(7)|varbinary(90)|tinyblob|text character set utf8mb4|enum('x','a','z')|set('p','q')|json"
).split("|")
SEED = 3
TABLES = 130
KEYS = "columns row_length key_length unique_constraint makes_grouped_rows cannot_insert_duplicates location".split()


def table_infos(connection: Connection) -> list[dict]:
    """The temporary tables that the last statement has made."""
    trace = json.loads((connection.values("SELECT trace FROM information_schema.optimizer_trace")[0][0] or b"").decode())
    found: list[dict] = []

    def search(node: object) -> None:
        if isinstance(node, dict):
            if "tmp_table_info" in node:
                found.append(node["tmp_table_info"])
            for child in node.values():
                search(child)
        elif isinstance(node, list):
            for child in node:
                search(child)

    search(trace)
    return found


def main() -> None:
    """All tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0")
    connection.run("SET optimizer_trace='enabled=on', optimizer_trace_max_mem_size=1000000")
    lines = []
    for _ in range(TABLES):
        types = [f"{t}{rng.choice(['', ' not null'])}" for t in rng.sample(TYPES, rng.randint(1, 7))]
        columns = ",".join(f"c{i} {t}" for i, t in enumerate(types))
        connection.run("DROP TABLE IF EXISTS m", f"CREATE TABLE m({columns}) ENGINE=MyISAM", "INSERT IGNORE INTO m() VALUES(),()")
        lines.append("\t".join(["T", *types]))
        for kind in "GGGDDEI":
            engine = rng.choice(["MEMORY", "MEMORY", "TempTable"])
            size = rng.choice([1024, 16777216])
            connection.run(f"SET internal_tmp_mem_storage_engine={engine}, tmp_table_size={size}")
            numbers = sorted(rng.sample(range(len(types)), rng.randint(1, len(types))))
            if kind in "EI" and any(types[i].startswith(("enum", "set", "text")) for i in numbers):
                continue  # The set operations give these another type.
            chosen = [f"c{i}" for i in numbers]
            group = [f"c{i}" for i in rng.sample(range(len(types)), rng.randint(1, min(3, len(types))))] if kind == "G" else []
            selected = ",".join(chosen)
            sql = {
                "G": f"SELECT {selected}, COUNT(*) FROM m GROUP BY {','.join(group)}",
                "D": f"SELECT DISTINCT {selected} FROM m",
                "E": f"SELECT {selected} FROM m EXCEPT SELECT {selected} FROM m",
                "I": f"SELECT {selected} FROM m INTERSECT SELECT {selected} FROM m",
            }[kind]
            answer = connection.query(sql)
            infos = table_infos(connection)
            if answer.error or len(infos) != 1:
                continue
            info = infos[0]
            last = info.get("record_format", info.get("row_limit_estimate", ""))
            lines.append("\t".join([kind, engine, str(size), selected, ",".join(group), *(str(info[k]) for k in KEYS), str(last)]))
    connection.run("DROP TABLE m")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

"""Records how a MySQL server lays out tables, as cases for the tests of crate `handler`.

Usage: table_cases.py OUTPUT PREFIX...   (PREFIX runs a command where the server is, e.g. docker exec CONTAINER; see mysql_connection.py too)

Lines of a table, whose columns are c0, c1, …: `C`, the types; `K`, the keys; `M`, the flags of each column in a result set; `L`, the
key_len of a scan of each key, by its name; `R` for each row, the values that were stored ('NULL', or text), and the bytes of the record in
the data file. The columns are of MyISAM with fixed rows, where that file has the records as they are, the keys of InnoDB.
"""

import random
import subprocess
import sys

from mysql_connection import Connection

VALUES = {
    "tinyint": ["1", "-1", "100"], "smallint unsigned": ["1", "65535"], "mediumint": ["-5", "70000"], "int": ["7", "-70000"],
    "bigint": ["1", "-9223372036854775808"], "float": ["1.5"], "double": ["-2.25"], "decimal(9,3)": ["12.5", "-1"],
    "year": ["2001"], "date": ["2024-02-29"], "time(3)": ["10:11:12.5"], "datetime": ["2024-02-29 10:11:12"], "timestamp(2)": ["2024-02-29 10:11:12"],
    "char(3) character set latin1": ["a", "xyz"], "char(4) character set utf8mb4": ["ä", "abcd"], "binary(3)": ["ab"],
    "varchar(5) character set utf8mb4": ["", "äb"], "varchar(300) character set latin1": ["abc"], "varbinary(6)": ["q"],
    "bit(1)": ["1"], "bit(5)": ["!"], "bit(8)": ["z"], "bit(13)": ["ab", "1"], "enum('a','b')": ["b"], "set('a','b','c')": ["a,c"],
}  # fmt: skip
SEED = 1


def random_keys(rng: random.Random, columns: list[str]) -> list[str]:
    """Up to three keys of these columns, some with prefixes."""
    keys = []
    for number in range(rng.randrange(4)):
        parts = []
        for i in rng.sample(range(len(columns)), min(len(columns), rng.randint(1, 3))):
            prefix = "(2)" if "char" in columns[i] and rng.random() < 0.4 else ""
            parts.append(f"c{i}{prefix}{rng.choice(['', '', ' DESC'])}")
        kind = "PRIMARY" if number == 0 and rng.random() < 0.6 else rng.choice([f"UNIQUE k{number}", f"KEY k{number}"])
        keys.append(f"{kind} {','.join(parts)}")
    return keys


def key_sql(key: str) -> str:
    """The key in CREATE TABLE."""
    kind, rest = key.split(" ", 1)
    if kind == "PRIMARY":
        return f"PRIMARY KEY({rest})"
    name, parts = rest.split(" ", 1)
    return f"{'UNIQUE ' if kind == 'UNIQUE' else ''}KEY {name}({parts})"


def lines_for(connection: Connection, prefix: list[str], rng: random.Random) -> list[str]:
    """One table."""
    types = [rng.choice(list(VALUES)) for _ in range(rng.randint(1, 11))]
    columns = [t + rng.choice([" not null", "", ""]) for t in types]
    keys = random_keys(rng, types)
    created = ",".join(f"c{i} {t}" for i, t in enumerate(columns))
    tables = {"k": f"{','.join([created, *map(key_sql, keys)])}) ENGINE=InnoDB", "r": f"{created}) ENGINE=MyISAM ROW_FORMAT=FIXED"}
    for name, sql in tables.items():
        connection.run(f"DROP TABLE IF EXISTS {name}", f"CREATE TABLE {name}({sql} CHARSET=utf8mb4")
    metadata = [packet[-5:-3].hex() for packet in connection.query("SELECT * FROM k").columns]
    lengths = []
    for key in keys:
        name = "PRIMARY" if key.startswith("PRIMARY") else key.split(" ")[1]
        plan = connection.values(f"EXPLAIN FORMAT=TRADITIONAL SELECT COUNT(*) FROM k FORCE INDEX(`{name}`)")[0]
        lengths.append(f"{name}={(plan[7] or b'').decode()}")
    rows = []
    for _ in range(4):
        values = [None if not_null.endswith(t) and rng.random() < 0.3 else rng.choice(VALUES[t]) for t, not_null in zip(types, columns)]
        connection.run(f"INSERT INTO r VALUES({','.join('NULL' if v is None else repr(v) for v in values)})")
        rows.append("|".join("NULL" if v is None else v for v in values))
    connection.run("FLUSH TABLES r")
    data = subprocess.run([*prefix, "cat", "/var/lib/mysql/core/r.MYD"], capture_output=True, check=True).stdout
    size = len(data) // len(rows)
    out = ["\t".join(["C", *columns]), "\t".join(["K", *keys]), "\t".join(["M", *metadata]), "\t".join(["L", *lengths])]
    return out + ["\t".join(["R", row, data[i * size:(i + 1) * size].hex()]) for i, row in enumerate(rows)]


def main() -> None:
    """A fixed number of random tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0", "SET time_zone='+01:00'")
    lines = [line for _ in range(150) for line in lines_for(connection, sys.argv[2:], rng)]
    connection.run("DROP TABLE k, r")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

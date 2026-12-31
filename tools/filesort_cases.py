"""Sorts random tables with a MySQL server, as cases for the tests of crate `filesort`.

Usage: filesort_cases.py OUTPUT   (the server: see mysql_connection.py)

`T`: the number of rows, the seed and the types of the columns c0, c1, … of a MEMORY table. c0 is the number of the row, the others have values from
VALUES (here and in the test the same), chosen by a generator that begins with the seed. `S`: a sort: `F` for SELECT … ORDER BY, which sorts rows,
or `U` for UPDATE … ORDER BY, which sorts positions; sort_buffer_size, max_sort_length; LIMIT or `-`; the columns that are read; those of ORDER BY, with
`-` behind the ones that descend; the estimated number of rows. Then what the optimizer trace says of the way: key_size, row_size, max_rows_per_buffer,
num_initial_chunks_spilled_to_disk, peak_memory_used, sort_algorithm, unpacked_addon_fields and sort_mode, and why there is no priority queue. Then
the increase of Sort_merge_passes, Sort_rows and Created_tmp_files, a number made of the order of all rows, and the first 40 of them.
"""

import json
import random
import sys

from mysql_connection import Connection

VALUES = {
    "int": "NULL -9 -1 0 1 2 3 70000", "bigint unsigned": "NULL 0 1 2 18446744073709551615 77", "smallint": "NULL -5 0 5 6",
    "decimal(9,3)": "NULL -1.5 0 0.125 1 200.75", "double": "NULL -1.5 -0.25 0 0.25 1e100", "float": "NULL -1.5 0 2.5",
    "date": "NULL 2023-12-31 2024-01-01 2024-02-29", "time(3)": "NULL -01:00:00 00:00:01 10:11:12.500", "datetime": "NULL 2024-01-01 2024-02-29",
    "varchar(20) character set utf8mb4": "NULL a A ä b ab ß abcdefghijklmnopqrst zz", "char(6) character set utf8mb4": "NULL a A b ä zz abcdef",
    "varchar(20) character set latin1": "NULL a A b ab zz abcdefghijklmnopqrst", "char(6) character set latin1": "NULL a A b ab zz abcdef",
    "varchar(200) character set utf8mb4 collate utf8mb4_bin": "NULL a A b ab " + "x" * 90 + " " + "ä" * 60, "varbinary(9)": "NULL a A abc abd",
    "varchar(12) character set utf8mb4 collate utf8mb4_general_ci": "NULL a A ä b abcdefghijkl", "enum('x','a','z')": "NULL x a z", "year": "NULL 1999 2024",
    "timestamp": "NULL 2024-01-01 2024-02-29",
}  # fmt: skip
SEED = 11
TABLES = 70
SORTS = 9


class Generator:
    """Chooses the values of a table."""

    def __init__(self, seed: int) -> None:
        self.state = seed

    def next(self, below: int) -> int:
        """A number less than `below`."""
        self.state = (self.state * 1103515245 + 12345) % 2**32
        return (self.state >> 16) % below


def order_number(rows: list[int]) -> int:
    """A number for the order of rows."""
    number = 1
    for row in rows:
        number = (number * 31 + row) % 1000000007
    return number


def summary(connection: Connection) -> list[str]:
    """What the trace of the last statement says of its sort, or nothing if there was none."""
    trace = json.loads((connection.values("SELECT trace FROM information_schema.optimizer_trace")[0][0] or b"").decode())
    found: list[dict] = []

    def search(node: object) -> None:
        if isinstance(node, dict):
            if "filesort_summary" in node:
                found.append(node)
            for child in node.values():
                search(child)
        elif isinstance(node, list):
            for child in node:
                search(child)

    search(trace)
    if not found:  # The server knows of no more than one row.
        return []
    assert len(found) == 1, found
    of_sort, of_queue = found[0]["filesort_summary"], found[0]["filesort_priority_queue_optimization"]
    names = ("key_size row_size max_rows_per_buffer num_initial_chunks_spilled_to_disk peak_memory_used sort_algorithm unpacked_addon_fields sort_mode").split()
    queue = "chosen" if of_queue.get("chosen") else of_queue.get("cause", "")
    return [str(of_sort["num_rows_estimate"]), *(str(of_sort.get(name, "")) for name in names), queue]


def counters(connection: Connection) -> list[int]:
    """Sort_merge_passes, Sort_rows, Created_tmp_files."""
    names = ("Sort_merge_passes", "Sort_rows", "Created_tmp_files")
    return [int(connection.values(f"SHOW STATUS LIKE '{name}'")[0][1] or 0) for name in names]


def make_table(connection: Connection, rng: random.Random, number: int) -> tuple[list[str], str]:
    """A table and its line."""
    count = [1, 2, 15, 16, 17, 40, 100, 101, 150, 600, 3000][number % 11] if number < 22 else rng.randint(3, 12000)
    seed = rng.randint(1, 10**9)
    types = rng.sample(list(VALUES), rng.randint(2, 6))
    columns = ",".join(f"c{i + 1} {t} NULL" for i, t in enumerate(types))
    connection.run("SET timestamp=1709200000", "DROP TABLE IF EXISTS s", f"CREATE TABLE s(c0 INT NOT NULL,{columns}, seq INT) ENGINE=MEMORY")
    generator = Generator(seed)
    rows = []
    for row in range(count):
        texts = [VALUES[t].split(" ") for t in types]
        values = [t[generator.next(len(t))] for t in texts]
        rows.append(f"({row},{','.join('NULL' if v == 'NULL' else repr(v) for v in values)},NULL)")
    for start in range(0, count, 1000):
        connection.run(f"INSERT INTO s VALUES {','.join(rows[start:start + 1000])}")
    return types, "\t".join(["T", str(count), str(seed), *types])


def sort(connection: Connection, rng: random.Random, types: list[str]) -> str:
    """A sort of the table."""
    is_update = rng.random() < 0.3
    memory = rng.choice([32768, 32768, 65536, 262144])
    max_sort_length = rng.choice([1024, 1024, 8])
    limit = rng.choice(["-", "-", "0", "1", "3", "10", "100", "700"])
    keys = [f"c{i}{rng.choice(['', '-'])}" for i in rng.sample(range(1, len(types) + 1), rng.randint(1, min(3, len(types))))]
    others = [f"c{i}" for i in range(1, len(types) + 1) if rng.random() < 0.5]
    connection.run(f"SET sort_buffer_size={memory}, max_sort_length={max_sort_length}")
    order = ",".join(k.replace("-", " DESC") for k in keys)
    tail = f"ORDER BY {order}{'' if limit == '-' else f' LIMIT {limit}'}"
    rows = []
    before = counters(connection)
    if is_update:
        connection.run("UPDATE s SET seq=NULL", "SET @n=0")
        before = counters(connection)
        connection.run(f"UPDATE s SET seq=(@n:=@n+1) {tail}")
    else:
        rows = [int(row[0] or 0) for row in connection.values(f"SELECT {','.join(['c0', *others])} FROM s {tail}")]
    way = summary(connection) if limit != "0" else []
    if not way:
        return ""
    grown = [str(b - a) for a, b in zip(before, counters(connection))]
    if is_update:
        connection.run("SET sort_buffer_size=1000000")
        rows = [int(row[0] or 0) for row in connection.values("SELECT c0 FROM s WHERE seq IS NOT NULL ORDER BY seq")]
    read = sorted({"c0", *others, *(k.rstrip("-") for k in keys)}, key=lambda c: int(c[1:]))
    first = ",".join(map(str, rows[:40]))
    head = ["S", "U" if is_update else "F", str(memory), str(max_sort_length), limit, ",".join(read), ",".join(keys)]
    return "\t".join([*head, *way, *grown, str(order_number(rows)), first])


def main() -> None:
    """All tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0", "SET time_zone='+01:00'")
    connection.run("SET optimizer_trace='enabled=on', optimizer_trace_max_mem_size=1000000, max_heap_table_size=100000000")
    lines = []
    for number in range(TABLES):
        types, line = make_table(connection, rng, number)
        lines.append(line)
        lines.extend(line for line in (sort(connection, rng, types) for _ in range(SORTS)) if line)
    connection.run("DROP TABLE s")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

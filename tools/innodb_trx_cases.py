"""Makes `crates/innodb/tests/data/trx.tsv`: what three sessions of a real MySQL see of each other's transactions.

Statements are drawn at random; where one would wait for a lock it fails after a second. A fourth session holds a
snapshot, so that purge leaves everything where it is. One statement in a line: case, session, statement, arguments, result.
"""

import random
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from mysql_connection import Connection, text_values

LEVELS = ["READ UNCOMMITTED", "READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"]
ERRORS = {"1062": "DUPLICATE", "1205": "TIMEOUT", "1213": "DEADLOCK", "3572": "NOWAIT"}
LOCKS = {
    "plain": "",
    "share": " FOR SHARE NOWAIT",
    "update": " FOR UPDATE NOWAIT",
    "skip": " FOR UPDATE SKIP LOCKED",
}


def statement(name: str, args: list[int | str], table: str) -> str:
    """The SQL of a statement."""
    if name == "begin":
        return f"COMMIT; SET SESSION TRANSACTION ISOLATION LEVEL {LEVELS[int(args[0])]}; BEGIN"
    if name in ("select", "select_a"):
        index, column = ("PRIMARY", "k") if name == "select" else ("a", "a")
        return (f"SELECT k, a FROM {table} FORCE INDEX ({index}) WHERE {column} BETWEEN {args[0]} AND {args[1]} "
                f"ORDER BY {column}{LOCKS[str(args[2])]}")
    if name == "insert":
        return f"INSERT INTO {table} VALUES ({args[0]}, {args[1]}, '')"
    if name == "update":
        return f"UPDATE {table} FORCE INDEX (PRIMARY) SET a = a + {args[2]} WHERE k BETWEEN {args[0]} AND {args[1]}"
    if name == "delete":
        return f"DELETE FROM {table} WHERE k BETWEEN {args[0]} AND {args[1]}"
    return name


def draw(rng: random.Random, begun: bool) -> tuple[str, list[int | str]]:
    """A statement at random."""
    key = rng.randrange(5, 110, rng.choice([1, 5]))
    end = key + rng.choice([0, 0, 0, 12, 25])
    kind = rng.random()
    if not begun or kind < 0.04:
        return "begin", [rng.choice([0, 1, 1, 2, 2, 2, 3])]
    if kind < 0.12:
        return rng.choice(["COMMIT", "COMMIT", "ROLLBACK"]), []
    if kind < 0.17:
        return rng.choice(["SAVEPOINT s", "ROLLBACK TO s"]), []
    if kind < 0.62:
        name = rng.choice(["select", "select", "select_a"])
        if name == "select_a":
            key, end = key // 10, end // 10
        return name, [key, end, rng.choice(["plain", "plain", "share", "update", "update", "skip"])]
    if kind < 0.75:
        return "insert", [key, rng.randrange(12)]
    if kind < 0.9:
        return "update", [key, end, rng.choice([1, 5, 20])]
    return "delete", [key, end]


def run_case(number: int) -> list[str]:
    """One case: a table, and statements of three sessions."""
    rng = random.Random(number)
    table = f"innodb_trx.t{number}"
    unique = number % 4 == 3
    sessions = [Connection() for _ in range(4)]
    key = "UNIQUE KEY (a)" if unique else "KEY (a)"
    holder = sessions[3]
    holder.run(
        f"DROP TABLE IF EXISTS {table}",
        f"CREATE TABLE {table} (k INT PRIMARY KEY, a INT NOT NULL, b LONGBLOB, {key})",
        *(f"INSERT INTO {table} VALUES ({k}, {k // 10 if unique else k // 20}, '')" for k in range(10, 101, 10)),
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
    )
    lines = [f"{number}\t-\tnew\t{int(unique)}\t"]
    begun = [False] * 3
    has_savepoint = [False] * 3
    for session in sessions[:3]:
        session.run("SET SESSION innodb_lock_wait_timeout = 1")
    for _ in range(28):
        who = rng.randrange(3)
        name, args = draw(rng, begun[who])
        if name == "ROLLBACK TO s" and not has_savepoint[who]:
            continue
        for sql in statement(name, args, table).split("; "):
            result = sessions[who].query(sql)
        if name == "begin":
            begun[who], has_savepoint[who] = True, False
        elif name in ("COMMIT", "ROLLBACK"):
            begun[who] = False
        elif name == "SAVEPOINT s":
            has_savepoint[who] = True
        if result.error:
            shown = ERRORS[result.error.split(" ", maxsplit=1)[0]]
        else:
            shown = " ".join(b":".join(value or b"" for value in text_values(row)).decode() for row in result.rows)
        lines.append(f"{number}\t{who}\t{name}\t{','.join(str(arg) for arg in args)}\t{shown}")
    for session in sessions[:3]:
        session.run("ROLLBACK")
    holder.run("COMMIT", f"DROP TABLE {table}")
    return lines


def main() -> None:
    """Writes the cases."""
    first, count = (int(arg) for arg in sys.argv[1:3]) if len(sys.argv) > 2 else (0, 80)
    Connection().run("CREATE DATABASE IF NOT EXISTS innodb_trx")
    with ThreadPoolExecutor(12) as pool:
        cases = list(pool.map(run_case, range(first, first + count)))
    Connection().run("DROP DATABASE innodb_trx")
    target = Path(__file__).parent.parent / "crates/innodb/tests/data/trx.tsv"
    if len(sys.argv) > 3:
        target = Path(sys.argv[3])
    target.write_text("".join(line + "\n" for case in cases for line in case), encoding="utf-8")


if __name__ == "__main__":
    main()

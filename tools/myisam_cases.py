"""Runs random operations on MyISAM tables of a MySQL server, as cases for the tests of crate `myisam`.

Usage: myisam_cases.py OUTPUT PREFIX...   (PREFIX runs a command where the server is, e.g. docker exec -i CONTAINER)

The lines are those of heap_cases.py, and before `H` `O`: PACK_KEYS or CHECKSUM of the table. At the end of a table stands `M`, and after
OPTIMIZE TABLE `N`: the CRC32 of its .MYD and of its .MYI, in which zeros stand for what belongs to the process, the opening and the moment, and
for what is behind the keys of a page.
"""

import random
import subprocess
import sys
import zlib

from heap_cases import VALUES, Case
from mysql_connection import Connection

LONG = {
    "text character set latin1": "a A abc prefix prefixed " + "b" * 90 + " " + "c" * 700,
    "blob": "a b abc " + "x" * 31 + " " + "y" * 4000,
    "tinytext character set utf8mb4": "a ä äöü abcd " + "ab" * 50,
    "char(40) character set latin1": "a abc prefix prefixed prefixes " + "z" * 40,
    "varchar(60) character set latin1": "a abc prefix prefixed prefixes prefab " + "q" * 60,
    "varchar(200) character set utf8mb4 collate utf8mb4_bin": "a ä aä abc " + "ab" * 100,
    "decimal(20,4)": "-1.5 0 123456789012.5 3.25",
}
SEED = 11
TABLES = 50
OPERATIONS = 300


def checksum_of_index(content: bytes) -> int:
    """The CRC32 of a .MYI without what no two have in common."""
    file = bytearray(content)
    version = 124 + 8 * (file[18] + file[21]) + 8
    for start, end in ((108, 116), (120, 124), (version, version + 4), (version + 12, version + 36)):
        file[start:end] = bytes(end - start)
    base = version + 44 + 4 * int.from_bytes(file[14:16], "big")
    for page in range(int.from_bytes(file[base:base + 8], "big"), len(file), 1024):
        used = int.from_bytes(file[page:page + 2], "big") & 32767
        # A free page begins with the place of the next one.
        kept = used if 2 <= used <= 1024 else 8
        file[page + kept:page + 1024] = bytes(1024 - kept)
    return zlib.crc32(file)


class MyisamCase(Case):
    """A table of MyISAM."""

    engine = "MYISAM"
    algorithms = ["BTREE"]
    auto_keys = ["KEY a c1 USING BTREE", "UNIQUE a c1 USING BTREE"]
    values = VALUES | LONG
    operations = OPERATIONS

    def options(self) -> str:
        """Now and then packed keys and checksums of the rows."""
        chosen = self.rng.choice([[], [], ["pack_keys"], ["checksum"], ["pack_keys", "checksum"]])
        self.lines.insert(-1, f"O\t{' '.join(chosen)}")
        return " ".join(f"{name}=1" for name in chosen)

    def part(self, column: int) -> str:
        """A blob is in a key with its beginning only, and no key is so long that it has longer pages."""
        if "text" in self.types[column] or "blob" in self.types[column]:
            return f"c{column}({self.rng.choice([1, 3, 10])})"
        if "(200)" in self.types[column] or "(300)" in self.types[column]:
            return f"c{column}({self.rng.choice([2, 30])})"
        return super().part(column)

    def files(self, prefix: list[str]) -> list[str]:
        """`M` after everything else, and `N` after OPTIMIZE TABLE."""
        lines = [*self.run(), self.checksums("M", prefix)]
        self.connection.values("OPTIMIZE TABLE t")
        return [*lines, self.checksums("N", prefix)]

    def checksums(self, letter: str, prefix: list[str]) -> str:
        """The line of the two files as they are now."""
        self.connection.run("FLUSH TABLES t")
        directory = (self.connection.values("SELECT @@datadir")[0][0] or b"").decode()
        read = [subprocess.run([*prefix, "cat", f"{directory}core/t.{kind}"], capture_output=True, check=True).stdout for kind in ("MYD", "MYI")]
        return f"{letter}\t{zlib.crc32(read[0])} {checksum_of_index(read[1])}"


def main() -> None:
    """All tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0", "SET time_zone='+01:00'")
    connection.run("SET information_schema_stats_expiry=0")
    lines = [line for _ in range(TABLES) for line in MyisamCase(connection, rng).files(sys.argv[2:])]
    connection.run("DROP TABLE t")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()

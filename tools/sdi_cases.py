#!/usr/bin/env python3
"""Writes the SDI that MySQL makes for the tables of a file of CREATE TABLE statements, one in a line: a file of crates/dd/tests.

Usage: sdi_cases.py STATEMENTS OUTPUT DATADIR IBD2SDI_COMMAND -- MYSQL_CLIENT_COMMAND...
DATADIR is the server's data directory as IBD2SDI_COMMAND (one word or more, quoted) sees it. The tables are made in the database `sdi`.
A line of OUTPUT is the name of the table and its SDI as it is stored. A statement that fails ends the run.
"""
import json
import re
import shlex
import subprocess
import sys


def filename(name):
    """`tablename_to_filename`, for the letters that the file of statements has."""
    return re.sub(r"[^A-Za-z0-9_]", lambda m: {"ä": "@0k"}.get(m[0], f"@{ord(m[0]):04x}"), name)


def main():
    """Makes the tables and reads their files."""
    split = sys.argv.index("--")
    statements, output, datadir, ibd2sdi = sys.argv[1:split]
    mysql = sys.argv[split + 1:]
    with open(statements, encoding="utf-8") as file:
        creates = [line for line in file.read().splitlines() if line]
    sql = "DROP DATABASE IF EXISTS sdi;\nCREATE DATABASE sdi;\nUSE sdi;\nSET NAMES utf8mb4;\n" + "\n".join(creates)
    subprocess.run(mysql, input=sql.encode(), check=True)
    names = [re.sub(r"^CREATE TABLE (`(?:[^`]|``)+`|\w+).*", r"\1", create) for create in creates]
    # Without this the file has not got its pages yet. The system tablespace cannot be exported, and comes with a change of a setting.
    flush = "USE sdi;\nSET NAMES utf8mb4;\n" + "".join(f"FLUSH TABLES {name} FOR EXPORT;\nUNLOCK TABLES;\n" for name in names)
    subprocess.run([*mysql, "--force"], input=flush.encode(), stderr=subprocess.DEVNULL, check=False)
    with open(output, "w", encoding="utf-8") as out:
        for create, quoted in zip(creates, names):
            name = quoted[1:-1].replace("``", "`") if quoted[0] == "`" else quoted
            where = f"{datadir}/sdi/{filename(name)}"
            if "TABLESPACE=innodb_system" in create:
                where = f"{datadir}/ibdata1"
            elif "PARTITION BY" in create:
                where += "#p#p0" + ("#sp#p0sp0" if "SUBPARTITION" in create else "")
            text = subprocess.run([*shlex.split(ibd2sdi), "--skip-pretty", "--type=1", where + ".ibd" * ("ibdata1" not in where)],
                                  stdout=subprocess.PIPE, check=True).stdout.decode()
            # The program prints what is stored, between lines of its own.
            objects = re.findall(r'^\s*(\{"mysqld_version_id".*\})\s*$', text, flags=re.M)
            stored = [o for o in objects if json.loads(o)["dd_object"]["name"] == name]
            print(name, *stored, sep="\t", file=out)
            if len(stored) != 1:
                sys.exit(f"{len(stored)} objects for {name}")
    print(f"{len(creates)} tables")


if __name__ == "__main__":
    main()

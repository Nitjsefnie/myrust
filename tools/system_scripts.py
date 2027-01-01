#!/usr/bin/env python3
"""Copies the scripts that `--initialize` runs.

usage: system_scripts.py MYSQL_SOURCE

Output: crates/sql/src/scripts/*.sql, the files of scripts/ as they are, and those of scripts/sys_schema in one, in the order of its
CMakeLists.txt.
"""

import pathlib
import re
import sys

OUT = pathlib.Path(__file__).resolve().parent.parent / 'crates' / 'sql' / 'src' / 'scripts'
SCRIPTS = ['mysql_system_tables', 'mysql_system_tables_data', 'fill_help_tables', 'mysql_system_users']


def sys_schema(directory):
    """`ALL_SYS_SCHEMA.sql`, as run_gensysschema.cmake makes it."""
    rules = (directory / 'CMakeLists.txt').read_text(encoding='utf-8')
    sources = re.search(r'SET\(SYS_SCHEMA_SOURCES(.*?)\)', rules, flags=re.S)
    assert sources
    return b''.join((directory / name).read_bytes() for name in sources.group(1).split())


def main():
    """All of them."""
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    scripts = pathlib.Path(sys.argv[1]) / 'scripts'
    OUT.mkdir(exist_ok=True)
    for name in SCRIPTS:
        (OUT / f'{name}.sql').write_bytes((scripts / f'{name}.sql').read_bytes())
    (OUT / 'sys_schema.sql').write_bytes(sys_schema(scripts / 'sys_schema'))


if __name__ == '__main__':
    main()

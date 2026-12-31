#!/usr/bin/env python3
"""Makes crates/dd/src/tables/definitions.rs: the tables of MySQL's data dictionary, as the classes of sql/dd/impl/tables and
InnoDB (innobase_ddse_dict_init) define them.

Usage: dd_tables.py MYSQL_SOURCE_DIR
"""
import pathlib
import re
import sys

HEAD = """// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/tables/*.cc, storage/innobase/handler/ha_innodb.cc (innobase_ddse_dict_init).
// Made by tools/dd_tables.py: do not edit.

use super::{TableDef, TableType::*};
"""
COLLATIONS = {
    "my_charset_utf8mb3_general_ci": "utf8mb3_general_ci",
    "my_charset_utf8mb3_tolower_ci": "utf8mb3_tolower_ci",
    "my_charset_utf8mb3_bin": "utf8mb3_bin",
}
# As it depends on lower_case_table_names
FS_COLLATION = "{fs_name_collation}"
LITERAL = re.compile(r'"((?:[^"\\]|\\.)*)"')
CALL = re.compile(r"(?:m_target_def\.|def->)add_(\w+)\(")


def strip_comments(text):
    """The text without comments, which no string has, and with its continued lines joined."""
    return re.sub(r"/\*.*?\*/|//[^\n]*|\\\n", "", text, flags=re.S)


def search(pattern, text):
    """The first group of what has to be there."""
    match = re.search(pattern, text, re.S)
    if not match:
        sys.exit(f"not found: {pattern}")
    return match[1]


def arguments(text, start):
    """The arguments of a call whose bracket has just been opened at `start`."""
    args, depth, begin, at = [], 0, start, start
    while True:
        literal = LITERAL.match(text, at)
        if literal:
            at = literal.end()
            continue
        c = text[at]
        if c == ")" and depth == 0:
            return args + [text[begin:at].strip()]
        if c == "," and depth == 0:
            args.append(text[begin:at].strip())
            begin = at + 1
        depth += {"(": 1, ")": -1}.get(c, 0)
        at += 1


class Reader:
    """Evaluates the strings of one source file."""

    def __init__(self, source, text, header, names):
        self.header = header
        self.text = text
        self.names = names
        modes = search(r"sql_mode_names\[\] = \{(.*?)nullptr", source)
        self.sql_modes = ",".join(f"'{m}'" for m in LITERAL.findall(modes))

    def collation(self, expression):
        """The name of the collation that a function like name_collation() returns."""
        if "fs_name_collation" in expression:
            return FS_COLLATION
        if "Object_table_definition_impl::name_collation" in re.sub(r"\s", "", expression):
            return "utf8mb3_bin"
        body = search(r"name_collation\(\)[^;{]*\{\s*return ([^;]*);", self.text)
        return COLLATIONS.get(body.strip("&")) or self.collation(body)

    def string(self, expression):
        """The value of a concatenation."""
        out = ""
        for part in re.finditer(LITERAL.pattern + r"|String_type\(\s*([^\"]*?->m_coll_name)\s*\)|(\w+)\.c_str\(\)", expression):
            if part[2]:
                out += self.collation(part[2])
            elif part[3]:
                out += self.names[part[3]]
            else:
                out += part[1].encode().decode("unicode_escape")
        return out

    def table(self, text):
        """Name, and lists of fields, indexes, foreign keys and statements."""
        fields, lists = {}, {"field": [], "index": [], "foreign_key": [], "populate_statement": []}
        for call in CALL.finditer(text):
            kind, args = call[1], arguments(text, call.end())
            if kind == "populate_statement":
                lists[kind].append(self.string(args[0]))
            elif kind == "sql_mode_field":
                fields[args[0]] = self.string(args[1]), f"sql_mode SET({self.sql_modes}) NOT NULL"
            elif kind == "field":
                fields[args[0]] = self.string(args[1]), self.string(args[2])
            else:
                lists[kind].append((self.string(args[1]), self.string(args[2])))
        # The enumeration of the class has the order of the fields.
        order = re.search(r"enum_fields \{(.*?)\}", self.header, re.S)
        order = re.findall(r"FIELD_\w+", order[1]) if order else sorted(fields, key=int)
        lists["field"] = [fields.pop(name) for name in order if name in fields]
        return [self.string(search(r"set_table_name\((.*?)\)", text)), *lists.values()]


def rust(value):
    """A Rust literal."""
    if isinstance(value, tuple):
        return f"({', '.join(map(rust, value))})"
    escaped = value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return f'"{escaped}"'


def main():
    """Reads the registry for the order, and each class."""
    root = pathlib.Path(sys.argv[1])
    tables = root / "sql/dd/impl/tables"
    source = strip_comments((root / "sql/sys_vars.cc").read_text())
    engine = strip_comments((root / "storage/innobase/handler/ha_innodb.cc").read_text())
    engine = engine[engine.index("dd::Object_table *innodb_dynamic_metadata ="):]
    engine = engine[:engine.index("tables->push_back(innodb_dynamic_metadata)")]
    names = {"db_field": "database_name VARCHAR(64) NOT NULL", "table_field": "table_name VARCHAR(199) NOT NULL"}
    registry = strip_comments((root / "sql/dd/impl/system_registry.cc").read_text())
    found = []

    def read(name, kind):
        header = tables / (name.lower() + ".h")
        for path in (header.with_suffix(".cc"), header):
            if path.exists():
                text = strip_comments(path.read_text())
                found.append((kind, Reader(source, text, strip_comments(header.read_text()), {}).table(text)))
                return

    read("DD_properties", "Inert")
    for part in engine.split("dd::Object_table *")[1:]:
        kind = "DdsePrivate" if "set_hidden(true)" in part else "DdseProtected"
        found.append((kind, Reader(source, "", "", names).table(part)))
    for name, kind in re.findall(r"register_table<(?:dd::tables::)?(\w+)>\((core|second)\)", registry):
        read(name, kind.capitalize())
    out = [HEAD, f"pub static TABLES: [TableDef; {len(found)}] = ["]
    for kind, (name, *lists) in found:
        out.append(f"    TableDef {{\n        name: {rust(name)},\n        table_type: {kind},")
        for key, values in zip(("fields", "indexes", "foreign_keys", "populate"), lists):
            out.append(f"        {key}: &[" + "".join(f"\n            {rust(v)}," for v in values) + ("\n        ]," if values else "],"))
        out.append("    },")
    out.append("];\n")
    target = pathlib.Path(__file__).parent.parent / "crates/dd/src/tables/definitions.rs"
    target.write_text("\n".join(out))


main()

#!/usr/bin/env python3
"""Writes the definitions of the tables that show the state of the server.

usage: state_tables.py MYSQL_SOURCE

Output, in crates/perfschema/src: pfs_tables.tsv, the tables of performance_schema (name, `PFS_engine_table_share::m_acl`,
definition), from the `Plugin_table` of storage/perfschema/table_*.cc; schema_tables.tsv, a line for each
`ST_FIELD_INFO` of the tables of information_schema that are no views on the dictionary: the table, the name, the
length, the type, the flags and the old name; and in crates/ha_innodb/src innodb_metrics.tsv, `innodb_counter_info` of
storage/innobase/srv/srv0mon.cc: the name, the module, the types and what it counts.
"""

import os
import re
import sys

CRATES = os.path.join(os.path.dirname(__file__), '..', 'crates')
LITERAL = re.compile(r'"((?:[^"\\]|\\.)*)"')
# One between arguments, not in a text
COMMA = re.compile(r',(?=(?:[^"]*"[^"]*")*[^"]*$)')
# The constants that lengths are written with.
LENGTHS = {
    'NAME_LEN': 192, 'NAME_CHAR_LEN': 64, 'USERNAME_CHAR_LENGTH': 32, 'HOST_AND_PORT_LENGTH': 261, 'FN_REFLEN': 512,
    'GRANTEE_MAX_CHAR_LENGTH': 292, 'PROCESS_LIST_INFO_WIDTH': 65535, 'MY_CS_NAME_SIZE': 32,
    'MAX_FIELD_VARCHARLENGTH': 65535, 'COLUMN_COMMENT_MAXLEN': 1024, 'GENERATED_COLUMN_EXPRESSION_MAXLEN': 65532,
    'INDEX_COMMENT_MAXLEN': 1024, 'TIME_I_S_DECIMAL_SIZE': 905, 'MY_INT64_NUM_DECIMAL_DIGITS': 21,
    'MY_INT32_NUM_DECIMAL_DIGITS': 11, 'MAX_FLOAT_STR_LENGTH': 12, 'MAX_FULL_NAME_LEN': 654,
    'MAX_FIELD_BLOBLENGTH': 2 ** 32 - 1, 'TRX_QUE_STATE_STR_MAX_LEN': 12, 'TRX_I_S_LOCK_ID_MAX_LEN': 125, 'TRX_I_S_TRX_QUERY_MAX_LEN': 1024,
    'TRX_I_S_TRX_OP_STATE_MAX_LEN': 64, 'TRX_I_S_TRX_ISOLATION_LEVEL_MAX_LEN': 16,
    'TRX_I_S_TRX_FK_ERROR_MAX_LEN': 256, 'FTS_MAX_WORD_LEN': 336, 'OS_FILE_MAX_PATH': 4000,
}
FLAGS = {'MY_I_S_MAYBE_NULL': 1, 'MY_I_S_UNSIGNED': 2, 'false': 0, 'true': 1}
# The tables that a file of the server fills, with what it calls their fields.
SERVER_FILES = ('sql/sql_show.cc', 'sql/sql_profile.cc', 'sql/opt_trace2server.cc')


def read(path):
    """The text of a file without its comments."""
    with open(path, encoding='utf-8') as file:
        text = file.read()
    text = re.sub(r'/\*.*?\*/', '', text, flags=re.S)
    return re.sub(r'//[^"\n]*$', '', text, flags=re.M)


def number(text, names):
    """The value of an expression of numbers and the constants above."""
    total = 0
    for term in text.replace('|', '+').split('+'):
        product = 1
        for factor in term.split('*'):
            factor = factor.strip()
            product *= names[factor] if factor in names else int(factor)
        total += product
    return total


def unquote(text):
    """A text of adjacent literals."""
    return ''.join(part.encode().decode('unicode_escape') for part in LITERAL.findall(text))


def performance_schema(source):
    """Name, privileges and definition of each table."""
    directory = os.path.join(source, 'storage', 'perfschema')
    for file in sorted(os.listdir(directory)):
        if not re.fullmatch(r'table_\w+\.cc', file):
            continue
        text = read(os.path.join(directory, file))
        acls = dict(re.findall(r'PFS_engine_table_share\s+(\w+)::\w+\s*=?\s*\{\s*&pfs_(\w+?)_acl', text))
        for table, body in re.findall(r'Plugin_table\s+(\w+)::\w+[({](.*?)[)}];', text, flags=re.S):
            _, name, definition = [unquote(part) for part in COMMA.split(body)[:3]]
            yield name, acls[table], ' '.join(definition.split())
    redo = read(os.path.join(source, 'storage', 'innobase', 'log', 'log0pfs.cc'))
    definition = re.search(r'm_table_definition =(.*?);', redo, flags=re.S)
    assert definition
    yield 'innodb_redo_log_files', 'readonly', ' '.join(unquote(definition.group(1)).split())


def fields(body):
    """The `ST_FIELD_INFO` of a list."""
    for entry in re.findall(r'\{(.*?)\}', body, flags=re.S):
        entry = re.sub(r'STRUCT_FLD\(\w+,(.*?)\)(?=,|$)', r'\1', entry.strip(), flags=re.S)
        name, length, kind, _, flags, old, _ = [part.strip() for part in COMMA.split(entry)]
        if name == 'nullptr':
            return
        kind = kind.removeprefix('MYSQL_TYPE_')
        yield unquote(name), number(length, LENGTHS), kind, number(flags, FLAGS), unquote(old)


def information_schema(source):
    """The table of each field, and the field."""
    server = [read(os.path.join(source, file)) for file in SERVER_FILES]
    innodb = read(os.path.join(source, 'storage/innobase/handler/i_s.cc'))
    innodb = re.sub(r'^#ifdef UNIV_DEBUG$.*?^#endif.*?$', '', innodb, flags=re.S | re.M)
    innodb = re.sub(r'^#define.*$', '', innodb, flags=re.M)
    innodb = innodb.replace('END_OF_ST_FIELD_INFO', '{nullptr, 0, 0, 0, 0, 0, 0}')
    lists = {}
    for text in [*server, innodb]:
        lists.update(re.findall(r'ST_FIELD_INFO (\w+)\[\]\s*=\s*\{(.*?)\};', text, flags=re.S))
    tables = re.search(r'ST_SCHEMA_TABLE schema_tables\[\] = \{(.*?)\};', server[0], flags=re.S)
    assert tables
    for name, used, hidden in re.findall(r'\{"(\w+)", (\w+),[^}]*?(true|false)\}', tables.group(1)):
        yield from ((name, hidden, *field) for field in fields(lists[used]))
    # A plugin names its table, and its function of initialization the fields.
    functions = dict(re.findall(r'^static int (\w+_init)\([^)]*\)[^{]*\{.*?schema->fields_info = (\w+);', innodb,
                                flags=re.S | re.M))
    plugins = re.findall(r'struct st_mysql_plugin (\w+) = \{.*?STRUCT_FLD\(name, "(\w+)"\).*?STRUCT_FLD\(init, (\w+)\)',
                         innodb, flags=re.S)
    for _, name, init in plugins:
        yield from ((name, 'false', *field) for field in fields(lists[functions[init]]))


def innodb_metrics(source):
    """The counters, and the modules before those of each."""
    text = read(os.path.join(source, 'storage', 'innobase', 'srv', 'srv0mon.cc'))
    counters = re.search(r'innodb_counter_info\[\] = \{(.*?)\n\};', text, flags=re.S)
    assert counters
    for entry in re.findall(r'\{([^{}]*)\}', counters.group(1)):
        name, module, comment, types, *_ = [part.strip() for part in COMMA.split(entry)]
        flags = re.findall(r'MONITOR_(\w+)', types)
        yield unquote(name), unquote(module), ' '.join(flag.lower() for flag in flags), unquote(comment)


def write(crate, name, rows):
    """A file of values with tabs between them."""
    with open(os.path.join(CRATES, crate, 'src', name), 'w', encoding='utf-8') as out:
        for row in rows:
            out.write('\t'.join(str(value) for value in row) + '\n')


def main():
    """All files."""
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    write('perfschema', 'pfs_tables.tsv', performance_schema(sys.argv[1]))
    write('perfschema', 'schema_tables.tsv', information_schema(sys.argv[1]))
    write('ha_innodb', 'innodb_metrics.tsv', innodb_metrics(sys.argv[1]))


if __name__ == '__main__':
    main()

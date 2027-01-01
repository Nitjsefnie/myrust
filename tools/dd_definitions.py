#!/usr/bin/env python3
"""Writes the views on the data dictionary as statements.

usage: dd_definitions.py MYSQL_SOURCE

The definitions stand in the constructors in sql/dd/impl/system_views/*.cc, column by column; the order of the columns is
that of the enumerations in the headers. Output: system_views.sql in crates/dd/src/definitions, one statement in each
paragraph. What depends on lower_case_table_names stands in braces.
"""

import os
import re
import sys

OUT = os.path.join(os.path.dirname(__file__), '..', 'crates', 'dd', 'src', 'definitions')
CALL = re.compile(r'm_target_def\.(\w+)\(')
LITERAL = re.compile(r'"(?:[^"\\]|\\.)*"')
TEXT = re.compile(r'"((?:[^"\\]|\\.)*)"|([^"\s][^"]*)')
VIEW_NAME = re.compile(r's_view_name[{(]\s*(?:STRING_WITH_LEN\()?"(\w+)"')
# What an expression that is no literal stands for.
VALUES = [
    ('fs_name_collation_utf8mb4', '{fs_utf8mb4}'),
    ('m_target_def.fs_name_collation', '{fs}'),
    ('Object_table_definition_impl::fs_name_collation', '{fs_collation}'),
    ('name_collation()', 'utf8mb3_general_ci'),
    ('ss.str()', '{json_table}'),
    ('view_name()', '{view_name}'),
]
# `name_collation()` of the classes that do not have the default one.
OTHER_COLLATION = re.compile(
    r'CHARSET_INFO \*(?:\w+::)?name_collation\(\) \{\s*'
    r'return (?:&my_charset_(\w+)|(Object_\w+::fs_name_collation))')


def read(path):
    """The text of a file without its comments."""
    with open(path, encoding='utf-8') as file:
        text = file.read()
    text = text.replace('\\\n', '')
    text = re.sub(r'/\*.*?\*/', lambda m: '' if '\n' in m.group(0) else m.group(0), text, flags=re.S)
    return re.sub(r'^\s*//.*$', '', text, flags=re.M)


def end_of(text, start):
    """The place behind the bracket that closes the one before `start`."""
    depth, i = 1, start
    while depth:
        if text[i] == '"':
            i = end_of_literal(text, i)
            continue
        depth += (text[i] == '(') - (text[i] == ')')
        i += 1
    return i


def end_of_literal(text, start):
    """The place behind the text in quotes at `start`."""
    match = LITERAL.match(text, start)
    assert match, text[start:start + 50]
    return match.end()


def arguments(text):
    """The arguments of a call."""
    parts, start, i = [], 0, 0
    while i < len(text):
        if text[i] == '"':
            i = end_of_literal(text, i)
        elif text[i] == '(':
            i = end_of(text, i + 1)
        elif text[i] == ',':
            parts.append(text[start:i])
            i += 1
            start = i
        else:
            i += 1
    return parts + [text[start:]]


def value(expression, collation):
    """The text that an expression of literals and calls makes."""
    out = ''
    for literal, code in TEXT.findall(expression):
        out += literal.encode().decode('unicode_escape')
        for name, text in VALUES:
            if name in code:
                out += collation if text == 'utf8mb3_general_ci' else text
                break
        else:
            if re.search(r'\w', code) and 'String_type(' not in code:
                raise ValueError(code)
    return ' '.join(out.split('\n'))


class Definition:
    """One object, as its constructors build it."""

    def __init__(self):
        self.name, self.cte, self.distinct, self.star = '', '', False, False
        self.fields = {}
        self.from_, self.where = [], []
        # The names of the columns in their order, of the class and those it is derived from.
        self.enums = []

    def copy(self):
        """Another one that begins with the same."""
        new = Definition()
        new.fields = dict(self.fields)
        new.from_, new.where = list(self.from_), list(self.where)
        new.enums = list(self.enums)
        return new

    def add(self, call, args, order, collation):
        """One call of the constructor."""
        kind = call.removeprefix('add_')
        if kind == 'field':
            number = args[0].strip().split('::')[-1]
            # Without an enumeration the calls are in the order of the columns.
            place = order.index(number) if number in order else len(self.fields)
            text = value(args[2], collation)
            if len(args) > 3:
                text = f"'{text}'"
            self.fields[place] = f'{text} AS {value(args[1], collation)}'
        elif kind == 'from':
            self.from_.append(value(args[0], collation))
        elif kind == 'where':
            self.where.append(value(args[0], collation))
        elif kind == 'cte_expression':
            self.cte = Definition.role_graph + ' '
        elif kind == 'distinct':
            self.distinct = True
        elif kind == 'star':
            self.star = True

    # `Applicable_roles::cte_expression`
    role_graph = ''

    def statement(self):
        """CREATE VIEW"""
        select = 'SELECT DISTINCT' if self.distinct else 'SELECT'
        fields = ' *' if self.star else '\n  ' + ',\n  '.join(text for _, text in sorted(self.fields.items()))
        where = '\nWHERE ' + '\n  '.join(self.where) if self.where else ''
        return (f'CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.{self.name} AS '
                f'{self.cte}{select}{fields}\nFROM ' + '\n  '.join(self.from_) + where).replace('{view_name}', self.name)


def definitions(directory):
    """All objects of the files in a directory."""
    roles = read(os.path.join(directory, 'applicable_roles.cc'))
    start = roles.index('s_cte_expression(') + len('s_cte_expression(')
    Definition.role_graph = value(roles[start:end_of(roles, start) - 1], '')
    for file in sorted(os.listdir(directory)):
        path = os.path.join(directory, file[:-2])
        if not file.endswith('.h') or file.startswith('system_view_'):
            continue
        header = read(path + '.h')
        source = read(path + '.cc') if os.path.exists(path + '.cc') else ''
        order = {}
        parts = re.split(r'^class (\w+)', header, flags=re.M)
        for name, body in zip(parts[1::2], parts[2::2]):
            enums = re.findall(r'enum \w*\s*\{(.*?)\}', body, flags=re.S)
            order[name] = [[n.split('=')[0].strip() for n in e.split(',')] for e in enums]
        other = OTHER_COLLATION.search(header + source)
        collation = (other.group(1) or '{fs_collation}') if other else 'utf8mb3_bin'
        made = {}
        bodies = re.finditer(r'^(\w+)::\1(\([^)]*\))[^{;]*\{(.*?)^\}', source, flags=re.S | re.M)
        inline = re.finditer(r'^  (?:explicit )?(\w+)\(()\)[^{;]*\{(.*?)^  \}', header, flags=re.S | re.M)
        for match in list(bodies) + list(inline):
            name, body = match.group(1), match.group(3)
            if not CALL.search(body) or name in made:
                continue
            base = re.search(rf'class {name} : public (\w+)', header)
            new = made[base.group(1)].copy() if base and base.group(1) in made else Definition()
            new.enums += order.get(name, []) + (order.get(base.group(1), []) if base else [])
            for call in CALL.finditer(body):
                args = arguments(body[call.end():end_of(body, call.end()) - 1])
                if call.group(1) == 'set_view_name':
                    of_class = re.split(rf'^class {name}\b', header, flags=re.M)[1]
                    found = VIEW_NAME.search(of_class) or VIEW_NAME.search(source)
                    assert found, name
                    new.name = found.group(1)
                number = args[0].strip().split('::')[-1]
                enum = next((e for e in new.enums if number in e), [])
                new.add(call.group(1), args, enum, collation)
            made[name] = new
        yield from (new for new in made.values() if new.name)


def keywords(source):
    """`keyword_list` of sql/gen_keyword_list.cc as the table of KEYWORDS."""
    lex = read(os.path.join(source, 'sql', 'lex.h'))
    grammar = read(os.path.join(source, 'sql', 'sql_yacc.yy'))
    free = set(re.findall(r'^%token\s*<lexer\.keyword>\s*(\w+)', grammar, flags=re.M))
    words = {word: int(token not in free) for word, token in re.findall(r'SYM(?:_HK)?\("([A-Z]\w*)",\s*(\w+)\)', lex)}
    rows = ','.join(f'["{word}",{reserved}]' for word, reserved in sorted(words.items()))
    return (f"JSON_TABLE('[{rows}]', '$[*]' COLUMNS(word VARCHAR(128) CHARSET utf8mb4 PATH '$[0]',"
            "reserved INT PATH '$[1]')) AS j")


def units(source):
    """`gis::units` as the table of ST_UNITS_OF_MEASURE."""
    text = read(os.path.join(source, 'sql', 'gis', 'st_units_of_measure.cc'))
    all_units = re.findall(r'units\[std::string\("([^"]*)"\)\]\s*=\s*Unit\(Unit_Type::k(\w+),\s*([^)]*)\)', text)
    rows = ','.join('["{}","{}","",{}]'.format(name.replace("'", "''"), kind.upper(), factor.strip())
                    for name, kind, factor in all_units)
    return (f"JSON_TABLE('[{rows}]', '$[*]' COLUMNS(UNIT_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$[0]', "
            "UNIT_TYPE VARCHAR(7) CHARSET utf8mb4 PATH '$[1]', DESCRIPTION VARCHAR(255) CHARSET utf8mb4 PATH '$[2]', "
            "CONVERSION_FACTOR DOUBLE PRECISION PATH '$[3]')) AS ST_UNITS_OF_MEASURE")


def main():
    """The file."""
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    directory = os.path.join(sys.argv[1], 'sql', 'dd', 'impl', 'system_views')
    with open(os.path.join(OUT, 'system_views.sql'), 'w', encoding='utf-8') as out:
        for d in definitions(directory):
            table = {'KEYWORDS': keywords, 'ST_UNITS_OF_MEASURE': units}.get(d.name)
            statement = d.statement().replace('{json_table}', table(sys.argv[1]) if table else '')
            out.write(('\n' if out.tell() else '') + statement + '\n')


if __name__ == '__main__':
    main()

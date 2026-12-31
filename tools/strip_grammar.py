#!/usr/bin/env python3
"""Makes the first `sql_yacc.yy` of the parser from MySQL's: all tokens, precedences and rules, without the C++.

    strip_grammar.py MYSQL_SOURCE/sql/sql_yacc.yy HEAD > crates/parser/src/sql_yacc.yy

HEAD is a file with what stands before the tokens. An action in the middle of a rule stays, empty: without it the
grammar would be another one. An action at the end goes. Comments of the rules go with them.
"""

import re
import sys

LEXEME = re.compile(
    r"""(?P<comment>/\*.*?\*/|//[^\n]*)
      | (?P<string>"(?:\\.|[^"\\])*")
      | (?P<char>'(?:\\.|[^'\\])+')
      | (?P<space>\s+)
      | (?P<word>%?[A-Za-z_][A-Za-z_0-9.-]*|%%|\d+)
      | (?P<mark>.)""",
    re.DOTALL | re.VERBOSE,
)


def lexemes(text):
    """The lexemes of a piece of the grammar; an action is one lexeme."""
    out = []
    depth = 0
    for match in LEXEME.finditer(text):
        kind, token = match.lastgroup, match.group()
        if kind in ("comment", "space"):
            continue
        if token == "{":
            depth += 1
            if depth == 1:
                out.append("{}")
        elif token == "}":
            depth -= 1
        elif depth == 0:
            out.append(token)
    return out


def alternatives(tokens):
    """Yields `(name, [symbols of each alternative])` of every rule."""
    i = 0
    while i < len(tokens):
        name = tokens[i]
        if name == ";":
            i += 1
            continue
        assert tokens[i + 1] == ":", tokens[i:i + 5]
        i += 2
        rules = [[]]
        while i < len(tokens) and tokens[i] != ";":
            if tokens[i + 1:i + 2] == [":"]:
                break  # The semicolon was left out.
            if tokens[i] == "|":
                rules.append([])
            else:
                rules[-1].append(tokens[i])
            i += 1
        yield name, rules


def rule_text(symbols):
    """An alternative without its last action."""
    if "%prec" in symbols:
        at = symbols.index("%prec")
        symbols = [s for s in symbols[:at] if s != "{}"] + symbols[at:at + 2]
    elif symbols and symbols[-1] == "{}":
        symbols = symbols[:-1]
    return " ".join(symbols) or "%empty"


def main():
    """Writes the grammar to the standard output."""
    source, head = sys.argv[1:]
    with open(source, encoding="utf-8") as file:
        text = file.read()
    with open(head, encoding="utf-8") as file:
        print(file.read(), end="")
    declarations = text[text.index("%expect 37"): text.index("\n%%\n")]
    for line in re.sub(r"/\*.*?\*/|//[^\n]*", "", declarations, flags=re.DOTALL).splitlines():
        line = " ".join(line.replace("<lexer.keyword>", "").split())
        if re.match(r"%(token|left|right|nonassoc|expect)\b", line):
            print(line)
    print("\n%%")
    for name, rules in alternatives(lexemes(text[text.index("\n%%\n") + 4:])):
        print(f"\n{name}:\n          " + "\n        | ".join(rule_text(r) for r in rules) + "\n        ;")


if __name__ == "__main__":
    main()

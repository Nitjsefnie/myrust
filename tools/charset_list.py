#!/usr/bin/env python3
"""Makes crates/strings/src/charset_list.rs and the .bin files beside it: every collation compiled into MySQL, with its
fields and its tables, as MySQL's own strings library has them once it is initialized.

Usage: charset_list.py MYSQL_SOURCE_DIR BUILD_DIR (BUILD_DIR as for oracle.py)
"""
import pathlib
import subprocess
import sys

from charset_tables import make_tables
from oracle import build_program

MAIN = r"""
#include <cstdio>
#include "mysql/strings/m_ctype.h"
#include "mysql/strings/collations.h"
#include "strings/collations_internal.h"
static void bytes(const uint8_t *p) {
  printf("\t");
  if (p) for (int i = 0; i < 256; i++) printf("%02x", p[i]); else printf("-");
}
int main() {
  mysql::collation::initialize();
  // The last one is not in MySQL's registry: file names are converted with it, no statement can name it.
  for (unsigned id = 1; id <= 2048; id++) {
    const CHARSET_INFO *c = id == 2048 ? &my_charset_filename : mysql::collation::find_by_id(id);
    if (!c) continue;
    printf("%u\t%u\t%u\t%u\t%s\t%s\t%s\t%u\t%u\t%u\t%u\t%u\t%lu\t%lu\t%u\t%d\t%u\t%d\t%p\t%p", c->number,
           mysql::collation_internals::entry->get_primary_collation_id(mysql::collation::Name(c->csname)),
           mysql::collation_internals::entry->get_default_binary_collation_id(mysql::collation::Name(c->csname)),
           c->state, c->csname, c->m_coll_name, c->comment ? c->comment : "", c->strxfrm_multiply, c->caseup_multiply,
           c->casedn_multiply, c->mbminlen, c->mbmaxlen, c->min_sort_char, c->max_sort_char, c->pad_char,
           c->escape_with_backslash_is_dangerous, c->levels_for_compare, c->pad_attribute, c->cset, c->coll);
    bytes(c->ctype ? c->ctype + 1 : nullptr);
    bytes(c->to_lower); bytes(c->to_upper); bytes(c->sort_order);
    printf("\n");
  }
}
"""

HEAD = """// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-*.cc. Made by tools/charset_list.py: do not edit.

use crate::charset_info::{CharsetInfo, Pad};
use crate::ctype_cjk::{MbTables, Pages};
use crate::tables::*;
"""


def camel(symbol, csname):
    """my_collation_8bit_simple_ci_handler -> Bit8SimpleCi; a static name used in many files gets its character set."""
    name = symbol.removeprefix("my_").removesuffix("_handler").removesuffix("_handle")
    for prefix in ("charset_", "collation_", "charset", "collation"):
        if name.startswith(prefix):
            name = name.removeprefix(prefix)
            break
    if name in ("", "ci", "bin", "handler"):
        name = f"{csname}_{name}"
    name = name.replace("8bit", "bit8")
    return "".join(w[:1].upper() + w[1:] for w in name.split("_"))


def main():
    src, build = (pathlib.Path(a).resolve() for a in sys.argv[1:3])
    out = pathlib.Path(__file__).resolve().parent.parent / "crates/strings/src"
    program = build_program(src, build, "charset_list", MAIN)
    symbols = {}
    for line in subprocess.run(["nm", "-C", program], stdout=subprocess.PIPE, text=True, check=True).stdout.splitlines():
        address, _, name = line.partition(" ")
        if address and "handler" in name:
            symbols[int(address, 16)] = name[2:]
    tables, kinds, rows = {}, ({}, {}), []
    larger = make_tables(src, build, lambda block: tables.setdefault(block, len(tables)))

    def table(text):
        return "None" if text == "-" else f"Some(bytes256({tables.setdefault(bytes.fromhex(text), len(tables))}))"

    for line in subprocess.run([program], stdout=subprocess.PIPE, text=True, check=True).stdout.splitlines():
        f = line.split("\t")
        handlers = []
        for i in (0, 1):
            name = camel(symbols[int(f[18 + i], 16)], f[4])
            if kinds[i].setdefault(name, f[18 + i]) != f[18 + i]:
                sys.exit(f"two handlers are called {name}")
            handlers.append(name)
        pad = "NoPad" if f[17] == "1" else "PadSpace"
        rows.append(
            f"    CharsetInfo {{ number: {f[0]}, primary_number: {f[1]}, binary_number: {f[2]}, state: {f[3]}, "
            f'csname: "{f[4]}", m_coll_name: "{f[5]}", comment: "{f[6]}", strxfrm_multiply: {f[7]}, '
            f"caseup_multiply: {f[8]}, casedn_multiply: {f[9]}, mbminlen: {f[10]}, mbmaxlen: {f[11]}, "
            f"min_sort_char: {f[12]}, max_sort_char: {f[13]}, pad_char: {f[14]}, "
            f"escape_with_backslash_is_dangerous: {'true' if f[15] == '1' else 'false'}, levels_for_compare: {f[16]}, "
            f"pad_attribute: Pad::{pad}, cset: CharsetHandler::{handlers[0]}, coll: CollationHandler::{handlers[1]}, "
            f"ctype: {table(f[20])}, to_lower: {table(f[21])}, to_upper: {table(f[22])}, "
            f"sort_order: {table(f[23])}, {larger.fields[int(f[0])]} }},"
        )
    filename = rows.pop().strip().rstrip(",")
    names = {r.split('m_coll_name: "')[1].split('"')[0]: i for i, r in enumerate(rows)}
    text = [HEAD]
    for kind, what, doc in zip(kinds, ("Charset", "Collation"), ("MY_CHARSET_HANDLER", "MY_COLLATION_HANDLER")):
        text += [f"/// Which `{doc}` a collation has.", "#[derive(Clone, Copy, PartialEq, Eq, Debug)]"]
        text += [f"pub enum {what}Handler {{", *(f"    {k}," for k in kind), "}", ""]
    text += [*larger.text, "", "/// All collations by id.", f"pub static ALL: [CharsetInfo; {len(rows)}] = [", *rows, "];", ""]
    text += ["/// The encoding of file names. It is not in `ALL`, as in MySQL: no statement can name it."]
    text += [f"pub static my_charset_filename: &CharsetInfo = &{filename};", ""]
    text += ["/// The places in `ALL` in the order of the names.", f"pub(crate) static BY_NAME: [u16; {len(rows)}] = ["]
    text += [f"    {names[n]}," for n in sorted(names)] + ["];", ""]
    for symbol, name in (
        ("bin", "binary"),
        ("latin1", "latin1_swedish_ci"),
        ("latin1_bin", "latin1_bin"),
        ("utf8mb4_0900_ai_ci", "utf8mb4_0900_ai_ci"),
        ("utf8mb4_0900_bin", "utf8mb4_0900_bin"),
        ("utf8mb4_bin", "utf8mb4_bin"),
        ("utf8mb4_general_ci", "utf8mb4_general_ci"),
        ("utf32_unicode_ci", "utf32_unicode_ci"),
        ("utf8mb3_general_ci", "utf8mb3_general_ci"),
        ("utf8mb3_tolower_ci", "utf8mb3_tolower_ci"),
        ("utf8mb3_unicode_ci", "utf8mb3_unicode_ci"),
        ("utf8mb3_bin", "utf8mb3_bin"),
    ):
        text.append(f"pub static my_charset_{symbol}: &CharsetInfo = &ALL[{names[name]}];")
    (out / "charset_list.rs").write_text("\n".join(text) + "\n")
    files = {"charset_bytes": b"".join(tables), "charset_words": larger.words.bytes(), "from_uni": bytes(larger.from_uni)}
    files |= {"uca900_pages": larger.pages900.bytes(), "uca900_pool": larger.pool900.bytes(), "uca_pool": larger.pool.bytes()}
    for name, content in files.items():
        (out / f"{name}.bin").write_bytes(content)
        print(f"{name}.bin: {len(content)} bytes")
    print(f"{len(rows)} collations, {len(kinds[0])} kinds of character sets, {len(kinds[1])} of collations")


if __name__ == "__main__":
    main()

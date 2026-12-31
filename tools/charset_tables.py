"""The tables of MySQL's strings library that are more than 256 bytes long, for charset_list.py: conversion to and from
Unicode, letter case, classes of characters, and the weights of the Unicode Collation Algorithm with all their tailorings,
as the library has them once every collation is initialized. crates/strings/src/tables.rs reads what is made here.
"""
import itertools
import struct
import subprocess

from oracle import build_program

MAIN = r"""
#include <cstdio>
#include <map>
#include "mysql/strings/m_ctype.h"
#include "mysql/strings/collations.h"
#include "strings/collations_internal.h"
#include "strings/m_ctype_internals.h"
#include "strings/str_uca_type.h"
static std::map<const void *, int> ids;
// Whether `p` is seen for the first time.
static bool fresh(const void *p) {
  if (!p || ids.count(p)) return false;
  int n = ids.size();
  ids[p] = n;
  return true;
}
static int id(const void *p) { return p ? ids[p] : -1; }
static void nodes(const std::vector<MY_CONTRACTION> &list, int depth, bool context) {
  for (auto &n : list) {
    printf("node %d %d %lx %d %zu", depth, context, n.ch, n.is_contraction_tail, n.contraction_len);
    for (int i = 0; i < MY_UCA_MAX_WEIGHT_SIZE; i++) printf(" %x", n.is_contraction_tail ? n.weight[i] : 0);
    printf("\n");
    nodes(n.child_nodes, depth + 1, false);
    nodes(n.child_nodes_context, depth + 1, true);
  }
}
static void unicase(const MY_UNICASE_INFO *u, int pages, bool legacy) {
  for (int p = 0; p < pages; p++)
    if (fresh(u->page[p])) {
      printf("casepage %d", id(u->page[p]));
      for (int i = 0; i < 256; i++) printf(" %x,%x,%x", u->page[p][i].toupper, u->page[p][i].tolower, u->page[p][i].sort);
      printf("\n");
    }
  printf("caseinfo %d %d %lx", id(u), legacy, u->maxchar);
  for (int p = 0; p < pages; p++) printf(" %d", id(u->page[p]));
  printf("\n");
}
static void uca(const MY_UCA_INFO *u) {
  int pages = (u->maxchar + 1) / 256;
  for (int p = 0; p < pages; p++) {
    const uint16_t *w = u->weights[p];
    if (!fresh(w)) continue;
    printf("ucapage %d %d", id(w), u->version);
    for (int ch = 0; ch < 256; ch++) {
      printf(" 0");
      int n = u->version == UCA_V900 ? w[ch] * 3 : u->lengths[p];
      for (int i = 0; i < n; i++) printf(",%x", u->version == UCA_V900 ? w[256 + i * 256 + ch] : w[ch * n + i]);
    }
    printf("\n");
  }
  printf("uca %d %d %lx %d", id(u), u->version, u->maxchar, u->m_based_on != nullptr);
  for (int p = 0; p < pages; p++) printf(" %d", id(u->weights[p]));
  printf("\n");
  if (u->contraction_flags) {
    printf("flags");
    for (int i = 0; i < MY_UCA_CNT_FLAG_SIZE; i++) printf(" %x", (unsigned char)(*u->contraction_flags)[i]);
    printf("\n");
    nodes(*u->contraction_nodes, 0, false);
  }
}
int main() {
  mysql::collation::initialize();
  printf("ctype");
  for (int p = 0; p < 256; p++) printf(" %x", my_uni_ctype[p].ctype ? 256 : my_uni_ctype[p].pctype);
  printf("\n");
  for (int p = 0; p < 256; p++)
    if (my_uni_ctype[p].ctype) {
      printf("ctypepage %d", p);
      for (int i = 0; i < 256; i++) printf(" %x", my_uni_ctype[p].ctype[i]);
      printf("\n");
    }
  for (unsigned number = 1; number <= 2048; number++) {
    const CHARSET_INFO *c = number == 2048 ? &my_charset_filename : mysql::collation::find_by_id(number);
    if (!c) continue;
    if (fresh(c->tab_to_uni)) {
      printf("touni %d", id(c->tab_to_uni));
      for (int i = 0; i < 256; i++) printf(" %x", c->tab_to_uni[i]);
      printf("\n");
    }
    // latin1 has the reverse only in tables of its own: here it is asked character by character.
    const void *from_uni = c->tab_from_uni;
    if (!from_uni && c->tab_to_uni) {
      from_uni = reinterpret_cast<const char *>(c->tab_to_uni) + 1;
      if (fresh(from_uni)) {
        printf("fromuni %d", id(from_uni));
        for (int page = 0; page < 256; page++) {
          uint8_t ch[256] = {0};
          int first = -1, last = -1;
          for (int i = 0; i < 256; i++)
            if (c->cset->wc_mb(c, page * 256 + i, ch + i, ch + i + 1) == 1) last = i, first = first < 0 ? i : first;
          if (first < 0) continue;
          printf(" %x,%x", page * 256 + first, page * 256 + last);
          for (int i = first; i <= last; i++) printf(",%x", ch[i]);
        }
        printf("\n");
      }
    }
    if (fresh(c->tab_from_uni)) {
      printf("fromuni %d", id(c->tab_from_uni));
      for (const MY_UNI_IDX *u = c->tab_from_uni; u->tab; u++) {
        printf(" %x,%x", u->from, u->to);
        for (int i = u->from; i <= u->to; i++) printf(",%x", u->tab[i - u->from]);
      }
      printf("\n");
    }
    bool jp = c->mbmaxlen == 3 && !(c->state & MY_CS_UNICODE);
    if (fresh(c->caseinfo))
      unicase(c->caseinfo, jp ? 512 : (c->caseinfo->maxchar + 1) / 256, !(c->state & MY_CS_UNICODE) && c->mbmaxlen > 1);
    if (fresh(c->uca)) uca(c->uca);
    const Reorder_param *r = c->coll_param ? c->coll_param->reorder_param : nullptr;
    printf("collation %u %d %d %d %d ", c->number, id(c->tab_to_uni), id(from_uni), id(c->caseinfo), id(c->uca));
    if (c->coll_param && (r || c->coll_param->case_first)) {
      printf("%d", c->coll_param->case_first);
      for (int i = 0; r && i < r->wt_rec_num; i++)
        printf(",%x,%x,%x", r->wt_rec[i].old_wt_bdy.begin, r->wt_rec[i].old_wt_bdy.end, r->wt_rec[i].new_wt_bdy.begin);
    }
    printf("-\n");
  }
}
"""

# The weights that utf8mb4_zh_0900_as_cs gives to the letters behind the Chinese characters are those of the other collations
# moved by a constant. It shares their pages: the scanner exchanges the two ranges.
ZH_FIRST, ZH_LAST, ZH_NEW = 0x1C47, 0x54A3, 0xBDC4


def zh_swap(weight):
    """Exchanges the range of DUCET's letters with the one where the Chinese collation has them."""
    if ZH_FIRST <= weight <= ZH_LAST:
        return weight + ZH_NEW - ZH_FIRST
    if ZH_NEW <= weight <= ZH_NEW + ZH_LAST - ZH_FIRST:
        return weight + ZH_FIRST - ZH_NEW
    return weight


class Blocks:
    """A file of blocks of one size, equal ones once. A block is known by its number."""

    def __init__(self, layout, count):
        self.layout, self.count, self.known = struct.Struct(f"<{count}{layout}"), count, {}

    def add(self, values):
        """The number of the block with these values; the last one is filled up with zeros."""
        block = self.layout.pack(*values, *[0] * (self.count - len(values)))
        return self.known.setdefault(block, len(self.known))

    def bytes(self):
        """The content of the file."""
        return b"".join(self.known)


class Pool:
    """Sequences of numbers behind each other, equal ones once. A sequence is known by the place of its first number."""

    def __init__(self, layout):
        self.layout, self.values, self.known = layout, [], {}

    def add(self, values):
        """The place of the sequence."""
        if values not in self.known:
            self.known[values] = len(self.values)
            self.values += values
        return self.known[values]

    def bytes(self):
        """The content of the file."""
        return struct.pack(f"<{len(self.values)}{self.layout}", *self.values)


def trim(weights, size=1):
    """Leaves out the zeros at the end, in whole elements of `size` weights, but for the first element."""
    while len(weights) > size and not any(weights[-size:]):
        weights = weights[:-size]
    return tuple(weights)


def implicit_any(ch):
    """The same as the next function for the versions before 9.0.0."""
    base = 0xFB80 if 0x3400 <= ch <= 0x4DB5 else 0xFB40 if 0x4E00 <= ch <= 0x9FA5 else 0xFBC0
    return (base + (ch >> 15), (ch & 0x7FFF) | 0x8000)


def implicit(ch, chinese):
    """The weights that the scanner computes for a character without any in the table (next_implicit)."""
    if 0x17000 <= ch <= 0x18AFF:
        lead, trail = 0xFB00, (ch - 0x17000) | 0x8000
    else:
        lead, trail = ch >> 15, (ch & 0x7FFF) | 0x8000
        if any(a <= ch <= b for a, b in ((0x3400, 0x4DB5), (0x20000, 0x2A6D6), (0x2A700, 0x2B734), (0x2B740, 0x2B81D), (0x2B820, 0x2CEA1))):
            lead += 0xFB80
        elif 0x4E00 <= ch <= 0x9FD5 or 0xFA0E <= ch <= 0xFA29:
            lead += 0xFB40
        else:
            lead += 0xFBC0
    if chinese:
        lead = {0xFB00: 0xF621, 0xFB40: 0xBDBF, 0xFB41: 0xBDC0, 0xFB80: 0xBDC1, 0xFB84: 0xBDC2, 0xFB85: 0xBDC3}.get(lead, lead + 0xF622 - 0xFBC0)
    return (lead, 0x20, 2, trail, 0, 0)


class Tables:
    """What charset_list.py puts into files, and the names of the tables for the fields of each collation."""

    def __init__(self, tables256):
        self.bytes, self.words = tables256, Blocks("H", 256)
        self.words.add([])  # block 0: a plane without pages, a page without change of case
        self.from_uni, self.pages900, self.pool900, self.pool = bytearray(), Blocks("I", 256), Pool("I"), Pool("H")
        self.pairs, self.case_pages, self.text, self.fields = {}, [], [], {}
        self.pool.add((0,))
        self.raw, self.names, self.infos = {}, {}, {}

    def named(self, what, ident, text):
        """Writes the static `text`, unless an equal one is known, and remembers its name for the table `ident` of MySQL."""
        if text not in self.infos:
            name = f"{what}_{sum(1 for n in self.infos.values() if n.startswith(what + '_'))}"
            self.infos[text] = name
            self.text.append(text.replace("NAME", name, 1))
        self.names[ident] = f"Some({'' if '= &' in text else '&'}{self.infos[text]})"
        return self.infos[text]

    def element(self, ce):
        """A collation element of UCA 9.0.0 as 32 bits: primary weight, number of the pair of the others, and a 1."""
        return ce[0] << 16 | self.pairs.setdefault(ce[1:], len(self.pairs)) << 4 | 1

    def sequence(self, weights):
        """The entry of a character of UCA 9.0.0 with these elements."""
        elements = tuple(self.element(weights[i:i + 3]) for i in range(0, len(weights), 3))
        return elements[0] if len(elements) == 1 else self.pool900.add(elements) << 4 | len(elements)

    def page900(self, number, first, chinese):
        """The number, from 1, of a page of UCA 9.0.0 that begins at the character `first`."""
        entries = []
        for i, weights in enumerate(self.raw[number]):
            if weights == implicit(first + i, chinese):
                entries.append(0)
                continue
            if chinese:
                weights = tuple(zh_swap(w) if k % 3 == 0 else w for k, w in enumerate(weights))
            entries.append(self.sequence(trim(weights, 3)))
        return self.pages900.add(entries) + 1

    def page400(self, number, first):
        """The same for the older versions: 16 bits, a weight or 0x8000 and a place in the pool."""
        entries = []
        for i, weights in enumerate(self.raw[number]):
            weights = trim(weights)
            if weights == implicit_any(first + i):
                entries.append(0x8000)
            elif len(weights) == 1 and weights[0] < 0x8000:
                entries.append(weights[0])
            else:
                entries.append(0x8000 | self.pool.add((len(weights), *weights, 0)))
        if len(self.pool.values) > 0x8000:
            raise ValueError("the pool of weights is full")
        return self.words.add(entries)

    def case_page(self, values, code, legacy, three_bytes):
        """The number, from 1, of a page of letters: how far the upper, the lower and the sorted one are from each. In EUC-JP
        a code of three bytes, 0x8Fxxyy, is written as xxyy without the highest bit."""
        columns = []
        for column in range(3):
            block = []
            for i in range(256):
                old, new = code + i, values[i * 3 + column]
                if legacy and column == 2:
                    new = old  # nothing reads the third one but the collations of Unicode
                elif three_bytes:
                    new = old if i < 0xA1 or i == 0xFF else (new & 0xFF7F if new > 0xFFFF else new)
                elif new >> 16 != old >> 16:
                    raise ValueError(f"{old:x} becomes {new:x}")
                block.append((new - old) & 0xFFFF)
            columns.append(self.words.add(block))
        if columns not in self.case_pages:
            self.case_pages.append(columns)
        return self.case_pages.index(columns) + 1

    def contractions(self, lines, version):
        """The trie of contractions: nodes of one parent stand behind each other, ordered by their characters."""
        if not lines:
            return "None"
        root = ([], [])
        path = [root]
        for line in lines[1:]:
            depth, context, ch, tail, length, *weights = line.split()[1:]
            node = (int(ch, 16), tail == "1", int(length), tuple(int(w, 16) for w in weights), ([], []))
            path[int(depth) + 1:] = [node[4]]
            path[int(depth)][int(context)].append(node)
        nodes, todo = [], [root]
        places = {}
        for lists in todo:
            for kind in (0, 1):
                places[id(lists), kind] = (len(nodes) if lists[kind] else 0, len(lists[kind]))
                nodes += lists[kind]
                todo += [n[4] for n in lists[kind]]
        text = []
        for ch, tail, length, weights, lists in nodes:
            place, count = 0, 0
            if tail and version == 2:
                weights = trim(weights[:24], 3)
                count = len(weights) // 3
                place = self.pool900.add(tuple(self.element(weights[i:i + 3]) for i in range(0, len(weights), 3)))
            elif tail:
                weights = trim(weights)
                count, place = len(weights), self.pool.add((len(weights), *weights, 0)) + 1
            text.append(
                f"ContractionNode {{ ch: {ch}, weight: {place}, count: {count}, contraction_len: {length if tail else 0}, "
                f"child_nodes: {places[id(lists), 0]}, child_nodes_context: {places[id(lists), 1]} }}")
        flags = [int(x, 16) for x in lines[0].split()[1:]]
        blocks = [self.bytes(bytes(flags[i:i + 256])) for i in range(0, 4096, 256)]
        return f"Some(Contractions {{ roots: {places[id(root), 0][1]}, flags: {blocks}, nodes: &[{', '.join(text)}] }})"

    def uca(self, ident, lines, chinese):
        """A MY_UCA_INFO."""
        version, maxchar, tailored, *pages = lines[0].split()[2:]
        numbers = []
        for i, page in enumerate(pages):
            if page == "-1":
                numbers.append(0)
            elif version == "2":
                numbers.append(self.page900(page, i << 8, chinese))
            else:
                numbers.append(self.page400(page, i << 8))
        planes = [self.words.add(numbers[i:i + 256]) for i in range(0, len(numbers), 256)]
        self.named("UCA", ident, f"static NAME: UcaInfo = UcaInfo {{ version: UcaVersion::{('V400', 'V520', 'V900')[int(version)]}, "
                   f"maxchar: 0x{maxchar}, tailored: {'true' if tailored == '1' else 'false'}, planes: &{planes}, "
                   f"contractions: {self.contractions(lines[1:], int(version))} }};")

    def param(self, text):
        """A Coll_param."""
        if text == "-":
            return "None"
        case_first, *reorder = text.rstrip("-").split(",")
        ranges = [tuple(int(x, 16) for x in reorder[i:i + 3]) for i in range(0, len(reorder), 3)]
        language = "Chinese" if ranges and ranges[0][2] == ZH_NEW else "Japanese" if ranges and ranges[-1][2] == 0 else "Other"
        name = self.named("PARAM", text, f"static NAME: CollParam = CollParam {{ language: Language::{language}, "
                          f"case_first_upper: {'true' if case_first == '1' else 'false'}, reorder: &{ranges} }};")
        return f"Some(&{name})"

    def line(self, line, following):
        """Takes in one line of the program above; `following` are the lines that belong to it."""
        what, ident, *values = line.split()
        numbers = [int(v, 16) for v in values] if what in ("ctype", "ctypepage", "touni") else []
        if what == "ctype":
            self.text.append("/// `my_uni_ctype`: the class of all characters of a page, or 256 and the number of a table.\n"
                             f"pub(crate) static UNI_CTYPE: [u16; 256] = {[int(ident, 16), *numbers]};")
        elif what == "ctypepage":
            ctype = next(i for i, t in enumerate(self.text) if "UNI_CTYPE" in t)
            head, _, table = self.text[ctype].rpartition(" = ")
            entries = [int(x) for x in table.strip("[];").split(",")]
            entries[int(ident)] = 256 + self.bytes(bytes(numbers))
            self.text[ctype] = f"{head} = {entries};"
        elif what == "touni":
            self.names[ident] = f"Some(words256({self.words.add(numbers)}))"
        elif what == "fromuni":
            planes = []
            for value in values:
                first, last, *table = (int(x, 16) for x in value.split(","))
                place = self.from_uni.find(bytes(table))
                if place < 0:
                    place = len(self.from_uni)
                    self.from_uni += bytes(table)
                planes.append(f"UniIdx {{ from: {first}, to: {last}, tab: {place} }}")
            self.named("FROM_UNI", ident, f"static NAME: &[UniIdx] = &[{', '.join(planes)}];")
        elif what == "casepage":
            self.raw[ident] = [int(x, 16) for v in values for x in v.split(",")]
        elif what == "caseinfo":
            legacy, maxchar, *pages = values
            three_bytes = len(pages) == 512 and maxchar == "ffff"  # EUC-JP: 0x8F, then the page
            codes = [(0x8F00 + i - 256 if three_bytes and i > 255 else i) << 8 for i in range(len(pages))]
            pages = [0 if p == "-1" else self.case_page(self.raw[p], c, legacy == "1", three_bytes) for p, c in zip(pages, codes)]
            while pages and not pages[-1]:
                pages.pop()
            self.named("UNICASE", ident, f"static NAME: UnicaseInfo = UnicaseInfo {{ maxchar: 0x{maxchar}, page: &{pages} }};")
        elif what == "ucapage":
            self.raw[ident] = [tuple(int(x, 16) for x in v.split(",")[1:]) for v in values[1:]]
        elif what == "uca":
            chinese = any(f"{ZH_FIRST:x},{ZH_LAST:x},{ZH_NEW:x}" in f for f in following)
            self.uca(ident, [line, *(f for f in following if not f.startswith("collation"))], chinese)
        elif what == "collation":
            param = self.param(values[4])
            tables = [self.names.get(v, "None") for v in values[:4]]
            self.fields[int(ident)] = ", ".join(
                f"{field}: {table}" for field, table in zip(("tab_to_uni", "tab_from_uni", "caseinfo", "uca", "coll_param"), (*tables, param)))


def make_tables(src, build, tables256):
    """Runs the program; `tables256` gives the number of a table of 256 bytes."""
    program = build_program(src, build, "charset_tables", MAIN)
    lines = subprocess.run([program], stdout=subprocess.PIPE, text=True, check=True).stdout.splitlines()
    tables = Tables(tables256)
    for i, line in enumerate(lines):
        if not line.startswith(("flags", "node")):
            following = itertools.takewhile(lambda f: f.startswith(("flags", "node")), lines[i + 1:])
            own = list(following) if line.startswith("uca ") else []
            tables.line(line, own + lines[i + 1 + len(own):i + 2 + len(own)])
    pairs = [*tables.pairs, *[(0, 0)] * (512 - len(tables.pairs))]
    tables.text.append(f"/// The secondary and tertiary weights of collation elements.\npub(crate) static UCA900_PAIRS: [(u16, u16); 512] = {pairs};")
    tables.text.append("/// Blocks of upper, lower and sorted letters.\n"
                       f"pub(crate) static CASE_PAGES: [[u16; 3]; {len(tables.case_pages)}] = {tables.case_pages};")
    return tables

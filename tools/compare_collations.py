#!/usr/bin/env python3
"""Compares the operations of crates/strings with those of MySQL's own library, collation by collation: weights of all
characters, comparison, hash, LIKE, search, case, conversion and numbers on pseudo-random strings.

Usage: compare_collations.py MYSQL_SOURCE_DIR BUILD_DIR RUST_PROGRAM [COUNT]
RUST_PROGRAM is the built example `collations` of the crate, BUILD_DIR as for oracle.py, COUNT the strings per collation.
"""
import collections
import pathlib
import subprocess
import sys

from oracle import build_program

MAIN = r"""
#include <cstdio>
#include <cstring>
#include <iostream>
#include <string>
#include <vector>
#include "mysql/strings/m_ctype.h"
#include "mysql/strings/collations.h"
#include "strings/collations_internal.h"
#include "strings/m_ctype_internals.h"
using std::string;
typedef const uint8_t *U;
static string text() {
  string h, s;
  std::cin >> h;
  for (size_t i = 0; i + 1 < h.size(); i += 2) s += (char)std::stoi(h.substr(i, 2), nullptr, 16);
  return s;
}
static void put(const void *p, size_t n) {
  for (size_t i = 0; i < n; i++) printf("%02x", static_cast<const uint8_t *>(p)[i]);
  printf(".");
}
static int sign(int x) { return (x > 0) - (x < 0); }
// Upper or lower case as the server's Item_str_conv makes it: in place, unless a letter may become longer.
static string change(const CHARSET_INFO *c, const string &a, bool upper) {
  int multiply = upper ? c->caseup_multiply : c->casedn_multiply;
  auto f = upper ? c->cset->caseup : c->cset->casedn;
  string s = a;
  if (multiply == 1) {
    s.resize(f(c, s.data(), s.size(), s.data(), s.size()));
    return s;
  }
  string t(a.size() * multiply, 0);
  t.resize(f(c, s.data(), s.size(), t.data(), t.size()));
  return t;
}
static string change_name(const CHARSET_INFO *c, const string &a, bool upper) {
  std::vector<char> v(a.begin(), a.end());
  v.resize(v.size() * 2 + 16);
  // `binary` changes nothing and tells no length; where letters may become longer an assertion fails.
  if (c->number == 63 || c->caseup_multiply != 1) return a;
  size_t n = (upper ? c->cset->caseup_str : c->cset->casedn_str)(c, v.data());
  return string(v.data(), n);
}
template <class T, class F> static void parse(F f, const string &s, int a) {
  const char *end = nullptr;
  int error = 0;
  T value = f(s.data(), s.size(), a, &end, &error);
  std::cout.flush();
  printf(" %s:%d:%d", std::to_string(value).c_str(), (int)(end - s.data()), error);
}
static void page(const CHARSET_INFO *c, unsigned number) {
  uint64_t hash = 14695981039346656037ULL;
  for (unsigned wc = number * 256; wc < number * 256 + 256; wc++) {
    uint8_t ch[8], weights[128] = {0};
    int len = c->cset->wc_mb(c, wc, ch, ch + 8);
    if (len < 0) len = 0;
    string one((char *)ch, len);
    size_t n = c->coll->strnxfrm(c, weights, sizeof(weights), 1, ch, len, 0);
    int ctype;
    c->cset->ctype(c, &ctype, ch, ch + len);
    string all = string((char *)weights, n) + change(c, one, true) + change(c, one, false) + (char)ctype;
    for (unsigned char b : all) hash = (hash ^ b) * 1099511628211ULL;
  }
  printf("p %u %u %lx\n", c->number, number, hash);
}
int main() {
  mysql::collation::initialize();
  string kind;
  unsigned id;
  while (std::cin >> kind >> id) {
    const CHARSET_INFO *c = mysql::collation::find_by_id(id);
    if (kind == "p") {
      unsigned number;
      std::cin >> number;
      page(c, number);
      std::cin.ignore(100, '\n');
      continue;
    }
    string a = text(), b = text(), pattern = text();
    unsigned to_id, weights, flags, base;
    std::cin >> to_id;
    const CHARSET_INFO *to = mysql::collation::find_by_id(to_id);
    string num = text();
    size_t len, nchars;
    int w_one, w_many;
    std::cin >> len >> weights >> flags >> nchars >> base >> w_one >> w_many;
    std::cin.ignore(1000000, '\n');
    U pa = (U)a.data(), pb = (U)b.data();
    const char *ca = a.data(), *cb = b.data(), *cp = pattern.data();
    printf("s %u", id);
    printf(" %d %d %d", sign(c->coll->strnncoll(c, pa, a.size(), pb, b.size(), false)),
           sign(c->coll->strnncoll(c, pa, a.size(), pb, b.size(), true)),
           sign(c->coll->strnncollsp(c, pa, a.size(), pb, b.size())));
    std::vector<uint8_t> dst(len + 1), lo(len + 1), hi(len + 1);
    size_t n = c->coll->strnxfrm(c, dst.data(), len, weights, pa, a.size(), flags);
    printf(" ");
    put(dst.data(), n);
    printf(" %zu", c->coll->strnxfrmlen(c, a.size() * c->mbmaxlen));
    uint64_t nr1 = 1, nr2 = 4;
    c->coll->hash_sort(c, pa, a.size(), &nr1, &nr2);
    printf(" %lx:%lx", nr1, nr2);
    size_t x = 0, y = 0;
    if (c->coll->like_range(c, cp, pattern.size(), '\\', '_', '%', len, (char *)lo.data(), (char *)hi.data(), &x, &y))
      printf(" none");
    else {
      printf(" %zu:%zu:", x, y);
      put(lo.data(), len);
      put(hi.data(), len);
    }
    printf(" %d", c->coll->wildcmp(c, ca, ca + a.size(), cp, cp + pattern.size(), '\\', w_one, w_many));
    my_match_t m;
    if (c->coll->strstr(c, ca, a.size(), cb, b.size(), &m)) printf(" %u:%u", m.end, m.mb_len); else printf(" none");
    // gb18030_unicode_520_ci has no comparison of names, and that of the wide character sets is an assertion.
    bool no_names = c->mbminlen > 1 || !c->coll->strcasecmp;
    if (no_names) printf(" x"); else printf(" %d", sign(c->coll->strcasecmp(c, a.c_str(), b.c_str())));
    printf(" %zu %zu", c->cset->numchars(c, ca, ca + a.size()), c->cset->charpos(c, ca, ca + a.size(), nchars));
    int error;
    n = c->cset->well_formed_len(c, ca, ca + a.size(), nchars, &error);
    printf(" %zu:%d %zu %d", n, error, c->cset->lengthsp(c, ca, a.size()), c->coll->propagate(c, pa, a.size()));
    for (bool upper : {true, false}) {
      string s = change(c, a, upper);
      printf(" ");
      put(s.data(), s.size());
    }
    for (bool upper : {true, false}) {
      printf(" ");
      if (no_names) { printf("x"); continue; }
      string s = change_name(c, a, upper);
      put(s.data(), s.size());
    }
    std::vector<char> converted(a.size() * to->mbmaxlen + 1);
    unsigned errors = 0;
    n = my_convert(converted.data(), converted.size() - 1, to, ca, a.size(), c, &errors);
    printf(" ");
    put(converted.data(), n);
    printf("%u", errors);
    n = 0;
    bool candidate = my_is_prefixidx_cand(c, cp, cp + pattern.size(), '\\', '%', &n);
    printf(" %d:%zu", candidate, n);
#define PARSE(type, f) \
  parse<type>([&](const char *s, size_t l, int v, const char **e, int *err) { return c->cset->f(c, s, l, v, e, err); }, num, base)
    PARSE(long, strntol); PARSE(unsigned long, strntoul); PARSE(long long, strntoll); PARSE(unsigned long long, strntoull);
    for (int is_unsigned : {0, 1})
      parse<unsigned long long>([&](const char *s, size_t l, int v, const char **e, int *err)
                                { return c->cset->strntoull10rnd(c, s, l, v, e, err); }, num, is_unsigned);
    printf(" %zu %zu\n", c->cset->scan(c, ca, ca + a.size(), MY_SEQ_SPACES),
           c->cset->scan(c, num.c_str(), num.c_str() + num.size(), MY_SEQ_INTTAIL));
  }
}
"""
FIELDS = ("strnncoll", "prefix", "strnncollsp", "strnxfrm", "strnxfrmlen", "hash_sort", "like_range", "wildcmp", "strstr", "strcasecmp",
          "numchars", "charpos", "well_formed_len", "lengthsp", "propagate", "caseup", "casedn", "caseup_str", "casedn_str", "my_convert",
          "prefixidx", "strntol", "strntoul", "strntoll", "strntoull", "rnd", "rnd unsigned", "scan spaces", "scan inttail")


def main():
    src, build, rust = (pathlib.Path(a).resolve() for a in sys.argv[1:4])
    count = sys.argv[4] if len(sys.argv) > 4 else "300"
    program = build_program(src, build, "compare_collations", MAIN)
    ours = subprocess.run([rust, count], stdout=subprocess.PIPE, check=True).stdout
    theirs = subprocess.run([program], input=ours, stdout=subprocess.PIPE, check=False).stdout.decode().splitlines()
    ours = ours.decode().splitlines()
    names = {line.split("\t")[2]: line.split("\t")[0] for line in
             (pathlib.Path(__file__).resolve().parent.parent / "crates/strings/tests/collations.tsv").read_text().splitlines()}
    lines, wrong, examples = collections.Counter(), collections.Counter(), {}
    for own, his in zip(ours, theirs):
        collation = own.split(" ", 2)[1]
        lines[collation] += 1
        if own.startswith("p"):
            fields = [] if own == his else ["weights or case of the page"]
            operands, got, want = own, [own], [his]
        else:
            operands, _, results = own.partition(" = ")
            got, want = results.split(), his.split()[2:]
            fields = [n for n, g, w in zip(FIELDS, got, want, strict=True) if w not in (g, "x")]
        if fields:
            wrong[collation] += 1
        for field in fields:
            i = FIELDS.index(field) if field in FIELDS else 0
            examples.setdefault(field, (collation, operands, got[i], want[i]))
    for field, (collation, operands, got, want) in examples.items():
        print(f"{field}: {names.get(collation, collation)}\n  {operands[:300]}\n  ours  {got[:200]}\n  MySQL {want[:200]}")
    for collation in lines:
        if wrong[collation]:
            print(f"{names.get(collation, collation)}: {wrong[collation]} of {lines[collation]} lines differ")
    print(f"{len(lines)} collations, {len(ours)} lines, {len(theirs)} of MySQL, {sum(wrong.values())} differ")
    return bool(wrong) or len(ours) != len(theirs)


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Compares crates/mysys with MySQL's own code on pseudo-random operands.

Usage: oracle.py MYSQL_SOURCE_DIR BUILD_DIR RUST_PROGRAM [COUNT]
RUST_PROGRAM is the built example `oracle` of the crate. The C++ half is below; build_library() builds MySQL's strings
library and what stands beside it (decimal, time) without its build system, and serves the other tools too.
"""
import concurrent.futures
import pathlib
import subprocess
import sys

CONFIG = """#pragma once
#define SIZEOF_VOIDP 8
#define SIZEOF_CHARP 8
#define SIZEOF_LONG 8
#define SIZEOF_SHORT 2
#define SIZEOF_INT 4
#define SIZEOF_LONG_LONG 8
#define SIZEOF_TIME_T 8
#define SIZEOF_OFF_T 8
#define HAVE_ALLOCA_H 1
#define HAVE_ARPA_INET_H 1
#define HAVE_NETINET_IN_H 1
#define HAVE_SYS_TIME_H 1
#define HAVE_UNISTD_H 1
#define HAVE_ULONG 1
#define HAVE_UINT 1
#define HAVE_STRUCT_TIMESPEC 1
"""

MAIN = r"""
#include <cstdio>
#include <cstring>
#include <string>
#include "decimal.h"
#include "mysql/strings/dtoa.h"
#include "mysql/strings/my_strtoll10.h"
typedef unsigned long long u64;
u64 st = 88172645463325252ULL;
u64 next() { st ^= st << 13; st ^= st >> 7; st ^= st << 17; return st; }
u64 below(u64 n) { return next() % n; }
void digits(u64 n, std::string &s) {
  u64 style = below(4);
  for (u64 i = 0; i < n; i++) {
    int d;
    if (style == 0) d = below(2) ? 9 : 0;
    else if (style == 1 && below(4) != 0) d = 0;
    else d = below(10);
    s += '0' + d;
  }
}
std::string number() {
  std::string s;
  if (below(3) == 0) s += '-';
  static const int I[] = {12, 45, 85, 3}, F[] = {6, 32, 45, 80};
  u64 k = below(4);
  digits(below(I[k]), s);
  if (below(4) != 0) { s += '.'; digits(below(F[k]), s); }
  if (below(6) == 0) s += "e" + std::to_string((long long)below(120) - 60);
  return s;
}
struct D : decimal_t { decimal_digit_t b[9]; D() { zero(); } void zero() { len = 9; buf = b; memset(b, 0, 36); decimal_make_zero(this); }
  D &operator=(const D &o) { memcpy(b, o.b, 36); intg = o.intg; frac = o.frac; sign = o.sign; return *this; } };
void show(int e, D &d) {
  char s[100]; int l = 85; decimal2string(&d, s, &l);
  printf(" %d:%s:%d:%d", e, s, d.intg, d.frac);
}
void put(size_t len, bool err, const char *b) { printf(" %.*s%s", (int)len, b, err ? "!" : ""); }
int main(int argc, char **argv) {
  static const double T[] = {1.0, 10.0, 100.0, 1e3, 1e5, 1e9, 1e12};
  for (int n = atoi(argv[1]); n > 0; n--) {
    std::string sa = number(), sb = number();
    printf("%s %s", sa.c_str(), sb.c_str());
    D a, b, c;
    const char *end = sa.data() + sa.size();
    int e = string2decimal(sa.data(), &a, &end);
    show(e, a); printf(" %d", (int)(end - sa.data()));
    end = sb.data() + sb.size(); string2decimal(sb.data(), &b, &end);
    e = decimal_add(&a, &b, &c); show(e, c);
    e = decimal_sub(&a, &b, &c); show(e, c);
    e = decimal_mul(&a, &b, &c);
    show(e, c);
    c.zero(); e = decimal_div(&a, &b, &c, below(31)); show(e, c);
    c.zero(); e = decimal_mod(&a, &b, &c); show(e, c);
    printf(" %d", decimal_cmp(&a, &b));
    int scale = (int)below(60) - 25;
    for (auto m : {TRUNCATE, HALF_EVEN, HALF_UP}) {
      e = decimal_round(&a, &c, scale, m); show(e, c);
      c = a; e = decimal_round(&c, &c, scale, m); show(e, c);
    }
    e = decimal_round(&a, &c, 0, CEILING); show(e, c);
    e = decimal_round(&a, &c, 0, FLOOR); show(e, c);
    c = a; e = decimal_shift(&c, (int)below(100) - 50); show(e, c);
    long long ll; unsigned long long ull; lldiv_t dv;
    e = decimal2longlong(&a, &ll); printf(" %d:%lld", e, ll);
    e = decimal2ulonglong(&a, &ull); printf(" %d:%llu", e, ull);
    e = decimal2lldiv_t(&a, &dv); printf(" %d:%lld:%lld %d", e, dv.quot, dv.rem, decimal_actual_fraction(&a));
    int frac = below(31), prec = frac + (int)below(36); if (prec < 1) prec = 1;
    unsigned char bin[40] = {0};
    e = decimal2bin(&a, bin, prec, frac); printf(" %d:", e);
    for (int i = 0; i < decimal_bin_size(prec, frac); i++) printf("%02x", bin[i]);
    e = bin2decimal(bin, &c, prec, frac, false); show(e, c);
    e = bin2decimal(bin, &c, prec, frac, true); show(e, c);
    char buf[400]; int l = 4 + below(40);
    e = decimal2string(&a, buf, &l); printf(" %d:%.*s", e, l, buf);
    double x; u64 bits;
    switch (below(5)) {
      case 0: case 1: bits = next(); memcpy(&x, &bits, 8); break;
      case 2: x = (double)below(1000000); x /= T[below(7)]; break;
      case 3: bits = below(2047) << 52; memcpy(&x, &bits, 8); break;
      default: bits = next(); bits >>= 12 + below(50); memcpy(&x, &bits, 8);
    }
    memcpy(&bits, &x, 8); printf(" |%016llx", bits);
    int width = 1 + below(30); bool err = false; size_t len;
    len = my_gcvt(x, MY_GCVT_ARG_DOUBLE, FLOATING_POINT_BUFFER - 1, buf, &err); put(len, err, buf);
    len = my_gcvt(x, MY_GCVT_ARG_DOUBLE, 17, buf, &err); put(len, err, buf);
    len = my_gcvt(x, MY_GCVT_ARG_DOUBLE, width, buf, &err); put(len, err, buf);
    len = my_gcvt(x, MY_GCVT_ARG_FLOAT, 12, buf, &err); put(len, err, buf);
    len = my_fcvt(x, below(31), buf, &err); put(len, err, buf);
    len = my_fcvt_compact(x, buf, &err); put(len, err, buf);
    std::string t = number();
    if (below(3) == 0) t += "E" + std::to_string((long long)below(720) - 360);
    end = t.data() + t.size(); double d = my_strtod(t.data(), &end, &e); memcpy(&bits, &d, 8);
    printf(" %s %016llx:%d:%d", t.c_str(), bits, (int)(end - t.data()), e != 0);
    end = t.data() + t.size(); ll = my_strtoll10(t.data(), &end, &e);
    printf(" %lld:%d:%d\n", ll, (int)(end - t.data()), e);
  }
}
"""


def flags(src, build):
    return ["-std=c++20", "-O1", "-w", "-DDISABLE_MYSQL_THREAD_H", f"-I{build}/inc"] + [
        f"-I{src}/{d}" for d in (".", "include", "strings", "libs", "mysys")
    ]


def build_library(src, build):
    """Builds BUILD_DIR/liboracle.a once; returns its path."""
    lib = build / "liboracle.a"
    if lib.exists():
        return lib
    (build / "inc").mkdir(parents=True, exist_ok=True)
    (build / "obj").mkdir(exist_ok=True)
    (build / "inc/my_config.h").write_text(CONFIG)
    subprocess.run(["g++", *flags(src, build), src / "strings/uca9-dump.cc", "-o", build / "uca9dump"], check=True)
    for lang in ("ja", "zh"):
        text = src / f"strings/lang_data/{lang}_hans.txt"
        out = build / f"uca900_{lang}_tbls.cc"
        subprocess.run([build / "uca9dump", lang, f"--in_file={text}", f"--out_file={out}"], check=True)
    skip = {"uca9-dump.cc", "conf_to_src.cc", "dump_map.cc"}
    files = [f for f in sorted((src / "strings").glob("*.cc")) if f.name not in skip]
    files += [src / "mysys" / f for f in ("decimal.cc", "my_time.cc", "my_murmur3.cc")]
    files += [build / "uca900_ja_tbls.cc", build / "uca900_zh_tbls.cc"]
    objects = [build / "obj" / (f.stem + ".o") for f in files]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        jobs = [["g++", *flags(src, build), "-c", f, "-o", o] for f, o in zip(files, objects)]
        list(pool.map(lambda j: subprocess.run(j, check=True), jobs))
    subprocess.run(["ar", "rcs", lib, *objects], check=True)
    return lib


def build_program(src, build, name, source):
    """Compiles a C++ program against the library; returns its path."""
    lib = build_library(src, build)
    (build / f"{name}.cc").write_text(source)
    subprocess.run(["g++", *flags(src, build), "-no-pie", build / f"{name}.cc", lib, "-o", build / name], check=True)
    return build / name


def main():
    src, build, rust = (pathlib.Path(a).resolve() for a in sys.argv[1:4])
    count = sys.argv[4] if len(sys.argv) > 4 else "20000"
    program = build_program(src, build, "ops", MAIN)
    want, got = (subprocess.run([p, count], stdout=subprocess.PIPE, check=False).stdout.splitlines() for p in (program, rust))
    differ = [(w, g) for w, g in zip(want, got) if w != g]
    print(f"{len(want)} lines, {len(got)} of ours, {len(differ)} differ")
    for w, g in differ[:5]:
        for i, (x, y) in enumerate(zip(w.split(), g.split())):
            if x != y:
                print(f"  operands {w.split()[:2]} field {i}: MySQL {x.decode()} ours {y.decode()}")
                break
    return len(differ) > 0 or len(want) != len(got)


if __name__ == "__main__":
    sys.exit(main())

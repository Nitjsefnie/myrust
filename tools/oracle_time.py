#!/usr/bin/env python3
"""Compares the dates and times of crates/mysys with MySQL's own code on pseudo-random operands.

Usage: oracle_time.py MYSQL_SOURCE_DIR BUILD_DIR RUST_PROGRAM [COUNT]
RUST_PROGRAM is the built example `oracle_time` of the crate. What MySQL has in files that need the whole server (time zones, numbers to
times) is cut out of them.
"""
import os
import pathlib
import subprocess
import sys

import oracle

HEAD = r"""
#include <climits>
#include <cstdio>
#include <cstdlib>
#include <algorithm>
#include <limits>
#include <string>
#include "decimal.h"
#include "my_inttypes.h"
#include "my_time.h"
#include "my_temporal.h"
#include "mysys/my_temporal.cc"
#include "sql/tzfile.h"
#define DBUG_TRACE
struct MEM_ROOT { void *Alloc(size_t n) { return malloc(n); } };
bool truncate_mode;
struct { bool is_fsp_truncate_mode() { return truncate_mode; } } *current_thd;
"""

MAIN = r"""
typedef unsigned long long u64;
u64 st = 88172645463325252ULL;
u64 next() { st ^= st << 13; st ^= st >> 7; st ^= st << 17; return st; }
u64 below(u64 n) { return next() % n; }
char pick(const char *s) { return s[below(strlen(s))]; }
void digits(std::string &s, u64 n) { while (n--) s += '0' + below(10); }
void pad2(std::string &s, u64 v) { if (v < 10 && below(5)) s += '0'; s += std::to_string(v); }
void delim(std::string &s, char c) { s += below(12) ? c : pick("-:./ T@\t\n+"); if (!below(40)) s += pick(" -:"); }
void fraction(std::string &s) { if (below(2)) { s += '.'; digits(s, below(10)); } }
void tail(std::string &s) {
  if (!below(4)) { s += pick("+-"); pad2(s, below(16)); s += ':'; pad2(s, below(62)); }
  if (!below(6)) s += pick(" xe+-\n.");
  if (!below(12)) digits(s, 1 + below(2));
}
std::string text() {
  std::string s;
  if (!below(12)) s += pick(" -\t");
  switch (below(5)) {
    case 0: for (u64 n = below(16); n; n--) { if (below(2)) digits(s, 1 + below(4)); else s += pick("-:./ T+e"); } break;
    case 1: case 2:
      if (below(6)) digits(s, 4); else pad2(s, below(100));
      delim(s, '-'); pad2(s, below(14)); delim(s, '-'); pad2(s, below(33));
      if (below(4)) { delim(s, ' '); pad2(s, below(25)); delim(s, ':'); pad2(s, below(61)); delim(s, ':'); pad2(s, below(3) ? 59 : below(61));
        fraction(s); tail(s); }
      break;
    case 3: digits(s, 1 + below(16)); fraction(s); tail(s); break;
    default:
      if (!below(3)) s += '-';
      if (!below(3)) { pad2(s, below(40)); s += ' '; }
      pad2(s, below(3) ? below(24) : below(900)); delim(s, ':'); pad2(s, below(61));
      if (below(4)) { delim(s, ':'); pad2(s, below(2) ? 59 : below(61)); fraction(s); }
      tail(s);
  }
  return s;
}
long long number() {
  std::string s; digits(s, 1 + below(16)); long long n = atoll(s.c_str());
  switch (below(4)) { case 0: return -n;
    case 1: { n = 0; for (u64 m : {10000, 13, 32, 24, 60, 60}) n = n * 100 + below(m); return n; }
    default: return n; }
}
std::string hex(const uchar *p, int n) { std::string s; char b[3]; while (n--) { sprintf(b, "%02x", *p++); s += b; } return s; }
void show(const char *what, const MYSQL_TIME &t) {
  printf("\t%s %u-%u-%u %u:%u:%u.%lu %d %d %d", what, t.year, t.month, t.day, t.hour, t.minute, t.second, t.second_part, t.neg,
         (int)t.time_type, t.time_zone_displacement);
}
void show(const char *what, bool rc, const Time_val &t) { if (rc) printf("\t%s none", what); else printf("\t%s %lld", what, (long long)t.for_comparison()); }
void show(const char *what, bool rc, const Date_val &t) { if (rc) printf("\t%s none", what); else printf("\t%s %d", what, t.for_comparison()); }
void show(const MYSQL_TIME_STATUS &s) {
  auto &d = s.m_deprecation;
  printf(" w%d f%u n%u d%d", s.warnings, s.fractional_digits, s.nanoseconds, (int)d.m_kind);
  if (d.m_kind) printf(" %d %d %d %s", (int)d.m_delim_seen, (int)d.m_colon, d.m_position, hex((const uchar *)d.m_arg, strlen(d.m_arg)).c_str());
}
/* Everything that is reckoned with a good value. */
void work(MYSQL_TIME t, u64 dec) {
  char buf[64]; uchar bin[8]; int w = 0; long long sec; long usec;
  buf[my_TIME_to_str(t, buf, dec)] = 0; printf("\ts %s", buf);
  if (t.time_type == MYSQL_TIMESTAMP_DATETIME_TZ) printf("\tn 0 0"); /* it asserts */
  else printf("\tn %llu %.17g", TIME_to_ulonglong(t), TIME_to_double(t));
  if (t.time_type == MYSQL_TIMESTAMP_TIME) {
    Time_val v(t); show("tv", false, v);
    printf(" %lld %lld %.17g %u %d", (long long)v.to_int_rounded(), (long long)v.to_int_truncated(), v.to_double(), v.actual_decimals(), v.is_adjusted(dec));
    for (bool round : {false, true}) {
      Time_val a = v; a.adjust_fraction(dec, round); show("adj", false, a);
      a.store_time(bin, dec); printf(" %s", hex(bin, 3 + (dec + 1) / 2).c_str());
      Time_val b; Time_val::load_time(bin, dec, &b); show("load", false, b);
    }
    uint oh = below(838), om = below(60), os = below(60), ou = 1 + below(999999);
    Time_val o(oh % 2, oh, om, os, ou), sum = v; bool rc = sum.add(o, below(2)); show("add", rc, sum);
    Interval iv; iv.hour = below(900); iv.minute = below(3) ? 0 : below(60000); iv.second = below(100); iv.second_part = below(2000000); iv.neg = below(2);
    sum = v; rc = sum.add(iv, below(2)); show("addi", rc, sum);
    sum = v; rc = sum.add_nanoseconds_round((long long)below(2000000000) - 1000000000); show("ns", rc, sum);
    MYSQL_TIME r = t; my_time_adjust_frac(&r, dec, below(2)); show("frac", r);
    printf(" %llu", TIME_to_ulonglong_time_round(t));
    uint dy = 1 + below(9998), dm = 1 + below(12), dd = 1 + below(28); MYSQL_TIME d = my_time_set(dy, dm, dd, 0, 0, 0, 0, false, MYSQL_TIMESTAMP_DATE);
    mix_date_and_time(&d, t); show("mix", d);
    return;
  }
  if (t.time_type == MYSQL_TIMESTAMP_DATETIME_TZ) t.time_type = MYSQL_TIMESTAMP_DATETIME;
  long long packed = TIME_to_longlong_datetime_packed(t); printf("\tp %lld", packed);
  MYSQL_TIME r; TIME_from_longlong_datetime_packed(&r, packed); show("u", r);
  bool cut = below(2); r = t; r.time_type = MYSQL_TIMESTAMP_DATETIME;
  bool rc = my_datetime_adjust_frac(&r, dec, &w, cut); show("frac", r); printf(" %d %d", rc, w);
  if (!rc) { long long p = TIME_to_longlong_datetime_packed(r); my_datetime_packed_to_binary(p, bin, dec);
    printf(" %s %lld", hex(bin, 5 + (dec + 1) / 2).c_str(), my_datetime_packed_from_binary(bin, dec)); }
  Date_val d(t.year, t.month, t.day); show("d", false, d);
  for (int f : {8, 16, 32, 56}) printf(" %d", d.check_date(f));
  Interval iv; iv.neg = below(2);
  u64 big = below(8) ? 1 : 1000000;
  iv.year = below(3) ? 0 : below(300 * big); iv.month = below(2) ? 0 : below(500 * big); iv.day = below(2) ? 0 : below(50000 * big);
  Date_val e = d; rc = e.add(iv, below(2)); show("dadd", rc, e);
  iv.hour = below(100 * big); iv.minute = below(3000 * big); iv.second = below(900000 * big); iv.second_part = below(3000000 * big);
  interval_type type = (interval_type)below(INTERVAL_LAST);
  if (t.month != 0 || t.year != 0) {
    r = t; w = 0; rc = date_add_interval(&r, type, iv, &w); printf("\ti%d %d %d", type, rc, w);
    if (!rc) show("", r);
  }
  if (t.month == 0 || t.day == 0) return;
  uint year; uint week = calc_week(t, below(8), &year);
  long day = calc_daynr(t.year, t.month, t.day);
  printf("\tw %u %u %ld %d %d", week, year, day, calc_weekday(day, false), calc_weekday(day, true));
  if (t.day <= 28) { uint y, m, dd; get_date_from_daynr(day, &y, &m, &dd); printf(" %u %u %u", y, m, dd);
    if (d.day_number() <= 3652424) show("dn", false, Date_val(d.day_number())); Date_val l = d; l.set_last_day_of_month(); show("last", false, l); }
  uint p[7], max[] = {9999, 12, 28, 24, 60, 60, 1000000}; for (int i = 0; i < 7; i++) p[i] = (i < 3) + below(max[i]);
  MYSQL_TIME o = my_time_set(p[0], p[1], p[2], p[3], p[4], p[5], p[6], false, MYSQL_TIMESTAMP_DATETIME);
  bool neg = calc_time_diff(t, o, 1, &sec, &usec); printf("\tdiff %d %lld %ld %d", neg, sec, usec, my_time_compare(t, o));
  bool gap = false; long long g = my_system_gmt_sec(t, (my_time_t *)&sec, &gap); printf("\tsys %lld %d", g, gap);
  gap = false; g = TIME_to_gmt_sec(&t, &zone, &gap); printf("\tdb %lld %d", g, gap);
}
int main(int argc, char **argv) {
  static my_time_t ats[] = {-1000000000, -500000000, 0, 300000000, 315532800, 915148800, 1000000000, 1003600000, 1700000000, 4000000000};
  static uchar types[] = {1, 0, 1, 2, 0, 3, 1, 0, 2, 1};
  static TRAN_TYPE_INFO ttis[4] = {};
  static LS_INFO lsis[] = {{78796800, 1}, {94694401, 2}, {94694402, 3}, {915148800, 4}, {1230768003, 3}};
  long off[] = {3600, 7200, -34200, 20700}; for (int i = 0; i < 4; i++) { ttis[i].tt_gmtoff = off[i]; ttis[i].tt_isdst = i == 1; }
  zone.timecnt = 10; zone.typecnt = 4; zone.leapcnt = 5; zone.ats = ats; zone.types = types; zone.ttis = ttis; zone.lsis = lsis;
  MEM_ROOT root; if (prepare_tz_info(&zone, &root)) return 1;
  for (uint i = 0; i <= zone.revcnt; i++) printf("%lld ", (long long)zone.revts[i]);
  printf("\n");
  my_init_time();
  for (int n = atoi(argv[1]); n > 0; n--) {
    std::string s = text(); uint flags = below(3) ? below(64) & ~4 : 0; u64 dec = below(7); int w = 0;
    truncate_mode = flags & 2;
    printf("%s %u", hex((const uchar *)s.data(), s.size()).c_str(), flags);
    MYSQL_TIME a = {}, b = {}, c = {}, d = {}; MYSQL_TIME_STATUS sa, sb;
    bool ra = str_to_datetime(s.data(), s.size(), &a, flags, &sa); show("sd", a); printf(" %d", ra); show(sa);
    if (!ra) { ra = datetime_add_nanoseconds_adjust_frac(&a, sa.nanoseconds, &sa.warnings, truncate_mode); show("ns", a); printf(" %d %d", ra, sa.warnings); }
    bool rb = str_to_time(s.data(), s.size(), &b, &sb, below(8) ? 0 : 64); show("st", b); printf(" %d", rb); show(sb);
    if (!rb) { time_add_nanoseconds_adjust_frac(&b, sb.nanoseconds, &sb.warnings, truncate_mode); show("ns", b); printf(" %d", sb.warnings); }
    if (!ra) work(a, dec);
    if (!rb) work(b, dec);
    long long nr = number(); lldiv_t lld; lld.quot = nr; lld.rem = below(2) ? 0 : below(1000000000); if (nr < 0) lld.rem = -lld.rem;
    printf("\tnr %lld", nr);
    long long i = int_to_datetime(nr, &c, flags, &w); show("id", c); printf(" %lld %d", i, w);
    c = {}; w = 0; bool rc = lldiv_t_to_datetime(lld, &c, flags, &w); show("ld", c); printf(" %d %d", rc, w);
    w = 0; Date_val dv; rc = int_to_date(nr, &dv, flags, &w); show("idd", rc, dv); printf(" %d", w);
    if (below(2)) lld.quot = nr = nr % 9000000;
    w = 0; rc = int_to_time(nr, &d, &w); show("it", d); printf(" %d %d", rc, w);
    d = {}; w = 0; rc = lldiv_t_to_time(lld, &d, &w); show("lt", d); printf(" %d %d", rc, w);
    my_time_t t = below(3) ? (long long)below(2200000000) - 100000000 : ats[below(10)] + (long long)below(7) - 3;
    if (!below(4)) t = lsis[below(5)].ls_trans + (long long)below(5) - 2;
    long offset = ((long)below(1700) - 850) * 60; sec_to_TIME(&c, t, offset); show("off", c);
    gmt_sec_to_TIME(&c, t, &zone); if (c.second >= 60) c.second = 59; show("db", c);
    my_timeval tv{t, (long long)below(1000000)}; rc = my_timeval_round(&tv, dec); char buf[40];
      buf[my_timeval_to_str(&tv, buf, dec)] = 0; printf("\ttv %s %d", buf, rc);
    if (tv.m_tv_sec >= 0) { uchar bin[8]; my_timestamp_to_binary(&tv, bin, dec); my_timeval back; my_timestamp_from_binary(&back, bin, dec);
      printf(" %s %lld %lld", hex(bin, 4 + (dec + 1) / 2).c_str(), (long long)back.m_tv_sec, (long long)back.m_tv_usec); }
    u64 period = below(1000000);
    printf("\tper %d %llu %llu\n", valid_period(period), (u64)convert_period_to_month(period), (u64)convert_month_to_period(period));
  }
}
"""


def cut(path, start, end):
    """The part of a file from one text up to the next occurrence of another."""
    text = path.read_text()
    text = text[text.index(start):]
    return text[:text.index(end)]


def source(src):
    """The C++ program: what is cut from MySQL's files between HEAD and MAIN."""
    header, common = src / "sql/time_zone_common.h", src / "sql/time_zone_common.cc"
    zones, times = src / "sql/tztime.cc", src / "sql/sql_time.cc"
    parts = [
        cut(header, "typedef struct ttinfo", "/*\n  Finish preparation"),
        cut(common, "bool prepare_tz_info", "/*\n  End of elsie"),
        cut(zones, "static const uint mon_lengths", "/*\n  End of elsie"),
        cut(times, "static bool lldiv_t_to_datetime", "/**"),
        cut(times, "static bool lldiv_t_to_time", "/**"),
        cut(times, "MYSQL_TIME my_time_set", "uint actual_decimals"),
    ]
    return HEAD + "\n".join(parts) + "TIME_ZONE_INFO zone;\n" + MAIN


def main():
    """Runs both programs and prints how many lines differ."""
    src, build, rust = (pathlib.Path(a).resolve() for a in sys.argv[1:4])
    count = sys.argv[4] if len(sys.argv) > 4 else "20000"
    program = oracle.build_program(src, build, "time_ops", source(src))
    env = {**os.environ, "TZ": "Europe/Prague"}
    want, got = (
        subprocess.run([p, count], stdout=subprocess.PIPE, check=False, env=env).stdout.splitlines() for p in (program, rust)
    )
    differ = [(w, g) for w, g in zip(want, got) if w != g]
    print(f"{len(want)} lines, {len(got)} of ours, {len(differ)} differ")
    for w, g in differ[:8]:
        for x, y in zip(w.split(b"\t"), g.split(b"\t")):
            if x != y:
                text = bytes.fromhex(w.split()[0].decode())
                print(f"  {text!r}: MySQL {x.decode()} ours {y.decode()}")
                break
    return len(differ) > 0 or len(want) != len(got)


if __name__ == "__main__":
    sys.exit(main())

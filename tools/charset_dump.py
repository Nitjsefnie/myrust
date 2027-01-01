"""The program that charset_tables.py builds with MySQL's library: it prints the tables of the character sets."""

MAIN = r"""
#include <algorithm>
#include <cassert>
#include <cstdio>
#include <cstring>
#include <map>
#include "mysql/strings/m_ctype.h"
#include "mysql/strings/collations.h"
#include "strings/collations_internal.h"
#include "strings/m_ctype_internals.h"
#include "strings/str_uca_type.h"
#include "template_utils.h"
// The sources themselves, for tables that no function of theirs gives back as they are.
namespace gbk {
#include "strings/ctype-gbk.cc"
}
namespace big5 {
#include "strings/ctype-big5.cc"
}
namespace gb18030 {
#include "strings/ctype-gb18030.cc"
}
#undef IS_END
#undef NEXT_CMP_VALUE
#undef min_sort_char
#undef max_sort_char
namespace czech {
#include "strings/ctype-czech.cc"
}
#undef IS_END
#undef NEXT_CMP_VALUE
#undef min_sort_char
#undef max_sort_char
namespace win1250ch {
#include "strings/ctype-win1250ch.cc"
}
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
// A table of numbers that is mostly zero: `f(i)` for all i below 256 * pages, page by page.
template <class F> static void sparse(const char *csname, const char *what, int pages, F f) {
  printf("sparse %s %s", csname, what);
  for (int page = 0; page < pages; page++) {
    unsigned row[256], any = 0;
    for (int i = 0; i < 256; i++) any |= row[i] = f(page * 256 + i);
    printf(" ");
    for (int i = 0; any && i < 256; i++) printf("%x,", row[i]);
  }
  printf("\n");
}
static unsigned to_uni(const CHARSET_INFO *c, unsigned code) {
  unsigned char s[3] = {(uint8_t)(code >> 8), (uint8_t)code, 0};
  my_wc_t wc = 0;
  if (code >= 0x10000) {
    s[2] = s[1], s[1] = s[0], s[0] = 0x8F;
    return c->cset->mb_wc(c, &wc, s, s + 3) == 3 ? wc : 0;
  }
  if (code < 256) return c->cset->mb_wc(c, &wc, s + 1, s + 3) == 1 ? wc : 0;
  return c->cset->mb_wc(c, &wc, s, s + 2) == 2 ? wc : 0;
}
static unsigned from_uni(const CHARSET_INFO *c, unsigned wc) {
  unsigned char s[4];
  int len = c->cset->wc_mb(c, wc, s, s + 4);
  return len == 1 ? s[0] : len == 2 ? s[0] << 8 | s[1] : len == 3 ? s[1] << 8 | (s[2] & 0x7F) : 0;
}
static void several_bytes() {
  for (const char *name : {"big5_chinese_ci", "sjis_japanese_ci", "cp932_japanese_ci", "euckr_korean_ci", "gb2312_chinese_ci",
                           "gbk_chinese_ci", "ujis_japanese_ci", "eucjpms_japanese_ci"}) {
    const CHARSET_INFO *c = mysql::collation::find_by_name(mysql::collation::Name(name));
    sparse(c->csname, "to_uni", c->mbmaxlen == 3 ? 512 : 256, [&](unsigned code) { return to_uni(c, code); });
    sparse(c->csname, "from_uni", 256, [&](unsigned wc) { return from_uni(c, wc); });
  }
  sparse("gbk", "weights", 256, [](unsigned i) { return isgbkcode(i >> 8, i) ? gbk::gbksortorder(i) : 0; });
#define AT(table, i) ((i) < sizeof(table) / sizeof(*table) ? table[i] : 0)
  sparse("gb18030", "to_uni", 256 + 48, [](unsigned i) -> unsigned {
    if (i >= 0x10000) return AT(gb18030::tab_gb18030_4_uni, i - 0x10000);
    return is_mb_odd(i >> 8) && is_mb_even_2(i) ? gb18030::tab_gb18030_2_uni[((i >> 8) - 0x81) * 192 + (i & 255) - 0x40] : 0;
  });
  sparse("gb18030", "from_uni", 256, [](unsigned wc) -> unsigned {
    if (wc < 0x9FA6) return wc < 0x80 ? 0 : gb18030::tab_uni_gb18030_p1[wc - 0x80];
    if (wc >= 0xE000 && wc < 0xE865) return gb18030::tab_uni_gb18030_p2[wc - 0xE000];
    return wc > 0xF92B ? gb18030::tab_uni_gb18030_p2[wc - 0xE000 - 4295] : 0;
  });
  sparse("gb18030", "weights", 768, [](unsigned i) -> unsigned {
    if (i >= 0x20000) return AT(gb18030::gb18030_4_weight_py_p2, i - 0x20000);
    if (i >= 0x10000) return AT(gb18030::gb18030_4_weight_py_p1, i - 0x10000);
    return is_mb_odd(i >> 8) && is_mb_even_2(i) ? gb18030::get_weight_if_chinese_character(i) & 0xFFFF : 0;
  });
  printf("strokes");
  for (unsigned i = 0xA140, last = 0; i < 0x10000; i++)
    if (big5::big5strokexfrm(i) != last) printf(" %x,%x", i, last = big5::big5strokexfrm(i));
  printf("\n");
  const uint8_t *czech[] = {czech::literal0, czech::literal1, czech::literal2, czech::literal3};
  for (auto p : czech) {
    printf("czech");
    for (int i = 0; i < 256; i++) printf(" %x", p[i]);
    printf("\n");
  }
  for (auto p : {win1250ch::_sort_order_win1250ch1, win1250ch::_sort_order_win1250ch2, win1250ch::like_range_prefix_max_win1250ch}) {
    printf("win1250ch");
    for (int i = 0; i < 256; i++) printf(" %x", p[i]);
    printf("\n");
  }
}
int main() {
  mysql::collation::initialize();
  several_bytes();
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
    // tis620 has both directions only in tables of its own, latin1 the reverse one: here they are asked character by character.
    static uint16_t tis620[256];
    const uint16_t *tab_to_uni = strcmp(c->csname, "tis620") ? c->tab_to_uni : tis620;
    if (fresh(tab_to_uni)) {
      printf("touni %d", id(tab_to_uni));
      for (int i = 0; i < 256; i++) {
        if (tab_to_uni == tis620) tis620[i] = to_uni(c, i);
        printf(" %x", tab_to_uni[i]);
      }
      printf("\n");
    }
    const void *from_uni = c->tab_from_uni;
    if (!from_uni && tab_to_uni) {
      from_uni = reinterpret_cast<const char *>(tab_to_uni) + 1;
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
    printf("collation %u %d %d %d %d %s ", c->number, id(tab_to_uni), id(from_uni), id(c->caseinfo), id(c->uca), c->csname);
    if (c->coll_param && (r || c->coll_param->case_first)) {
      printf("%d", c->coll_param->case_first);
      for (int i = 0; r && i < r->wt_rec_num; i++)
        printf(",%x,%x,%x", r->wt_rec[i].old_wt_bdy.begin, r->wt_rec[i].old_wt_bdy.end, r->wt_rec[i].new_wt_bdy.begin);
    }
    printf("-\n");
  }
}
"""

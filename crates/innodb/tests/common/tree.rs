//! A table `(k VARBINARY(200), a INT, b LONGBLOB, PRIMARY KEY (k), KEY (a))` changed at random through cursors and
//! without transactions, and its model.

use std::collections::{BTreeMap, BTreeSet};

use super::engine::*;
use super::pages::random;
use innodb::btr0btr::*;
use innodb::btr0cur::*;
use innodb::btr0pcur::*;
use innodb::data0data::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::fsp0fsp::*;
use innodb::lob0impl::*;
use innodb::lob0lob::*;
use innodb::lob0purge::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::page0cur::*;
use innodb::page0page::*;
use innodb::rem0rec::*;
use innodb::row0sel::*;
use innodb::row0upd::*;
use innodb::trx0undo::*;
use innodb::univ::*;

pub const FLAGS: u32 = BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG;
pub const SPACE: space_id_t = 91;

/// `(k VARBINARY(200), a INT, b LONGBLOB, PRIMARY KEY (k), KEY (a))`
pub fn table(flags: u32, root: page_no_t, sec: page_no_t) -> dict_table_t {
    let mut def = dict_table_def {
        id: 1,
        name: "t/btree".into(),
        space: SPACE,
        flags,
        ..Default::default()
    };
    let bin = 63 << 16;
    def.cols = vec![
        dict_col_t::new("k", dtype_t::new(DATA_BINARY, bin | DATA_NOT_NULL, 200)),
        dict_col_t::new("a", dtype_t::new(DATA_INT, DATA_NOT_NULL, 4)),
        dict_col_t::new("b", dtype_t::new(DATA_BLOB, bin | DATA_BINARY_TYPE, u32::MAX)),
    ];
    dict_table_add_system_columns(&mut def);
    def.n_instant_cols = def.n_cols;
    let n = def.cols.len();
    (def.initial_col_count, def.current_col_count, def.total_col_count) = (n, n, n);
    let spec = |id, name: &str, typ, page, col| IndexSpec {
        id,
        name: name.into(),
        typ,
        space: SPACE,
        page,
        key: vec![(col, false, 0, true)],
    };
    let specs = [
        spec(11, "PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, root, 0),
        spec(12, "a", 0, sec, 1),
    ];
    dict_table_build(def, &specs)
}

/// Key and value: `a` and the length of `b`, whose bytes follow from both
pub type Model = BTreeMap<Vec<u8>, (u32, usize)>;

pub fn blob(a: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (a as usize + i / 251 + i) as u8).collect()
}

pub fn entry(index: &dict_index_t, k: &[u8], a: u32, len: usize) -> dtuple_t {
    let mut t = dtuple_t::new(index.n_fields);
    let n = index.n_fields;
    dict_index_copy_types(&mut t, index, n);
    let a_bytes = (a ^ 1 << 31).to_be_bytes();
    if index.is_clustered() {
        t.set_field(0, Some(k));
        t.set_field(1, Some(&[0, 0, 0, 0, 0, 9]));
        t.set_field(2, Some(&[0x80, 0, 0, 0, 0, 0, 0]));
        t.set_field(3, Some(&a_bytes));
        t.set_field(4, Some(&blob(a, len)));
    } else {
        t.set_field(0, Some(&a_bytes));
        t.set_field(1, Some(k));
    }
    t
}

pub fn search_key(index: &dict_index_t, entry: &dtuple_t) -> dtuple_t {
    let n = index.n_unique_in_tree();
    let mut t = dtuple_t::new(n);
    (0..n).for_each(|i| t.copy_field(i, entry, i));
    t
}

/// Runs `f` with the leaf latched, and if that is not enough with the tree.
pub fn at<T>(
    index: &dict_index_t,
    key: &dtuple_t,
    intention: u32,
    mut f: impl FnMut(&mut mtr_t, &mut btr_pcur_t, bool) -> DbResult<Option<T>>,
) -> T {
    log_sys().free_check();
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open(&mut mtr, index, key, PAGE_CUR_LE, BTR_MODIFY_LEAF).unwrap();
    if let Some(r) = f(&mut mtr, &mut pcur, false).unwrap() {
        return r;
    }
    mtr.restart();
    pcur.open(&mut mtr, index, key, PAGE_CUR_LE, BTR_MODIFY_TREE | intention)
        .unwrap();
    f(&mut mtr, &mut pcur, true).unwrap().expect("nothing else to try")
}

pub fn insert(index: &dict_index_t, mut entry: dtuple_t) {
    let key = search_key(index, &entry);
    let mut offsets = Offsets::new();
    let big = at(index, &key, BTR_LATCH_FOR_INSERT, |mtr, pcur, tree| {
        let c = &mut pcur.btr_cur;
        // Before the first record of a page the count comes from the pointer above.
        assert!(
            c.low_match < index.n_unique_in_tree() || page_rec_is_infimum(c.rec),
            "a duplicate"
        );
        let big = match btr_cur_optimistic_insert(mtr, FLAGS, index, c, &mut offsets, &mut entry, None) {
            Ok((_, big)) => big,
            Err(dberr_t::DB_FAIL) if !tree => return Ok(None),
            Err(dberr_t::DB_FAIL) => {
                btr_cur_pessimistic_insert(mtr, FLAGS, index, c, &mut offsets, &mut entry, None)?.1
            }
            Err(e) => return Err(e),
        };
        if !index.is_clustered() {
            let (page, log) = mtr.page_mut(c.block);
            page_update_max_trx_id(page, 9, log);
        }
        Ok(Some(big))
    });
    if let Some(big) = big {
        // As `row_ins_index_entry_big_rec`, with the latch of the tree
        log_sys().free_check();
        let mut mtr = mtr_t::start();
        let mut pcur = btr_pcur_t::default();
        pcur.open(&mut mtr, index, &key, PAGE_CUR_LE, BTR_MODIFY_TREE).unwrap();
        pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
        btr_store_big_rec_extern_fields(&mut mtr, index, &mut pcur, &mut offsets, &big, (9, 0)).unwrap();
    }
}

pub fn update(index: &dict_index_t, k: &[u8], a: u32, len: usize) {
    let e = entry(index, k, a, len);
    let mut offsets = Offsets::new();
    at(index, &search_key(index, &e), 0, |mtr, pcur, tree| {
        assert_eq!(pcur.btr_cur.low_match, 1);
        let mut u = upd_t::new();
        for i in [3, 4] {
            u.push(i, index.get_col(i).typ, e.field(i));
        }
        let c = &mut pcur.btr_cur;
        if !tree {
            return match btr_cur_optimistic_update(mtr, FLAGS, index, c, &mut offsets, &mut u, 0, None, 9) {
                Ok(()) => Ok(Some(())),
                Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW | dberr_t::DB_ZIP_OVERFLOW) => Ok(None),
                Err(e) => Err(e),
            };
        }
        let flags = FLAGS | BTR_KEEP_POS_FLAG;
        let big = btr_cur_pessimistic_update(mtr, flags, index, pcur, &mut offsets, &mut u, 0, None, 9, 0)?;
        if let Some(big) = big {
            btr_store_big_rec_extern_fields(mtr, index, pcur, &mut offsets, &big, (9, 0))?;
        }
        Ok(Some(()))
    });
}

pub fn delete(index: &dict_index_t, entry: &dtuple_t) {
    at(
        index,
        &search_key(index, entry),
        BTR_LATCH_FOR_DELETE,
        |mtr, pcur, tree| {
            assert_eq!(pcur.btr_cur.low_match, index.n_unique_in_tree());
            if !tree {
                return Ok(btr_cur_optimistic_delete(mtr, index, &mut pcur.btr_cur)?.then_some(()));
            }
            let mut offsets = Offsets::new();
            pcur.btr_cur.get_offsets(mtr, index, &mut offsets);
            let why = lob_purge_t {
                trx_id: 9,
                undo_no: 0,
                rollback: false,
                rec_type: TRX_UNDO_DEL_MARK_REC,
            };
            free_externally_stored_fields(mtr, index, pcur, &offsets, &why)?;
            btr_cur_pessimistic_delete(mtr, false, index, &mut pcur.btr_cur, 0, false)?;
            Ok(Some(()))
        },
    );
}

/// One step that a crash leaves done or not done, but for external values
#[derive(Clone, Debug)]
pub enum Op {
    InsertClust(Vec<u8>, u32, usize),
    UpdateClust(Vec<u8>, u32, usize),
    DeleteClust(Vec<u8>, u32),
    InsertSec(Vec<u8>, u32),
    DeleteSec(Vec<u8>, u32),
}

/// The steps of a thread, which changes keys that begin with its number.
pub fn plan(thread: u8, mut seed: u64, steps: usize, model: &mut Model, mut f: impl FnMut(Op)) {
    let r = &mut seed;
    let mut next = 0u32;
    for step in 0..steps {
        let len = match random(r) % 100 {
            0..88 => random(r) % 120,
            88..98 => srv_page_size() / 8 + random(r) % (srv_page_size() / 2),
            _ => random(r) % 60_000,
        };
        let a = random(r) as u32 % 1000;
        let grow = random(r) % 100 < if step < steps * 2 / 3 { 65 } else { 15 };
        if grow || model.is_empty() {
            let mut k = vec![thread];
            if step % 3 == 0 {
                // In rising order
                next += 1;
                k.extend_from_slice(&next.to_be_bytes());
            } else {
                k.push(1 + random(r) as u8 % 250);
                k.extend((0..random(r) % 190).map(|_| random(r) as u8));
            }
            if model.contains_key(&k) {
                continue;
            }
            f(Op::InsertClust(k.clone(), a, len));
            f(Op::InsertSec(k.clone(), a));
            model.insert(k, (a, len));
            continue;
        }
        let from = [thread, random(r) as u8, random(r) as u8];
        let k = model.range(from.to_vec()..).next().or(model.iter().next()).unwrap();
        let (k, (old_a, _)) = (k.0.clone(), *k.1);
        f(Op::DeleteSec(k.clone(), old_a));
        if random(r) % 100 < 40 {
            f(Op::UpdateClust(k.clone(), a, len));
            f(Op::InsertSec(k.clone(), a));
            model.insert(k, (a, len));
        } else {
            f(Op::DeleteClust(k.clone(), old_a));
            model.remove(&k);
        }
    }
}

pub fn apply(t: &dict_table_t, op: &Op) {
    let (clust, sec) = (&t.indexes[0], &t.indexes[1]);
    match op {
        Op::InsertClust(k, a, len) => insert(clust, entry(clust, k, *a, *len)),
        Op::UpdateClust(k, a, len) => update(clust, k, *a, *len),
        Op::DeleteClust(k, a) => delete(clust, &entry(clust, k, *a, 0)),
        Op::InsertSec(k, a) => insert(sec, entry(sec, k, *a, 0)),
        Op::DeleteSec(k, a) => delete(sec, &entry(sec, k, *a, 0)),
    }
}

/// The rows as the trees have them. A crash may leave an external value half written or half freed: `None`.
#[derive(Default, PartialEq)]
pub struct Trees {
    pub clust: BTreeMap<Vec<u8>, (u32, Option<usize>)>,
    pub sec: BTreeSet<(Vec<u8>, u32)>,
}

impl Trees {
    pub fn of(model: &Model) -> Trees {
        Trees {
            clust: model.iter().map(|(k, v)| (k.clone(), (v.0, Some(v.1)))).collect(),
            sec: model.iter().map(|(k, v)| (k.clone(), v.0)).collect(),
        }
    }

    pub fn read(t: &dict_table_t) -> Trees {
        let mut out = Trees::default();
        row_scan_index(&pool(), &t.indexes[0], |p, rec, offsets| {
            let f = |i| rec_get_nth_field(p, rec, offsets, &t.indexes[0], i).unwrap();
            let a = u32::from_be_bytes(f(3).try_into().unwrap()) ^ 1 << 31;
            let mut b = f(4).to_vec();
            let mut whole = true;
            if offsets.nth_extern(&t.indexes[0], 4) {
                let want = b.len() - BTR_EXTERN_FIELD_REF_SIZE + ref_t::parse(&b).length as usize;
                let mut out = Vec::new();
                btr_copy_externally_stored_field(&pool(), f(4), &mut out)?;
                b = out;
                whole = b.len() == want && b.len() > if t.has_atomic_blobs() { 0 } else { 768 };
            }
            whole = whole && b == blob(a, b.len());
            out.clust.insert(f(0).to_vec(), (a, whole.then_some(b.len())));
            Ok(true)
        })
        .unwrap();
        row_scan_index(&pool(), &t.indexes[1], |p, rec, offsets| {
            let f = |i| rec_get_nth_field(p, rec, offsets, &t.indexes[1], i).unwrap().to_vec();
            let a = u32::from_be_bytes(f(0).try_into().unwrap()) ^ 1 << 31;
            assert!(out.sec.insert((f(1), a)), "twice in the secondary index");
            Ok(true)
        })
        .unwrap();
        out
    }
}

pub fn validate(t: &dict_table_t) {
    t.indexes.iter().for_each(|i| btr_validate_index(i).unwrap());
    fsp_validate(&fil_space_get(t.space).unwrap()).unwrap();
}

pub fn check(t: &dict_table_t, model: &Model) {
    validate(t);
    let (got, want) = (Trees::read(t), Trees::of(model));
    assert!(
        got == want,
        "{} rows, {} in the model; the first that differs: {:?} {:?}",
        got.clust.len(),
        model.len(),
        got.clust.iter().zip(&want.clust).find(|(g, w)| g != w),
        got.sec.iter().zip(&want.sec).find(|(g, w)| g != w)
    );
}

//! Trees changed at random from several threads, through cursors and without transactions, against a model; then a
//! crash, recovery and the same comparison.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::engine::*;
use common::pages::random;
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

const FLAGS: u32 = BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG;
const SPACE: space_id_t = 91;

/// `(k VARBINARY(200), a INT, b LONGBLOB, PRIMARY KEY (k), KEY (a))`
fn table(flags: u32, root: page_no_t, sec: page_no_t) -> dict_table_t {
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
type Model = BTreeMap<Vec<u8>, (u32, usize)>;

fn blob(a: u32, len: usize) -> Vec<u8> {
    (0..len).map(|i| (a as usize + i / 251 + i) as u8).collect()
}

fn entry(index: &dict_index_t, k: &[u8], a: u32, len: usize) -> dtuple_t {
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

fn search_key(index: &dict_index_t, entry: &dtuple_t) -> dtuple_t {
    let n = index.n_unique_in_tree();
    let mut t = dtuple_t::new(n);
    (0..n).for_each(|i| t.copy_field(i, entry, i));
    t
}

/// Goes through the tree in both directions while others change it: the keys have to come in order.
fn read_along(index: &Arc<dict_index_t>, stop: &std::sync::atomic::AtomicBool) {
    let mut forth = true;
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let mut mtr = mtr_t::start();
        let mut pcur = btr_pcur_t::default();
        pcur.open_at_side(&mut mtr, forth, index, BTR_SEARCH_LEAF).unwrap();
        let (mut last, mut n) = (None::<Vec<u8>>, 0);
        let mut offsets = Offsets::new();
        while if forth {
            pcur.move_to_next_user_rec(&mut mtr, index).unwrap()
        } else {
            pcur.move_to_prev_user_rec(&mut mtr, index).unwrap()
        } {
            pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
            let page = mtr.page(pcur.block());
            let key = [0, 1].map(|i| rec_get_nth_field(page, pcur.rec(), &offsets, index, i).unwrap());
            let key = if index.is_clustered() {
                key[0].to_vec()
            } else {
                key.concat()
            };
            if let Some(l) = &last {
                assert!(
                    if forth { *l < key } else { *l > key },
                    "{l:?} and {key:?}, forward: {forth}"
                );
            }
            last = Some(key);
            n += 1;
            if n % 50 == 0 {
                pcur.store_position(&mtr, index);
                mtr.restart();
                // Backwards the record after the lost one comes once more.
                if !pcur.restore_position(&mut mtr, index, BTR_SEARCH_LEAF).unwrap() && !forth {
                    last = None;
                }
            }
        }
        forth = !forth;
    }
}

/// Runs `f` with the leaf latched, and if that is not enough with the tree.
fn at<T>(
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

fn insert(index: &dict_index_t, mut entry: dtuple_t) {
    let key = search_key(index, &entry);
    let mut offsets = Offsets::new();
    let big = at(index, &key, BTR_LATCH_FOR_INSERT, |mtr, pcur, tree| {
        let c = &mut pcur.btr_cur;
        // Before the first record of a page the count comes from the pointer above.
        assert!(
            c.low_match < index.n_unique_in_tree() || page_rec_is_infimum(c.rec),
            "a duplicate"
        );
        match btr_cur_optimistic_insert(mtr, FLAGS, index, c, &mut offsets, &mut entry, None) {
            Ok((_, big)) => Ok(Some(big)),
            Err(dberr_t::DB_FAIL) if !tree => Ok(None),
            Err(dberr_t::DB_FAIL) => {
                btr_cur_pessimistic_insert(mtr, FLAGS, index, c, &mut offsets, &mut entry, None).map(|r| Some(r.1))
            }
            Err(e) => Err(e),
        }
    });
    if let Some(big) = big {
        at(index, &key, 0, |mtr, pcur, _| {
            pcur.btr_cur.get_offsets(mtr, index, &mut offsets);
            btr_store_big_rec_extern_fields(mtr, index, pcur, &mut offsets, &big, (9, 0)).map(Some)
        });
    }
}

fn update(index: &dict_index_t, k: &[u8], a: u32, len: usize) {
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
                Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW) => Ok(None),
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

fn delete(index: &dict_index_t, entry: &dtuple_t) {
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

/// Changes keys that begin with the thread's number.
fn work(t: &dict_table_t, thread: u8, mut seed: u64, steps: usize, model: &mut Model) {
    let r = &mut seed;
    let (clust, sec) = (&t.indexes[0], &t.indexes[1]);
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
            insert(clust, entry(clust, &k, a, len));
            insert(sec, entry(sec, &k, a, 0));
            model.insert(k, (a, len));
            continue;
        }
        let from = [thread, random(r) as u8, random(r) as u8];
        let k = model.range(from.to_vec()..).next().or(model.iter().next()).unwrap();
        let (k, (old_a, _)) = (k.0.clone(), *k.1);
        delete(sec, &entry(sec, &k, old_a, 0));
        if random(r) % 100 < 40 {
            update(clust, &k, a, len);
            insert(sec, entry(sec, &k, a, 0));
            model.insert(k, (a, len));
        } else {
            delete(clust, &entry(clust, &k, old_a, 0));
            model.remove(&k);
        }
    }
}

fn check(t: &dict_table_t, model: &Model) {
    t.indexes.iter().for_each(|i| btr_validate_index(i).unwrap());
    fsp_validate(&fil_space_get(SPACE).unwrap()).unwrap();
    let mut rows = Model::new();
    row_scan_index(&pool(), &t.indexes[0], |p, rec, offsets| {
        let f = |i| rec_get_nth_field(p, rec, offsets, &t.indexes[0], i).unwrap();
        let a = u32::from_be_bytes(f(3).try_into().unwrap()) ^ 1 << 31;
        let mut b = f(4).to_vec();
        if offsets.nth_extern(&t.indexes[0], 4) {
            let mut out = Vec::new();
            btr_copy_externally_stored_field(&pool(), f(4), &mut out)?;
            b = out;
        }
        assert!(b == blob(a, b.len()), "value of {:?}", f(0));
        rows.insert(f(0).to_vec(), (a, b.len()));
        Ok(true)
    })
    .unwrap();
    assert!(rows == *model, "{} rows, {} in the model", rows.len(), model.len());
    let mut pairs = Vec::new();
    row_scan_index(&pool(), &t.indexes[1], |p, rec, offsets| {
        let f = |i| rec_get_nth_field(p, rec, offsets, &t.indexes[1], i).unwrap().to_vec();
        pairs.push((f(1), u32::from_be_bytes(f(0).try_into().unwrap()) ^ 1 << 31));
        Ok(true)
    })
    .unwrap();
    pairs.sort();
    assert!(pairs.into_iter().eq(model.iter().map(|(k, v)| (k.clone(), v.0))));
}

fn walk_backwards(index: &Arc<dict_index_t>, n: usize) {
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, false, index, BTR_SEARCH_LEAF).unwrap();
    let mut count = 0;
    while pcur.move_to_prev_user_rec(&mut mtr, index).unwrap() {
        count += 1;
        if count % 7 == 0 {
            pcur.store_position(&mtr, index);
            mtr.restart();
            assert!(pcur.restore_position(&mut mtr, index, BTR_SEARCH_LEAF).unwrap());
        }
    }
    assert_eq!(count, n);
}

#[test]
fn trees() {
    let dir = TestDir::new(
        "btree",
        std::env::var("INNODB_TEST_PAGE_SIZE").map_or(4096, |v| v.parse().unwrap()),
    );
    let seed = std::env::var("INNODB_TEST_SEED").map_or(0, |v| v.parse().unwrap());
    // REDUNDANT, COMPACT, DYNAMIC
    for (round, flags) in [0, DICT_TF_COMPACT, DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS]
        .into_iter()
        .enumerate()
    {
        let srv = dir.start();
        create_space(SPACE, "./t/btree.ibd");
        let mut mtr = mtr_t::start();
        let comp = flags & DICT_TF_COMPACT != 0;
        let root = btr_create(&mut mtr, DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, comp).unwrap();
        let sec = btr_create(&mut mtr, 0, SPACE, 12, comp).unwrap();
        drop(mtr);
        let t = table(flags, root, sec);
        let mut models: Vec<Model> = vec![Model::new(); 4];
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            t.indexes.iter().for_each(|i| {
                s.spawn(|| read_along(i, &stop));
            });
            let writers = models.iter_mut().enumerate().map(|(n, m)| {
                let (t, seed) = (&t, (round * 100 + n + 1) as u64 + seed * 10000);
                s.spawn(move || work(t, n as u8, seed, 2500, m))
            });
            let ok = writers.collect::<Vec<_>>().into_iter().all(|w| w.join().is_ok());
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(ok);
        });
        let mut model: Model = models.into_iter().flatten().collect();
        check(&t, &model);
        for i in &t.indexes {
            let mut c = btr_cur_t::default();
            btr_cur_open_at_index_side(&mut mtr_t::start(), true, i, 0, BTR_SEARCH_LEAF, &mut c, None).unwrap();
            let leaves = btr_get_size(i, true).unwrap();
            eprintln!(
                "{}: {} rows, height {}, {leaves} pages, space {}",
                i.name,
                model.len(),
                c.tree_height,
                fil_space_get(SPACE).unwrap().size()
            );
        }
        walk_backwards(&t.indexes[0], model.len());
        walk_backwards(&t.indexes[1], model.len());
        log_sys().flush_to_disk();
        srv.crash();

        let srv = dir.start();
        fil_ibd_open(SPACE, "t/btree", "./t/btree.ibd").unwrap();
        let t = table(flags, root, sec);
        check(&t, &model);
        // Down to nothing, so that the levels go again
        for (k, (a, _)) in std::mem::take(&mut model) {
            delete(&t.indexes[0], &entry(&t.indexes[0], &k, a, 0));
            delete(&t.indexes[1], &entry(&t.indexes[1], &k, a, 0));
        }
        check(&t, &model);
        for i in &t.indexes {
            btr_free_if_exists(page_id_t::new(SPACE, i.page), i.id, false).unwrap();
        }
        fsp_validate(&fil_space_get(SPACE).unwrap()).unwrap();
        fil_delete_tablespace(SPACE).unwrap();
        srv.shutdown().unwrap();
    }
}

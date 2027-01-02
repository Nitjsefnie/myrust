//! An R-tree changed at random from several threads, through cursors and without transactions, against a model; then a crash, recovery and
//! the same comparison.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::engine::*;
use common::pages::random;
use common::tree::{FLAGS, SPACE};
use gis::Mbr;
use gis::rtree_support::*;
use innodb::btr0btr::*;
use innodb::btr0cur::*;
use innodb::data0data::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::fsp0fsp::*;
use innodb::gis0rtree::*;
use innodb::gis0sea::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::page0page::*;
use innodb::rem0rec::*;
use innodb::row0sel::*;
use innodb::univ::*;

/// `(k INT, g GEOMETRY NOT NULL, PRIMARY KEY (k), SPATIAL KEY (g))`
fn table(roots: (page_no_t, page_no_t)) -> dict_table_t {
    let mut def = dict_table_def {
        id: 1,
        name: "t/rtree".into(),
        space: SPACE,
        flags: DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS,
        ..Default::default()
    };
    let geometry = dtype_t::new(DATA_GEOMETRY, 63 << 16 | DATA_BINARY_TYPE | DATA_NOT_NULL, u32::MAX);
    def.cols = vec![
        dict_col_t::new("k", dtype_t::new(DATA_INT, DATA_NOT_NULL, 4)),
        dict_col_t::new("g", geometry),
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
        spec(11, "PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, roots.0, 0),
        spec(12, "g", DICT_SPATIAL, roots.1, 1),
    ];
    dict_table_build(def, &specs)
}

type Model = BTreeMap<u32, [u8; MBR_LEN]>;

fn entry(index: &dict_index_t, k: u32, mbr: &[u8]) -> dtuple_t {
    let mut t = dtuple_t::new(index.n_fields);
    dict_index_copy_types(&mut t, index, index.n_fields);
    t.set_field(0, Some(mbr));
    t.set_field(1, Some(&k.to_be_bytes()));
    t
}

fn insert(index: &dict_index_t, k: u32, mbr: &[u8]) {
    let mut e = entry(index, k, mbr);
    let (mut c, mut offsets) = (btr_cur_t::default(), Offsets::new());
    for tree in [false, true] {
        log_sys().free_check();
        let mut mtr = mtr_t::start();
        let grows = match rtr_cur_search_insert(&mut mtr, index, &e, tree, &mut c) {
            Err(dberr_t::DB_FAIL) if !tree => continue,
            r => r.unwrap(),
        };
        assert!(c.low_match < index.n_unique_in_tree(), "a duplicate");
        match btr_cur_optimistic_insert(&mut mtr, FLAGS, index, &mut c, &mut offsets, &mut e, None) {
            Err(dberr_t::DB_FAIL) if !tree => continue,
            Err(dberr_t::DB_FAIL) => {
                btr_cur_pessimistic_insert(&mut mtr, FLAGS, index, &mut c, &mut offsets, &mut e, None).unwrap();
            }
            r => drop(r.unwrap()),
        }
        let (page, log) = mtr.page_mut(c.block);
        page_update_max_trx_id(page, 9, log);
        if grows {
            rtr_ins_enlarge_mbr(&mut mtr, index, c.block, &rtr_get_mbr_from_tuple(&e)).unwrap();
        }
        return;
    }
}

fn delete(index: &dict_index_t, k: u32, mbr: &[u8]) {
    let e = entry(index, k, mbr);
    let mut c = btr_cur_t::default();
    for tree in [false, true] {
        log_sys().free_check();
        let mut mtr = mtr_t::start();
        let found = rtr_cur_locate(&mut mtr, index, &e, tree, false, &mut c).unwrap();
        assert_eq!(found, RTR_FOUND);
        if tree {
            btr_cur_pessimistic_delete(&mut mtr, false, index, &mut c, 0, false).unwrap();
        } else if btr_cur_optimistic_delete(&mut mtr, index, &mut c).unwrap() {
            return;
        }
    }
}

/// Points, small and large rectangles, and some that are equal
fn random_mbr(r: &mut u64) -> [u8; MBR_LEN] {
    let mut at = |n: usize| (random(r) % n) as f64;
    let (x, y) = (at(1000) - 500.0, at(1000) - 500.0);
    let size = [0.0, 3.0, 3.0, 200.0][at(4) as usize];
    write_mbr(&Mbr {
        xmin: x,
        xmax: x + size,
        ymin: y,
        ymax: y + size / 2.0,
    })
}

fn change(index: &dict_index_t, thread: u32, mut seed: u64, steps: usize, model: &mut Model) {
    let r = &mut seed;
    for step in 0..steps {
        let grow = random(r) % 100 < if step < steps * 2 / 3 { 80 } else { 45 };
        let k = (thread << 24) | (random(r) as u32 % 100_000);
        if grow || model.is_empty() {
            if let std::collections::btree_map::Entry::Vacant(v) = model.entry(k) {
                insert(index, k, v.insert(random_mbr(r)));
            }
            continue;
        }
        let k = *model.range(k..).next().or(model.iter().next()).unwrap().0;
        delete(index, k, &model.remove(&k).unwrap());
    }
}

fn check(index: &Arc<dict_index_t>, model: &Model) {
    btr_validate_index(index).unwrap();
    fsp_validate(&fil_space_get(SPACE).unwrap()).unwrap();
    let mut got = Model::new();
    row_scan_index(&pool(), index, |p, rec, offsets| {
        let f = |i| rec_get_nth_field(p, rec, offsets, index, i).unwrap();
        let k = u32::from_be_bytes(f(1).try_into().unwrap());
        assert!(got.insert(k, f(0).try_into().unwrap()).is_none(), "{k} twice");
        Ok(true)
    })
    .unwrap();
    assert!(got == *model, "{} entries, {} in the model", got.len(), model.len());
}

#[test]
fn random_changes_and_a_crash() {
    let env = |n: &str, d| std::env::var(n).map_or(d, |v| v.parse().unwrap());
    let dir = TestDir::new("rtree", env("INNODB_TEST_PAGE_SIZE", 4096));
    let seed = env("INNODB_TEST_SEED", 1) as u64;
    let srv = dir.start();
    create_space(SPACE, "./t/rtree.ibd");
    let mut mtr = mtr_t::start();
    let root = btr_create(&mut mtr, DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, true, None).unwrap();
    let roots = (root, btr_create(&mut mtr, DICT_SPATIAL, SPACE, 12, true, None).unwrap());
    drop(mtr);
    let t = table(roots);
    let mut models = vec![Model::new(); 3];
    std::thread::scope(|s| {
        for (n, m) in models.iter_mut().enumerate() {
            let index = &t.indexes[1];
            s.spawn(move || change(index, n as u32, seed * 10 + n as u64 + 1, 6000, m));
        }
    });
    let mut model: Model = models.into_iter().flatten().collect();
    check(&t.indexes[1], &model);
    // Enough pages for splits, whatever their size
    assert!(btr_get_size(&t.indexes[1], true).unwrap() as usize > 50 * 4096 / srv_page_size());
    log_sys().flush_to_disk();
    srv.crash();

    let srv = dir.start();
    fil_ibd_open(SPACE, "t/rtree", "./t/rtree.ibd").unwrap();
    let t = table(roots);
    check(&t.indexes[1], &model);
    change(&t.indexes[1], 7, seed, 300, &mut model);
    check(&t.indexes[1], &model);
    // Down to nothing, so that the levels go again
    while let Some((k, mbr)) = model.pop_first() {
        delete(&t.indexes[1], k, &mbr);
        if model.len() % 500 == 0 {
            check(&t.indexes[1], &model);
        }
    }
    check(&t.indexes[1], &model);
    srv.shutdown().unwrap();
}

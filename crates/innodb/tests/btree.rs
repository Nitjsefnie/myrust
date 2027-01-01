//! Trees changed at random from several threads, through cursors and without transactions, against a model; then a
//! crash, recovery and the same comparison.

mod common;

use std::sync::Arc;

use common::engine::*;
use common::tree::*;
use innodb::btr0btr::*;
use innodb::btr0cur::*;
use innodb::btr0pcur::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::fsp0fsp::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::rem0rec::*;
use innodb::univ::*;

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
        let root = btr_create(&mut mtr, DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, comp, None).unwrap();
        let sec = btr_create(&mut mtr, 0, SPACE, 12, comp, None).unwrap();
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
                s.spawn(move || plan(n as u8, seed, 2500, m, |op| apply(t, &op)))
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

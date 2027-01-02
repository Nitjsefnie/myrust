//! Rows with geometries under a spatial index: transactions, rollback, purge and a crash against a model; then many sessions at once.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::engine::*;
use common::pages::random;
use common::rows::{DYNAMIC, int, n_records};
use common::tree::validate;
use gis::Mbr;
use gis::rtree_support::*;
use innodb::btr0btr::*;
use innodb::btr0cur::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::lob0lob::*;
use innodb::lock0lock::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;
use innodb::page0cur::*;
use innodb::page0page::*;
use innodb::rem0rec::*;
use innodb::row0ins::*;
use innodb::row0mysql::*;
use innodb::row0sel::*;
use innodb::row0upd::*;
use innodb::sync0rw::*;
use innodb::trx0purge::*;
use innodb::trx0trx::*;
use innodb::univ::*;

const SPACE: space_id_t = 70;

/// `(k INT, g GEOMETRY NOT NULL, PRIMARY KEY (k), SPATIAL KEY (g), KEY (g(30)))`, the last one if `mixed`
fn table(roots: &[page_no_t; 3], mixed: bool) -> Arc<dict_table_t> {
    let mut def = dict_table_def {
        id: SPACE as u64,
        name: "t/rtree_rows".into(),
        space: SPACE,
        flags: DYNAMIC,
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
    let spec = |i: usize, name: &str, typ, col, prefix| IndexSpec {
        id: 701 + i as u64,
        name: name.into(),
        typ,
        space: SPACE,
        page: roots[i],
        key: vec![(col, false, prefix, true)],
    };
    let specs = [
        spec(0, "PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, 0, 0),
        spec(1, "g", DICT_SPATIAL, 1, 0),
        spec(2, "g_2", 0, 1, 30),
    ];
    let t = Arc::new(dict_table_build(def, &specs[..2 + mixed as usize]));
    dict_sys().add(t.clone());
    t
}

fn create() -> [page_no_t; 3] {
    create_space(SPACE, "./t/rtree_rows.ibd");
    let mut mtr = mtr_t::start();
    let mut root = |typ, id| btr_create(&mut mtr, typ, SPACE, id, true, None).unwrap();
    [
        root(DICT_CLUSTERED | DICT_UNIQUE, 701),
        root(DICT_SPATIAL, 702),
        root(0, 703),
    ]
}

/// A line whose ends are the corners of a rectangle, with points between: many make the value an external one.
fn line(x: f64, y: f64, size: f64, points: usize) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 0, 1, 2, 0, 0, 0];
    v.extend_from_slice(&(points as u32 + 2).to_le_bytes());
    let mut push = |x: f64, y: f64| {
        v.extend_from_slice(&x.to_le_bytes());
        v.extend_from_slice(&y.to_le_bytes());
    };
    push(x, y);
    (0..points).for_each(|i| push(x + size * i as f64 / points as f64, y));
    push(x + size, y + size);
    v
}

fn random_line(r: &mut u64) -> Vec<u8> {
    let (x, y) = ((random(r) % 200) as f64, (random(r) % 200) as f64);
    let points = [0, 0, 3, 30, 600, 2000][random(r) % 6];
    line(x, y, [0.0, 1.0, 5.0, 60.0][random(r) % 4], points)
}

fn mbr_of(v: &[u8]) -> Mbr {
    get_mbr_from_store(None, v).unwrap().1
}

type Model = BTreeMap<i32, Vec<u8>>;

#[derive(Default)]
struct Rows(Vec<(i32, Vec<u8>)>);

impl RowSink for Rows {
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()> {
        assert!(index.is_clustered());
        let f = |i| rec_get_nth_field(p, rec, offsets, index, i).unwrap();
        let mut g = f(3).to_vec();
        if offsets.nth_extern(index, 3) {
            g.clear();
            btr_copy_externally_stored_field(&pool(), f(3), &mut g)?;
        }
        let k = u32::from_be_bytes(f(0).try_into().unwrap()) ^ 1 << 31;
        self.0.push((k as i32, g));
        Ok(())
    }
}

struct Session {
    trx: trx_t,
    table: Arc<dict_table_t>,
    prebuilt: row_prebuilt_t,
    ins: ins_node_t,
    upd: upd_node_t,
}

impl Session {
    fn new(table: &Arc<dict_table_t>) -> Self {
        Session {
            trx: trx_t::new(),
            table: table.clone(),
            prebuilt: Default::default(),
            ins: Default::default(),
            upd: Default::default(),
        }
    }

    fn statement(&mut self) {
        self.trx.mark_sql_stat_end();
        self.prebuilt.sql_stat_start = true;
    }

    /// Reads on from `direction`; `f` for each row.
    fn each(
        &mut self,
        mode: page_cur_mode_t,
        matching: row_sel_match_mode_t,
        mut f: impl FnMut(&mut Self, (i32, Vec<u8>)) -> DbResult<()>,
    ) -> DbResult<()> {
        let table = self.table.clone();
        let mut direction = ROW_SEL_FIRST;
        loop {
            let mut rows = Rows::default();
            match self
                .prebuilt
                .row_search_mvcc(&table, &mut self.trx, mode, matching, direction, &mut rows)
            {
                Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => {
                    self.prebuilt.clear_scan();
                    return Ok(());
                }
                Err(dberr_t::DB_DEADLOCK) => {
                    self.trx.rollback()?;
                    return Err(dberr_t::DB_DEADLOCK);
                }
                r => r?,
            }
            direction = ROW_SEL_NEXT;
            f(self, rows.0.pop().unwrap())?;
        }
    }

    /// The rows whose rectangle lies to `key` as `mode` says, in the order of their keys
    fn search(&mut self, mode: page_cur_mode_t, key: &Mbr, lock: u32) -> DbResult<Model> {
        self.statement();
        let p = &mut self.prebuilt;
        (p.index, p.need_to_access_clustered, p.select_lock_type) = (1, true, lock);
        p.search_tuple.reset(0);
        let t = self.table.indexes[1].get_col(0).typ;
        p.search_tuple.push(t, Some(&write_mbr(key)));
        let mut found = Model::new();
        self.each(mode, ROW_SEL_ANY, |_, (k, g)| {
            // From an entry marked deleted and from its twin in another leaf a row can come twice, as in MySQL.
            assert!(found.insert(k, g.clone()).is_none_or(|old| old == g));
            Ok(())
        })?;
        Ok(found)
    }

    fn by_key(&mut self, k: i32, lock: u32, f: impl FnMut(&mut Self, (i32, Vec<u8>)) -> DbResult<()>) -> DbResult<()> {
        self.statement();
        let p = &mut self.prebuilt;
        (p.index, p.need_to_access_clustered, p.select_lock_type) = (0, true, lock);
        p.search_tuple.reset(0);
        p.search_tuple.push(self.table.indexes[0].get_col(0).typ, Some(&int(k)));
        self.each(PAGE_CUR_GE, ROW_SEL_EXACT, f)
    }

    fn insert(&mut self, k: i32, g: &[u8]) -> DbResult<()> {
        self.statement();
        let table = self.table.clone();
        self.ins.reset(&table);
        self.ins.row.set_field(0, Some(&int(k)));
        self.ins.row.set_field(1, Some(g));
        row_insert_for_mysql(&table, &mut self.prebuilt, &mut self.ins, &mut self.trx)
    }

    /// Gives the row another geometry, or deletes it.
    fn change(&mut self, k: i32, g: Option<&[u8]>) -> DbResult<()> {
        let table = self.table.clone();
        self.by_key(k, LOCK_X, |s, _| {
            s.upd.reset();
            s.upd.is_delete = g.is_none();
            if let Some(g) = g {
                let typ = table.first_index().get_col(3).typ;
                s.upd.update.push(3, typ, Some(g));
            }
            row_update_for_mysql(&table, &mut s.prebuilt, &mut s.upd, &mut s.trx)
        })
    }

    fn step(&mut self, r: &mut u64, model: &mut Model, keys: std::ops::Range<i32>) -> DbResult<()> {
        let k = keys.start + random(r) as i32 % keys.len() as i32;
        let Some(old) = model.get(&k) else {
            let g = random_line(r);
            self.insert(k, &g)?;
            model.insert(k, g);
            return Ok(());
        };
        if random(r) % 3 == 0 {
            self.change(k, None)?;
            model.remove(&k);
            return Ok(());
        }
        let g = if random(r) % 4 == 0 {
            // The same rectangle
            let m = mbr_of(old);
            line(m.xmin, m.ymin, m.xmax - m.xmin, [1, 700][random(r) % 2])
        } else {
            random_line(r)
        };
        self.change(k, Some(&g))?;
        model.insert(k, g);
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.trx.rollback().unwrap();
        }
    }
}

/// `n_records` of an R-tree: over the links between the leaves
fn n_entries(index: &dict_index_t) -> usize {
    let (mut mtr, mut offsets, mut n) = (mtr_t::start(), Offsets::new(), 0);
    let mut page_no = index.page;
    while page_no != FIL_NULL {
        let b = btr_block_get(&mut mtr, index, page_no, RW_S_LATCH).unwrap();
        let page = mtr.page(b);
        if page_is_leaf(page) {
            n += page_get_n_recs(page);
            page_no = btr_page_get_next(page);
        } else {
            let first = page_rec_get_next(page, page_get_infimum_offset(page));
            rec_get_offsets(page, first, index, &mut offsets, ULINT_UNDEFINED);
            page_no = btr_node_ptr_get_child_page_no(page, first, &offsets);
        }
    }
    n
}

const EVERYWHERE: Mbr = Mbr {
    xmin: f64::MIN,
    xmax: f64::MAX,
    ymin: f64::MIN,
    ymax: f64::MAX,
};

/// What every relation finds is what a look at every row finds.
fn check(table: &Arc<dict_table_t>, model: &Model, r: &mut u64) {
    validate(table);
    let mut s = Session::new(table);
    assert!(s.search(PAGE_CUR_INTERSECT, &EVERYWHERE, LOCK_NONE).unwrap() == *model);
    for (k, g) in model.iter().take(20) {
        let mut found = None;
        s.by_key(*k, LOCK_NONE, |_, row| {
            found = Some(row.1);
            Ok(())
        })
        .unwrap();
        assert!(found.as_ref() == Some(g), "the row {k}");
    }
    type Relation = fn(&Mbr, &Mbr) -> bool;
    let relations: [(page_cur_mode_t, Relation); 5] = [
        (PAGE_CUR_CONTAIN, |a, b| mbr_contain_cmp(None, a, b)),
        (PAGE_CUR_INTERSECT, |a, b| mbr_intersect_cmp(None, a, b)),
        (PAGE_CUR_WITHIN, |a, b| mbr_within_cmp(None, a, b)),
        (PAGE_CUR_DISJOINT, |a, b| mbr_disjoint_cmp(None, a, b)),
        (PAGE_CUR_MBR_EQUAL, mbr_equal_physically),
    ];
    for _ in 0..4 {
        let key = mbr_of(&random_line(r));
        for (mode, relation) in relations {
            let want: Model = model
                .iter()
                .filter(|(_, g)| relation(&key, &mbr_of(g)))
                .map(|(k, g)| (*k, g.clone()))
                .collect();
            assert!(
                s.search(mode, &key, LOCK_NONE).unwrap() == want,
                "{mode:?} {key:?}: {}",
                want.len()
            );
        }
    }
}

fn env(n: &str, d: usize) -> usize {
    std::env::var(n).map_or(d, |v| v.parse().unwrap())
}

/// One test, for a process has one server.
#[test]
fn rows_of_an_r_tree() {
    rollback_purge_and_crash();
    many_sessions();
}

fn rollback_purge_and_crash() {
    let dir = TestDir::new("rtree_rows", env("INNODB_TEST_PAGE_SIZE", 4096));
    let mut seed = env("INNODB_TEST_SEED", 1) as u64;
    let r = &mut seed;
    let mixed = seed_is_even(*r);
    let mut srv = dir.start();
    srv.rollback_recovered(&dir.cfg).unwrap();
    let roots = create();
    let mut t = table(&roots, mixed);
    let mut model = Model::new();
    for _ in 0..4 {
        let mut s = Session::new(&t);
        for _ in 0..40 {
            let before = model.clone();
            let mut savepoint = None;
            for i in 0..random(r) % 30 {
                s.step(r, &mut model, 0..400).unwrap();
                if i == 5 {
                    s.trx.savepoint("s", 0).unwrap();
                    savepoint = Some(model.clone());
                }
            }
            if let Some(m) = savepoint.filter(|_| random(r) % 3 == 0) {
                s.trx.rollback_to_savepoint("s").unwrap();
                model = m;
            }
            if random(r) % 3 == 0 {
                s.trx.rollback().unwrap();
                model = before;
            } else {
                s.trx.commit().unwrap();
            }
        }
        check(&t, &model, r);
        let mut old = Session::new(&t);
        let seen = old.search(PAGE_CUR_INTERSECT, &EVERYWHERE, LOCK_NONE).unwrap();
        for _ in 0..60 {
            s.step(r, &mut model, 0..400).unwrap();
        }
        s.trx.commit().unwrap();
        purge_sys().purge_all().unwrap();
        assert!(old.search(PAGE_CUR_INTERSECT, &EVERYWHERE, LOCK_NONE).unwrap() == seen);
        old.trx.commit().unwrap();
        purge_sys().purge_all().unwrap();
        for i in &t.indexes {
            let n = if i.is_spatial() { n_entries(i) } else { n_records(i) };
            assert_eq!(n, model.len(), "records of {}", i.name);
        }
        check(&t, &model, r);
        // A transaction in the middle when the server stops
        let committed = model.clone();
        for _ in 0..40 {
            s.step(r, &mut model, 0..400).unwrap();
        }
        model = committed;
        log_sys().flush_to_disk();
        s.trx.forget();
        srv.crash();
        srv = dir.start();
        fil_ibd_open(SPACE, "t/rtree_rows", "./t/rtree_rows.ibd").unwrap();
        t = table(&roots, mixed);
        srv.rollback_recovered(&dir.cfg).unwrap();
        check(&t, &model, r);
    }
    purge_sys().purge_all().unwrap();
    check(&t, &model, r);
    drop(t);
    srv.shutdown().unwrap();
}

fn seed_is_even(seed: u64) -> bool {
    seed.is_multiple_of(2)
}

fn many_sessions() {
    let mut dir = TestDir::new("rtree_sessions", env("INNODB_TEST_PAGE_SIZE", 4096));
    let seed = env("INNODB_TEST_SEED", 1) as u64;
    dir.cfg.purge = true;
    let mut srv = dir.start();
    srv.rollback_recovered(&dir.cfg).unwrap();
    let t = table(&create(), seed_is_even(seed));
    let writer = |n: u64| {
        let (r, t) = (&mut (seed * 100 + n + 1), &t);
        let keys = n as i32 * 1000..n as i32 * 1000 + 300;
        let (mut s, mut model) = (Session::new(t), Model::new());
        s.trx.lock_wait_timeout = Duration::from_secs(5);
        for _ in 0..100 {
            let before = model.clone();
            let done = (|| {
                for _ in 0..random(r) % 12 {
                    s.step(r, &mut model, keys.clone())?;
                    if random(r) % 10 == 0 {
                        // Nobody can change what was found. A new row may appear, as in MySQL: an insert that makes the rectangle of a leaf
                        // grow asks only for the locks on that leaf.
                        let key = mbr_of(&random_line(r));
                        let once = s.search(PAGE_CUR_INTERSECT, &key, LOCK_X)?;
                        let twice = s.search(PAGE_CUR_INTERSECT, &key, LOCK_X)?;
                        assert!(once.iter().all(|(k, g)| twice.get(k) == Some(g)));
                    }
                }
                Ok(())
            })();
            match done {
                Ok(()) if random(r) % 4 > 0 => {
                    s.trx.commit().unwrap();
                    continue;
                }
                Ok(()) | Err(dberr_t::DB_DEADLOCK | dberr_t::DB_LOCK_WAIT_TIMEOUT) => s.trx.rollback().unwrap(),
                Err(e) => panic!("{e}"),
            }
            model = before;
        }
        model
    };
    let reader = || {
        let mut s = Session::new(&t);
        for _ in 0..40 {
            let once = s.search(PAGE_CUR_INTERSECT, &EVERYWHERE, LOCK_NONE).unwrap();
            let twice = s.search(PAGE_CUR_INTERSECT, &EVERYWHERE, LOCK_NONE).unwrap();
            assert!(once == twice, "{} rows, then {} in one view", once.len(), twice.len());
            s.trx.commit().unwrap();
        }
    };
    let model: Model = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4).map(|n| scope.spawn(move || writer(n))).collect();
        scope.spawn(reader);
        writers.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    check(&t, &model, &mut 1);
    drop(t);
    srv.shutdown().unwrap();
}

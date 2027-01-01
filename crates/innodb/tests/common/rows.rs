//! Sessions with transactions on a table `(k INT, a INT NOT NULL, b LONGBLOB, PRIMARY KEY (k), KEY (a))`, or with
//! `UNIQUE KEY (a)`, through what the server will call.

use std::sync::Arc;
use std::time::Duration;

use super::engine::*;
use super::tree::blob;
use innodb::btr0btr::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::lob0lob::*;
use innodb::lock0lock::*;
use innodb::mtr0mtr::*;
use innodb::page0cur::*;
use innodb::rem0rec::*;
use innodb::row0ins::*;
use innodb::row0mysql::*;
use innodb::row0sel::*;
use innodb::row0upd::*;
use innodb::trx0trx::*;
use innodb::univ::*;

pub const DYNAMIC: u32 = DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS;

pub fn rows_table(space: space_id_t, roots: (page_no_t, page_no_t), unique: bool) -> Arc<dict_table_t> {
    let mut def = dict_table_def {
        id: space as u64,
        name: "t/rows".into(),
        space,
        flags: DYNAMIC,
        ..Default::default()
    };
    let int = dtype_t::new(DATA_INT, DATA_NOT_NULL, 4);
    def.cols = vec![
        dict_col_t::new("k", int),
        dict_col_t::new("a", int),
        dict_col_t::new("b", dtype_t::new(DATA_BLOB, 63 << 16 | DATA_BINARY_TYPE, u32::MAX)),
    ];
    dict_table_add_system_columns(&mut def);
    def.n_instant_cols = def.n_cols;
    let n = def.cols.len();
    (def.initial_col_count, def.current_col_count, def.total_col_count) = (n, n, n);
    let spec = |id, name: &str, typ, page, col| IndexSpec {
        id: space as u64 * 10 + id,
        name: name.into(),
        typ,
        space,
        page,
        key: vec![(col, false, 0, true)],
    };
    let specs = [
        spec(1, "PRIMARY", DICT_CLUSTERED | DICT_UNIQUE, roots.0, 0),
        spec(2, "a", if unique { DICT_UNIQUE } else { 0 }, roots.1, 1),
    ];
    let t = Arc::new(dict_table_build(def, &specs));
    dict_sys().add(t.clone());
    t
}

pub fn create_rows_table(space: space_id_t, unique: bool) -> Arc<dict_table_t> {
    create_space(space, &format!("./t/rows{space}.ibd"));
    let mut mtr = mtr_t::start();
    let id = space as u64 * 10;
    let root = btr_create(&mut mtr, DICT_CLUSTERED | DICT_UNIQUE, space, id + 1, true, None).unwrap();
    let sec = btr_create(&mut mtr, 0, space, id + 2, true, None).unwrap();
    drop(mtr);
    rows_table(space, (root, sec), unique)
}

pub fn int(v: i32) -> [u8; 4] {
    (v as u32 ^ 1 << 31).to_be_bytes()
}

fn from_int(v: &[u8]) -> i32 {
    (u32::from_be_bytes(v.try_into().unwrap()) ^ 1 << 31) as i32
}

/// Key, `a`, length of `b`
pub type Row = (i32, i32, usize);

#[derive(Default)]
struct Rows(Vec<Row>);

impl RowSink for Rows {
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()> {
        let f = |i| rec_get_nth_field(p, rec, offsets, index, i).unwrap();
        if !index.is_clustered() {
            self.0.push((from_int(f(1)), from_int(f(0)), 0));
            return Ok(());
        }
        let (k, a) = (from_int(f(0)), from_int(f(3)));
        let mut b = f(4).to_vec();
        if offsets.nth_extern(index, 4) {
            b.clear();
            btr_copy_externally_stored_field(&pool(), f(4), &mut b)?;
        }
        assert!(b == blob(k as u32, b.len()), "the value of {k}");
        self.0.push((k, a, b.len()));
        Ok(())
    }
}

pub struct Session {
    pub trx: trx_t,
    pub table: Arc<dict_table_t>,
    /// `BEGIN` was said.
    pub begun: bool,
    prebuilt: row_prebuilt_t,
    ins: ins_node_t,
    upd: upd_node_t,
}

impl Session {
    pub fn new(table: &Arc<dict_table_t>) -> Self {
        let mut trx = trx_t::new();
        trx.lock_wait_timeout = Duration::from_millis(40);
        Session {
            trx,
            table: table.clone(),
            begun: false,
            prebuilt: Default::default(),
            ins: Default::default(),
            upd: Default::default(),
        }
    }

    pub fn begin(&mut self, level: isolation_level_t) {
        self.commit();
        self.trx.isolation_level = level;
        self.begun = true;
    }

    pub fn commit(&mut self) {
        self.trx.commit().unwrap();
        self.begun = false;
    }

    pub fn rollback(&mut self) {
        self.trx.rollback().unwrap();
        self.begun = false;
    }

    fn statement<T>(&mut self, f: impl FnOnce(&mut Self) -> DbResult<T>) -> DbResult<T> {
        self.trx.mark_sql_stat_end();
        self.prebuilt.sql_stat_start = true;
        let r = f(self);
        if r.is_err() {
            self.trx.rollback_last_sql_stat().unwrap();
        }
        if self.trx.isolation_level <= READ_COMMITTED {
            self.trx.close_read_view();
        }
        if !self.begun {
            if r.is_ok() { self.commit() } else { self.rollback() }
        }
        r
    }

    /// Calls `f` for each row with `lo <= column index <= hi`, which is column `k` or `a`.
    fn each(
        &mut self,
        by_a: bool,
        (lo, hi): (i32, i32),
        lock: u32,
        sel: select_mode,
        mut f: impl FnMut(&mut Self, Row) -> DbResult<()>,
    ) -> DbResult<()> {
        let table = self.table.clone();
        let p = &mut self.prebuilt;
        p.index = by_a as usize;
        p.need_to_access_clustered = by_a && lock == LOCK_X;
        (p.select_lock_type, p.select_mode) = (lock, sel);
        let typ = table.cols[0].typ;
        for (t, v) in [(&mut p.search_tuple, lo), (&mut p.stop_tuple, hi)] {
            t.reset(0);
            t.push(typ, Some(&int(v)));
        }
        let exact = if lo == hi { ROW_SEL_EXACT } else { ROW_SEL_ANY };
        let mut direction = ROW_SEL_FIRST;
        loop {
            let mut rows = Rows::default();
            let p = &mut self.prebuilt;
            match p.row_search_mvcc(&table, &mut self.trx, PAGE_CUR_GE, exact, direction, &mut rows) {
                Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => return Ok(()),
                r => row_or_rollback(r, &mut self.trx)?,
            }
            let row = rows.0[0];
            direction = ROW_SEL_NEXT;
            if (if by_a { row.1 } else { row.0 }) > hi {
                self.prebuilt.row_unlock(&table, &self.trx.shared)?;
                return Ok(());
            }
            if self.prebuilt.row_read_type == ROW_READ_DID_SEMI_CONSISTENT {
                // The committed version matches: the row is read again with a lock.
                continue;
            }
            f(self, row)?;
            if exact == ROW_SEL_EXACT && !by_a {
                return Ok(());
            }
        }
    }

    pub fn select(&mut self, by_a: bool, lo: i32, hi: i32, lock: u32, sel: select_mode) -> DbResult<Vec<Row>> {
        let lock = if lock == LOCK_NONE && self.begun && self.trx.isolation_level == SERIALIZABLE {
            LOCK_S
        } else {
            lock
        };
        self.statement(|s| {
            let mut out = Vec::new();
            s.each(by_a, (lo, hi), lock, sel, |_, r| {
                out.push(r);
                Ok(())
            })?;
            Ok(out)
        })
    }

    pub fn read(&mut self, lo: i32, hi: i32) -> DbResult<Vec<Row>> {
        self.select(false, lo, hi, LOCK_NONE, SELECT_ORDINARY)
    }

    pub fn insert(&mut self, (k, a, len): Row) -> DbResult<()> {
        let table = self.table.clone();
        self.statement(|s| {
            s.ins.reset(&table);
            s.ins.row.set_field(0, Some(&int(k)));
            s.ins.row.set_field(1, Some(&int(a)));
            s.ins.row.set_field(2, Some(&blob(k as u32, len)));
            row_insert_for_mysql(&table, &mut s.prebuilt, &mut s.ins, &mut s.trx)
        })
    }

    /// `UPDATE … SET a = a + delta[, k = k + shift][, b = …] WHERE k BETWEEN lo AND hi`; returns how many rows.
    pub fn update(&mut self, lo: i32, hi: i32, delta: i32, shift: i32, len: Option<usize>) -> DbResult<usize> {
        let table = self.table.clone();
        self.statement(|s| {
            // A key that moves would be met again: those rows are read before they are changed.
            let mut rows = Vec::new();
            if shift != 0 {
                s.each(false, (lo, hi), LOCK_X, SELECT_ORDINARY, |_, r| {
                    rows.push(r);
                    Ok(())
                })?;
                for r in &rows {
                    s.each(false, (r.0, r.0), LOCK_X, SELECT_ORDINARY, |s, r| {
                        s.change(&table, r, delta, shift, len)
                    })?;
                }
                return Ok(rows.len());
            }
            let mut n = 0;
            if s.trx.isolation_level <= READ_COMMITTED {
                s.prebuilt.row_read_type = ROW_READ_TRY_SEMI_CONSISTENT;
            }
            let r = s.each(false, (lo, hi), LOCK_X, SELECT_ORDINARY, |s, r| {
                n += 1;
                s.change(&table, r, delta, 0, len)
            });
            s.prebuilt.row_read_type = ROW_READ_WITH_LOCKS;
            r.map(|()| n)
        })
    }

    fn change(
        &mut self,
        table: &dict_table_t,
        (k, a, _): Row,
        delta: i32,
        shift: i32,
        len: Option<usize>,
    ) -> DbResult<()> {
        self.upd.reset();
        self.upd.is_delete = false;
        let u = &mut self.upd.update;
        let mut set = |i: usize, v: &[u8]| u.push(i, table.first_index().get_col(i).typ, Some(v));
        if shift != 0 {
            set(0, &int(k + shift));
        }
        if delta != 0 {
            set(3, &int(a + delta));
        }
        if shift != 0 || len.is_some() {
            set(4, &blob((k + shift) as u32, len.unwrap_or(0)));
        }
        if u.is_empty() {
            return Ok(());
        }
        row_update_for_mysql(table, &mut self.prebuilt, &mut self.upd, &mut self.trx)
    }

    pub fn delete(&mut self, lo: i32, hi: i32) -> DbResult<usize> {
        let table = self.table.clone();
        self.statement(|s| {
            let mut n = 0;
            s.each(false, (lo, hi), LOCK_X, SELECT_ORDINARY, |s, _| {
                n += 1;
                s.upd.reset();
                s.upd.is_delete = true;
                row_update_for_mysql(&table, &mut s.prebuilt, &mut s.upd, &mut s.trx)
            })?;
            Ok(n)
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.trx.rollback().unwrap();
        }
    }
}

/// A deadlock found while reading ends the transaction too.
fn row_or_rollback(r: DbResult<()>, trx: &mut trx_t) -> DbResult<()> {
    if r == Err(dberr_t::DB_DEADLOCK) {
        trx.rollback()?;
    }
    r
}

/// Every record of an index, those marked deleted too: how many there are
pub fn n_records(index: &Arc<dict_index_t>) -> usize {
    use innodb::btr0cur::*;
    use innodb::btr0pcur::*;
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, true, index, BTR_SEARCH_LEAF).unwrap();
    let mut n = 0;
    while pcur.move_to_next_user_rec(&mut mtr, index).unwrap() {
        n += 1;
    }
    n
}

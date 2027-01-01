// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_get_computed_value, innobase_init_vc_templ).

//! Virtual columns that InnoDB needs without a statement that has computed them: purge, older versions of a row, new indexes. Each thread
//! keeps the last tables that it has computed for, and a session that the server's expressions run in.

use crate::ha_innodb::*;
use handler::*;
use innodb::buf0buf::buf_pool;
use innodb::data0data::dtuple_t;
use innodb::db0err::*;
use innodb::dict0mem::*;
use innodb::lob0lob::btr_copy_externally_stored_field;
use innodb::row0row::computed_value;
use innodb::row0sel::row_sel_field_store_in_mysql_format;
use session::{MODE_STRICT_ALL_TABLES, MODE_STRICT_TRANS_TABLES, Reported, Thd};
use std::any::Any;
use std::cell::RefCell;
use std::sync::Arc;

type DdTable = Arc<dyn Any + Send + Sync>;

/// Tables that a thread keeps
const KEPT: usize = 4;

struct Evaluator {
    of: DdTable,
    table: Table,
    /// The stored columns that the expressions read
    base: Vec<Column>,
    virtuals: Vec<Column>,
    wanted: Bitmap,
}

#[derive(Default)]
struct Evaluators {
    thd: Option<Box<Thd>>,
    kept: Vec<Evaluator>,
    /// A new index is filled for a statement in strict mode: a warning is an error (`Strict_error_handler`).
    is_strict: bool,
    /// Why the last computation failed
    error: Option<(u32, Vec<u8>)>,
}

thread_local! {
    static EVALUATORS: RefCell<Evaluators> = RefCell::default();
}

pub(crate) fn init() {
    let _ = computed_value.set(compute);
}

/// What the last `DB_COMPUTE_VALUE_FAILED` of this thread was about
pub(crate) fn take_error() -> Option<(u32, Vec<u8>)> {
    EVALUATORS.with_borrow_mut(|e| e.error.take())
}

/// Computes expressions as the statement of this session would while `f` runs.
pub(crate) fn with_sql_mode<T>(thd: &Thd, f: impl FnOnce() -> T) -> T {
    let sql_mode = thd.variables.sql_mode;
    let own = EVALUATORS.with_borrow_mut(|e| {
        e.is_strict = sql_mode & (MODE_STRICT_ALL_TABLES | MODE_STRICT_TRANS_TABLES) != 0;
        std::mem::replace(&mut e.thd().variables.sql_mode, sql_mode)
    });
    let done = f();
    EVALUATORS.with_borrow_mut(|e| (e.is_strict, e.thd().variables.sql_mode) = (false, own));
    done
}

impl Evaluators {
    fn thd(&mut self) -> &mut Thd {
        self.thd.get_or_insert_with(|| {
            // It is nobody's session: what this thread writes into the log stays its own.
            let own = error_log::thread_id();
            let thd = Box::new(Thd::new(0));
            error_log::set_thread_id(own);
            thd
        })
    }
}

impl Evaluator {
    fn new(thd: &mut Thd, of: &DdTable, def: &dict_table_def) -> Result<Evaluator, Reported> {
        let table = unpack_table(thd, of)?;
        let share = table.share.clone();
        let virtuals = HaInnobase::describe_v_columns(&share, def);
        let mut wanted = Bitmap::new(share.fields.len() as u32);
        let mut left: Vec<u32> = virtuals.iter().map(|c| c.field as u32).collect();
        while let Some(c) = left.pop() {
            if !wanted.is_set(c) {
                wanted.set(c);
                let generator = share.fields[c as usize].gcol_info.as_ref();
                left.extend(generator.iter().flat_map(|g| g.base_columns.iter()));
            }
        }
        let base = HaInnobase::describe_stored_columns(&share, def);
        Ok(Evaluator {
            of: of.clone(),
            base: base.filter(|c| wanted.is_set(c.field as u32)).collect(),
            table,
            virtuals,
            wanted,
        })
    }

    fn compute(&mut self, thd: &mut Thd, def: &dict_table_def, row: &mut dtuple_t) -> DbResult<()> {
        let record = &mut self.table.record[0];
        let mut long = Vec::new();
        for c in &self.base {
            let (t, f) = (&c.templ, &row.fields[c.col]);
            let at = t.mysql_col_offset..t.mysql_col_offset + t.mysql_col_len;
            let Some(mut v) = row.value(f) else {
                record.buf[t.mysql_null_byte_offset] |= t.mysql_null_bit_mask;
                record.buf[at.clone()].copy_from_slice(&self.table.share.default_values.buf[at]);
                continue;
            };
            if f.ext {
                long.clear();
                btr_copy_externally_stored_field(&buf_pool(), v, &mut long)?;
                v = &long;
            }
            record.buf[t.mysql_null_byte_offset] &= !t.mysql_null_bit_mask;
            if !row_sel_field_store_in_mysql_format(&mut record.buf[at], t, v) {
                record.blobs[c.blob].clear();
                record.blobs[c.blob].extend_from_slice(v);
            }
        }
        let generators = self.table.generators.as_mut().ok_or(dberr_t::DB_COMPUTE_VALUE_FAILED)?;
        let computed = generators.update_generated_columns(thd, record, &self.wanted, true);
        computed.map_err(|_| dberr_t::DB_COMPUTE_VALUE_FAILED)?;
        HaInnobase::v_to_tuple(&self.virtuals, def, record, row, true);
        Ok(())
    }
}

/// `innobase_get_computed_value` for all virtual columns that indexes have
fn compute(def: &dict_table_def, row: &mut dtuple_t) -> DbResult<()> {
    let of = def.vc_templ.0.as_ref().ok_or(dberr_t::DB_COMPUTE_VALUE_FAILED)?;
    EVALUATORS.with_borrow_mut(|e| {
        e.thd();
        let (thd, kept) = (e.thd.as_mut().expect("just made"), &mut e.kept);
        let mut done = Err(dberr_t::DB_COMPUTE_VALUE_FAILED);
        let known = kept.iter().position(|k| Arc::ptr_eq(&k.of, of));
        let place = known.or_else(|| {
            let new = Evaluator::new(thd, of, def).ok()?;
            kept.truncate(KEPT - 1);
            kept.insert(0, new);
            Some(0)
        });
        if let Some(i) = place {
            done = kept[i].compute(thd, def, row);
        }
        let warning = thd.da().conditions.first().filter(|_| e.is_strict && done.is_ok());
        if let Some(w) = warning {
            e.error = Some((w.mysql_errno, w.message_text.clone()));
            done = Err(dberr_t::DB_COMPUTE_VALUE_FAILED);
        } else if done.is_err() {
            e.error = thd.da().error().map(|e| (e.mysql_errno, e.message_text.clone()));
        }
        thd.da().reset_status();
        thd.da().reset_conditions();
        done
    })
}

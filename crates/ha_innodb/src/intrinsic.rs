// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (create_table_info_t for intrinsic tables),
// storage/innobase/include/sess0sess.h.

//! The server's own temporary tables that do not fit into memory. InnoDB calls them intrinsic: no dictionary knows them, no transaction
//! has to do with them, and the session finds them by their names.

use crate::dict0dd::column_type;
use crate::hton::innodb_session_t;
use dd::dd_table::get_new_field_type;
use dd::{Column, EnumColumnTypes};
use handler::{Field, FieldKind, HA_NOSAME, HA_NULL_ARE_EQUAL, HA_REVERSE_SORT, TableShare};
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0crea::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::fsp0types::SRV_TMP_SPACE_ID;
use session::Thd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

fn field_type(f: &Field) -> DbResult<dtype_t> {
    let type_ = match &f.kind {
        // Its only value is NULL.
        FieldKind::Null => return Ok(dtype_t::new(DATA_FIXBINARY, DATA_BINARY_TYPE, 0)),
        FieldKind::Blob { packlength } => match packlength {
            1 => EnumColumnTypes::TinyBlob,
            2 => EnumColumnTypes::Blob,
            3 => EnumColumnTypes::MediumBlob,
            _ => EnumColumnTypes::LongBlob,
        },
        _ => get_new_field_type(f.real_type()),
    };
    let precision = match f.kind {
        FieldKind::NewDecimal { precision, .. } => precision,
        _ => 0,
    };
    column_type(&Column {
        type_,
        is_nullable: f.null_bit != 0,
        is_unsigned: f.is_unsigned(),
        collation_id: u64::from(f.charset.number),
        char_length: u64::from(f.field_length),
        datetime_precision: u32::from(f.dec),
        numeric_precision: u32::from(precision),
        numeric_scale: u32::from(f.dec),
        elements: vec![Default::default(); f.typelib().map_or(0, |t| t.count()) as usize],
        ..Default::default()
    })
}

/// Makes the trees of a table and lets the session find it. Its rows are in `GEN_CLUST_INDEX`, as the table has no primary key.
static NEXT_INDEX_ID: AtomicU64 = AtomicU64::new(1 << 48);

pub(crate) fn create(thd: &mut Thd, name: &str, share: &TableShare) -> DbResult<Arc<dict_table_t>> {
    let mut def = dict_table_def {
        name: name.into(),
        space: SRV_TMP_SPACE_ID,
        flags: DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS,
        flags2: DICT_TF2_TEMPORARY | DICT_TF2_INTRINSIC,
        ..Default::default()
    };
    for f in share.fields.iter() {
        def.cols.push(dict_col_t::new(&f.field_name, field_type(f)?));
    }
    let n = def.cols.len();
    (def.initial_col_count, def.current_col_count, def.total_col_count) = (n, n, n);
    dict_table_add_system_columns(&mut def);
    def.n_instant_cols = def.n_cols;
    let spec = |name: &str, typ, key| -> DbResult<IndexSpec> {
        // The dictionary never hears of the tree, so its header does not count it.
        let id = NEXT_INDEX_ID.fetch_add(1, Relaxed);
        Ok(IndexSpec {
            id,
            name: name.into(),
            typ,
            space: SRV_TMP_SPACE_ID,
            page: dict_create_index_tree(SRV_TMP_SPACE_ID, typ & DICT_CLUSTERED, id, true)?,
            key,
        })
    };
    let mut specs = vec![spec(innobase_index_reserve_name, DICT_CLUSTERED, Vec::new())?];
    for key in &share.keys {
        let parts = key.user_parts().iter().map(|p| {
            let typ = &def.cols[usize::from(p.field_index)].typ;
            let whole = !dtype_is_string_type(typ.mtype) || typ.mtype != DATA_BLOB && u32::from(p.length) >= typ.len;
            let prefix = if whole { 0 } else { p.length.into() };
            (
                p.field_index.into(),
                false,
                prefix,
                p.key_part_flag & HA_REVERSE_SORT == 0,
            )
        });
        let flag = |on: bool, flag| if on { flag } else { 0 };
        let typ =
            flag(key.flags & HA_NOSAME != 0, DICT_UNIQUE) | flag(key.flags & HA_NULL_ARE_EQUAL != 0, DICT_NULLS_EQUAL);
        specs.push(spec(&key.name, typ, parts.collect())?);
    }
    let table = Arc::new(dict_table_build(def, &specs));
    let tables = &mut thd.slot::<innodb_session_t>().intrinsic_tables;
    tables.insert(name.into(), table.clone());
    Ok(table)
}

/// `innodb_session_t::lookup_table_handler`
pub(crate) fn find(thd: &mut Thd, name: &str) -> Option<Arc<dict_table_t>> {
    thd.slot::<innodb_session_t>().intrinsic_tables.get(name).cloned()
}

/// `unregister_table_handler`, `row_drop_table_for_mysql`
pub(crate) fn drop_table(thd: &mut Thd, name: &str) -> DbResult<()> {
    match thd.slot::<innodb_session_t>().intrinsic_tables.remove(name) {
        None => Err(dberr_t::DB_TABLE_NOT_FOUND),
        Some(table) => dict_free_trees(&table),
    }
}

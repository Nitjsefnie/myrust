//! Tables of MySQL's, from the dictionary information in their files, opened through the traits of `handler`.
#![allow(dead_code)]

use dd::sdi::{NoTablespaces, deserialize};
use dd::{EnumColumnTypes as T, EnumIndexElementOrder, EnumIndexType, Table as DdTable};
use ha_innodb::*;
use handler::*;
use session::Thd;
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use strings::{SqlString, find_by_id, my_charset_bin};

/// The tables in a tablespace file, each as the dictionary has it
pub fn tables_of(space: u32) -> Vec<DdTable> {
    let sdi = innodb::dict0sdi::dict_sdi_read_all(&innodb::buf0buf::buf_pool(), space).unwrap();
    sdi.unwrap_or_default()
        .iter()
        .filter_map(|(_, _, json)| deserialize::<DdTable>("Table", json, &NoTablespaces).ok())
        .collect()
}

fn field_type(t: T) -> FieldType {
    match t {
        T::Date | T::Newdate => FieldType::Date,
        T::Time2 => FieldType::Time2,
        T::Timestamp2 => FieldType::Timestamp2,
        T::Datetime2 => FieldType::Datetime2,
        T::Tiny => FieldType::Tiny,
        T::Short => FieldType::Short,
        T::Long => FieldType::Long,
        T::Int24 => FieldType::Int24,
        T::Longlong => FieldType::Longlong,
        T::Float => FieldType::Float,
        T::Double => FieldType::Double,
        T::Year => FieldType::Year,
        T::Varchar => FieldType::Varchar,
        T::Bit => FieldType::Bit,
        T::Newdecimal => FieldType::Newdecimal,
        T::Enum => FieldType::Enum,
        T::Set => FieldType::Set,
        T::TinyBlob => FieldType::TinyBlob,
        T::MediumBlob => FieldType::MediumBlob,
        T::LongBlob => FieldType::LongBlob,
        T::Blob => FieldType::Blob,
        T::String => FieldType::String,
        T::Geometry => FieldType::Geometry,
        T::Json => FieldType::Json,
        T::Vector => FieldType::Vector,
        t => panic!("{t:?}"),
    }
}

/// `open_table_def`, as far as rows need it. `None` where a key has a part that the server computes.
pub fn share_of(thd: &mut Thd, t: &Arc<DdTable>, hton: &Arc<InnobaseHton>) -> Option<Arc<TableShare>> {
    let mut numbers = Vec::new();
    let mut columns = Vec::new();
    for c in &t.columns {
        numbers.push(columns.len() as u16);
        if c.is_se_hidden() {
            continue;
        }
        let field_type = field_type(c.type_);
        let interval = matches!(field_type, FieldType::Enum | FieldType::Set).then(|| {
            let names = c.elements.iter().map(|e| e.name.as_slice().into()).collect();
            Arc::new(Typelib { names })
        });
        let generator = |stored| {
            let expr = c.generation_expression.as_bytes().to_vec();
            let base_columns = Bitmap::new(0);
            Box::new(ValueGenerator {
                expr,
                stored,
                base_columns,
            })
        };
        columns.push(ColumnDefinition {
            field: FieldDefinition {
                field_type,
                field_length: c.char_length as u32,
                charset: find_by_id(c.collation_id as u32).unwrap_or(my_charset_bin),
                interval,
                field_name: &c.name,
                is_nullable: c.is_nullable,
                is_zerofill: c.is_zerofill,
                is_unsigned: c.is_unsigned,
                decimals: match field_type {
                    FieldType::Float | FieldType::Double if c.numeric_scale_null => DECIMAL_NOT_SPECIFIED as u32,
                    FieldType::Newdecimal | FieldType::Float | FieldType::Double => c.numeric_scale,
                    _ => 0,
                },
                auto_flags: if c.is_auto_increment { NEXT_NUMBER } else { 0 },
                treat_bit_as_char: true,
                ..Default::default()
            },
            default_value: (!c.default_value_null).then(|| Cow::Borrowed(&c.default_value[..])),
            gcol_info: c.is_generated().then(|| generator(!c.is_virtual)),
            ..Default::default()
        });
    }
    let mut keys = Vec::new();
    for i in t.indexes.iter().filter(|i| !i.hidden) {
        let elements = i.elements.iter().filter(|e| !e.hidden);
        keys.push(KeyDefinition {
            name: i.name.clone(),
            index_type: match i.type_ {
                EnumIndexType::Primary => IndexType::Primary,
                EnumIndexType::Unique => IndexType::Unique,
                EnumIndexType::Multiple => IndexType::Multiple,
                _ => return None,
            },
            algorithm: KeyAlgorithm::Btree,
            is_visible: true,
            elements: elements
                .map(|e| KeyElement {
                    column: numbers[e.column_opx as usize],
                    length: e.length,
                    descending: e.order == EnumIndexElementOrder::Desc,
                })
                .collect(),
            ..Default::default()
        });
    }
    let share = TableShare {
        db: t.schema_ref.clone(),
        table_name: t.name.clone(),
        normalized_path: format!("./{}/{}", t.schema_ref, t.name),
        dd_table: Some(t.clone()),
        ..TableShare::new(hton.clone())
    };
    Some(Arc::new(share.from_definition(thd, columns, &keys).unwrap()))
}

/// Opens the table and says that the statement uses all of its columns.
pub fn open(thd: &mut Thd, share: &Arc<TableShare>, lock: ExternalLock) -> Table {
    let mut t = Table::open(thd, share.clone(), 0).unwrap();
    let flags = if lock == ExternalLock::Write {
        ThrLockType::Write
    } else {
        ThrLockType::Read
    };
    t.file.store_lock(thd, flags);
    t.ha_external_lock(thd, lock).unwrap();
    for (n, f) in share.fields.iter().enumerate().filter(|(_, f)| f.stored_in_db()) {
        t.read_set.set(n as u32);
        if lock == ExternalLock::Write && f.stored_in_db() {
            t.write_set.set(n as u32);
        }
    }
    t.file.column_bitmaps_signal();
    t
}

/// The end of the statement, and of the transaction if it is one by itself
pub fn close(thd: &mut Thd, mut t: Table) {
    ha_commit_low(thd, false).unwrap();
    t.ha_external_lock(thd, ExternalLock::Unlock).unwrap();
    t.ha_reset().unwrap();
    t.file.close().unwrap();
}

/// The row as text, value by value: hexadecimal digits of what a client would get, or `\N`
pub fn row_text(thd: &mut Thd, t: &Table) -> String {
    let mut out = Vec::new();
    for f in t.share.fields.iter().filter(|f| f.stored_in_db()) {
        if f.is_null(&t.record[0]) {
            out.push("\\N".to_owned());
            continue;
        }
        let mut s = SqlString::default();
        let v = f.val_str(thd, &t.record[0], &mut s).unwrap();
        out.push(v.iter().map(|b| format!("{b:02X}")).collect());
    }
    out.join("\t")
}

/// A new data directory with the engine running in it, and a dictionary beside it
pub struct Dir {
    pub path: PathBuf,
    pub hton: Arc<InnobaseHton>,
}

impl Dir {
    pub fn new(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("ha_innodb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        innodb::univ::srv_page_size_set(16384);
        charsets_init();
        let storage = dd::cache::SdiFiles::create(&path).unwrap();
        dd::cache::set_dictionary(dd::cache::Dictionary::new(Box::new(storage)).unwrap());
        let hton = InnobaseHton::start(&Self::config(&path), |_| None).unwrap();
        Dir { path, hton }
    }

    pub fn config(path: &std::path::Path) -> innodb::srv0start::srv_config_t {
        let mut cfg = innodb::srv0start::srv_config_t::new(path);
        cfg.buffer_pool_size = 32 << 20;
        cfg.redo_log_capacity = 16 << 20;
        cfg.rollback_segments = 4;
        cfg
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

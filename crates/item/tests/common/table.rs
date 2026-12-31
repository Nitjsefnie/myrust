// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! The table of `columns_table.tsv`: a column of every type, and its rows.

use handler::*;
use item::OpenTables;
use session::Thd;
use std::sync::Arc;
use strings::{find_primary, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// The field of a type as the cases write it.
pub fn field_of(thd: &mut Thd, column: &str, sql_type: &str, place: FieldPlace) -> Field {
    let (name, rest) = sql_type.split_at(sql_type.find([' ', '(']).unwrap_or(sql_type.len()));
    let (args, rest) = match rest.strip_prefix('(') {
        Some(rest) => rest.split_once(')').unwrap(),
        None => ("", rest),
    };
    let modifier = |word: &str, flag| if rest.contains(word) { flag } else { 0 };
    let flags = modifier("not null", NOT_NULL_FLAG)
        | modifier("unsigned", UNSIGNED_FLAG)
        | modifier("zerofill", ZEROFILL_FLAG | UNSIGNED_FLAG);
    let charset = match rest.split_once("character set ") {
        Some((_, name)) => find_primary(name.split(' ').next().unwrap().as_bytes()).unwrap(),
        None => my_charset_bin,
    };
    let (mut length, mut decimals) = match args.split_once(',') {
        Some((length, decimals)) => (Some(length), Some(decimals)),
        None => (Some(args).filter(|a| !a.is_empty()), None),
    };
    use FieldType::*;
    let field_type = match name {
        "tinyint" => Tiny,
        "smallint" => Short,
        "mediumint" => Int24,
        "int" => Long,
        "bigint" => Longlong,
        "float" => Float,
        "double" => Double,
        "decimal" => Newdecimal,
        "year" => Year,
        "date" => Date,
        "time" => Time2,
        "datetime" => Datetime2,
        "timestamp" => Timestamp2,
        "char" | "binary" => String,
        "varchar" | "varbinary" => Varchar,
        "tinyblob" => TinyBlob,
        "text" => Blob,
        "bit" => Bit,
        "enum" => Enum,
        "set" => Set,
        _ => panic!("{name}"),
    };
    let mut interval = None;
    if matches!(field_type, Enum | Set) {
        let names = args
            .split(',')
            .map(|v| v.trim_matches('\'').as_bytes().into())
            .collect();
        interval = Some(std::sync::Arc::new(Typelib { names }));
        (length, decimals) = (None, None);
    } else if field_type.is_temporal() {
        (length, decimals) = (None, length);
    }
    let mut created = CreateField::init(
        thd,
        column,
        field_type,
        length.map(str::as_bytes),
        decimals.map(str::as_bytes),
        flags,
        None,
        false,
        false,
        b"",
        None,
        Vec::new(),
        Some(charset),
        true,
        GeometryType::Geometry,
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )
    .unwrap();
    created.interval = interval;
    created.is_unsigned = flags & UNSIGNED_FLAG != 0;
    created.is_zerofill = flags & ZEROFILL_FLAG != 0;
    created.make_field(place).unwrap()
}

/// The table of `columns_table.tsv`. Every field has eight bytes of null bits before all and sixty-four of its own.
pub fn make_table(columns: &[Vec<&str>]) -> Table {
    let thd = &mut Thd::new(1);
    let mut fields = Vec::new();
    for (i, column) in columns.iter().enumerate() {
        let place = FieldPlace {
            offset: 8 + 64 * i as u32,
            null_offset: i as u32 / 4,
            null_bit: 2 * (i % 4) as u8,
            blob_index: 0,
        };
        let mut field = field_of(thd, column[0], column[1], place);
        field.field_index = i as u16;
        fields.push(field);
    }
    let length = 8 + 64 * fields.len() as u32;
    let mut default_values = Record::new(length as usize, 0);
    for field in fields.iter().filter(|f| f.is_nullable()) {
        field.set_null(thd, &mut default_values);
    }
    let mut table = Table::new(Arc::new(TableShare {
        db: "item".into(),
        table_name: "columns_table".into(),
        fields,
        default_values,
        null_bytes: 8,
        reclength: length,
        stored_rec_length: length,
        ..TableShare::new(Arc::new(NoEngine::default()))
    }));
    table.use_all_columns();
    table
}

/// A table of a file: a line for each column with its name, its type and its value in each row.
pub struct TestTable {
    columns: Vec<Vec<&'static str>>,
}

impl TestTable {
    pub fn new(text: &'static str) -> TestTable {
        TestTable {
            columns: text.lines().map(|line| line.split('\t').collect()).collect(),
        }
    }

    /// The table alone, open.
    pub fn open(&self) -> OpenTables {
        let mut tables = OpenTables::default();
        tables.tables.push(Some(Box::new(make_table(&self.columns))));
        tables
    }

    /// Puts a row, counted from 1, into `record[0]`.
    pub fn load(&self, thd: &mut Thd, tables: &mut OpenTables, row: usize) {
        let table = tables.tables[0].as_mut().expect("the table is open");
        let share = table.share.clone();
        let mode = std::mem::replace(&mut thd.variables.sql_mode, 0);
        // What storing says is not of the expression.
        let before = thd.da().conditions.len();
        for (field, column) in share.fields.iter().zip(&self.columns) {
            let record = &mut table.record[0];
            if column[row + 1] == "\\N" {
                field.set_null(thd, record);
            } else {
                field.set_notnull(record);
                let _ = field.store_str(thd, record, column[row + 1].as_bytes(), my_charset_utf8mb4_0900_ai_ci);
            }
        }
        thd.variables.sql_mode = mode;
        thd.da().conditions.truncate(before);
    }
}

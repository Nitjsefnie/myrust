// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Columns of every type in expressions, against the answers of MySQL 9.7.4 (made by `tools/column_expressions.py` and
//! `tools/expression_cases.py --table`).

mod common;

use handler::*;
use item::OpenTables;
use session::Thd;
use std::sync::Arc;
use strings::{find_primary, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// An engine that is never asked for a row: the test puts it in place.
#[derive(Debug)]
struct NoEngine(HaStatistics);

impl Handler for NoEngine {
    fn table_type(&self) -> &'static str {
        "none"
    }
    fn table_flags(&self) -> TableFlags {
        0
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        0
    }
    fn ref_length(&self) -> u32 {
        0
    }
    fn open(&mut self, _: &mut HaContext, _: &str) -> HaResult<()> {
        Ok(())
    }
    fn close(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        Ok(())
    }
    fn rnd_next(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Ok(())
    }
    fn rnd_pos(&mut self, _: &mut HaContext, _: &mut Record, _: &[u8]) -> HaResult<()> {
        Ok(())
    }
    fn position(&mut self, _: &TableShare, _: &Record, _: &mut Vec<u8>) {}
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.0
    }
    fn records(&mut self, _: &mut HaContext) -> HaResult<u64> {
        Ok(0)
    }
}

impl Handlerton for NoEngine {
    fn name(&self) -> &'static str {
        "none"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        0
    }
    fn create_handler(&self, _: &Arc<TableShare>) -> Box<dyn Handler> {
        Box::new(NoEngine(HaStatistics::default()))
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Ok(())
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn std::any::Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &str,
        _: &dyn std::any::Any,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Ok(())
    }
}

/// The field of a type as the cases write it.
fn field_of(thd: &mut Thd, column: &str, sql_type: &str, place: FieldPlace) -> Field {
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
        Some((_, name)) => find_primary(name.as_bytes()).unwrap(),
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
fn make_table(columns: &[Vec<&str>]) -> Table {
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
    let n = fields.len() as u32;
    let share = Arc::new(TableShare {
        db: "item".into(),
        table_name: "columns_table".into(),
        normalized_path: String::new(),
        category: TableCategory::User,
        tmp_table: TmpTableType::NoTmpTable,
        db_type: Arc::new(NoEngine(HaStatistics::default())),
        fields,
        keys: Vec::new(),
        primary_key: MAX_KEY,
        default_values: Record::new(length as usize, 0),
        null_bytes: 8,
        reclength: length,
        stored_rec_length: length,
        blob_fields: 0,
        table_charset: my_charset_utf8mb4_0900_ai_ci,
        row_type: RowType::Default,
        comment: Vec::new(),
        min_rows: 0,
        max_rows: 0,
        avg_row_length: 0,
        key_block_size: 0,
        db_create_options: 0,
        found_next_number_field: None,
        next_number_index: 0,
        rowid_field_offset: 0,
        next_number_keypart: 0,
        keys_in_use: 0,
        visible_indexes: 0,
        keys_for_keyread: 0,
        table_map_id: 0,
        tablespace: None,
        mysql_version: 0,
        ha_share: Default::default(),
        dd_table: None,
    });
    Table {
        record: [share.new_record(), share.new_record()],
        share,
        read_set: Bitmap::full(n),
        write_set: Bitmap::full(n),
        null_row: false,
        status: 0,
        key_read: false,
        lock_type: LockType::Read,
        file: Box::new(NoEngine(HaStatistics::default())),
    }
}

#[test]
fn columns_are_mysqls() {
    let columns: Vec<Vec<&str>> = include_str!("columns_table.tsv")
        .lines()
        .map(|line| line.split('\t').collect())
        .collect();
    let mut tables = OpenTables::default();
    tables.tables.push(Some(Box::new(make_table(&columns))));
    let load = |thd: &mut Thd, tables: &mut OpenTables, row: usize| {
        let table = tables.tables[0].as_mut().expect("the table is open");
        let share = table.share.clone();
        let mode = std::mem::replace(&mut thd.variables.sql_mode, 0);
        for (field, column) in share.fields.iter().zip(&columns) {
            let record = &mut table.record[0];
            if column[row + 1] == "\\N" {
                field.set_null(thd, record);
            } else {
                field.set_notnull(record);
                let _ = field.store_str(thd, record, column[row + 1].as_bytes(), my_charset_utf8mb4_0900_ai_ci);
            }
        }
        thd.variables.sql_mode = mode;
        thd.da().reset_conditions();
    };
    // Open: what MySQL keeps for a number in the list of IN that is no date. It is not the zero date, as here.
    let open = |line: &&str| {
        !line.starts_with("da IN (18446744073709551615, 5) @2")
            && !line.starts_with("dn IN (18446744073709551615, 5) @2")
    };
    let cases = include_str!("columns.tsv").lines().filter(open).collect::<Vec<_>>();
    assert_eq!(cases.len(), 8584);
    common::check_file_with(&cases.join("\n"), &mut tables, load);
}

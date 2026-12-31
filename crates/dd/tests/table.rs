// Copyright (c) 2026, the myrust contributors.

//! A table that MySQL 9.7.4 described is opened, taken apart as ALTER TABLE does it, and made again: the description must
//! be MySQL's, but for what an engine adds to it.

use dd::dd_table::*;
use dd::dd_table_share::{OpenAs, dd_get_old_row_format, open_table_def};
use dd::sdi::{NoTablespaces, deserialize, serialize};
use dd::{Table, *};
use errors::HaError;
use handler::*;
use session::Thd;
use std::any::Any;
use std::sync::Arc;

#[derive(Debug)]
struct Innodb;

/// `ha_innobase::index_flags`
fn index_flags(key: &Key) -> IndexFlags {
    if key.algorithm == KeyAlgorithm::Fulltext {
        return 0;
    }
    HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEYREAD_ONLY
}

struct NoRows(HaStatistics);

impl Handler for NoRows {
    fn table_type(&self) -> &'static str {
        "InnoDB"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_PRIMARY_KEY_IN_READ_INDEX | HA_NULL_IN_KEY | HA_CAN_INDEX_BLOBS
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        index_flags(&share.keys[idx as usize])
    }
    fn ref_length(&self) -> u32 {
        6
    }
    fn open(&mut self, _: &mut HaContext, _: &str, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn close(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn rnd_next(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn rnd_pos(&mut self, _: &mut HaContext, _: &mut Record, _: &[u8]) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn position(&mut self, _: &TableShare, _: &Record, _: &mut Vec<u8>) {}
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.0
    }
}

impl Handlerton for Innodb {
    fn name(&self) -> &'static str {
        "InnoDB"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        12
    }
    fn flags(&self) -> u32 {
        HTON_SUPPORTS_EXTENDED_KEYS | HTON_SUPPORTS_FOREIGN_KEYS | HTON_SUPPORTS_TABLE_ENCRYPTION
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(NoRows(HaStatistics::default()))
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        Ok(())
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Ok(())
    }
}

/// Without the columns, parts of keys and private data of the engine, and without times.
fn without_engine(mut t: Table) -> Table {
    t.columns.retain(|c| !c.is_se_hidden());
    for c in &mut t.columns {
        c.se_private_data = Properties::default();
    }
    t.indexes.retain(|i| !i.hidden);
    for (n, i) in t.indexes.iter_mut().enumerate() {
        i.ordinal_position = n as u32 + 1;
        i.elements.retain(|e| !e.hidden);
        i.se_private_data = Properties::default();
        i.tablespace_id = TablespaceId::default();
    }
    (t.created, t.last_altered, t.last_checked_for_upgrade_version_id) = (0, 0, 0);
    (t.se_private_id, t.se_private_data) = (INVALID_OBJECT_ID, Properties::default());
    t
}

fn made_again(thd: &mut Thd, original: &Table, share: &TableShare) -> Table {
    let number = |key: &str| original.options.get::<u32>(key).unwrap_or(0);
    let mut fields = Vec::new();
    for (f, column) in share.fields.iter().zip(&original.columns) {
        let mut field = CreateField::from_field(thd, f, Some((f, &share.default_values))).unwrap();
        // The field does not know these.
        let collation = session::charset::CollationId(column.collation_id as u16);
        field.charset = collation.get().unwrap();
        field.is_explicit_collation = column.is_explicit_collation;
        field.is_unsigned = column.is_unsigned;
        field.is_zerofill = column.is_zerofill;
        field.treat_bit_as_char = f.field_type() == FieldType::Bit;
        fields.push(field);
    }
    let create_info = HaCreateInfo {
        default_table_charset: Some(share.table_charset),
        row_type: share.row_type,
        max_rows: share.max_rows,
        min_rows: share.min_rows,
        avg_row_length: share.avg_row_length,
        table_options: share.db_create_options,
        key_block_size: share.key_block_size,
        stats_sample_pages: number("stats_sample_pages"),
        comment: share.comment.clone(),
        ..HaCreateInfo::default()
    };
    let column = |i: u32| original.columns[i as usize].name.clone();
    let foreign_key = |f: &ForeignKey| ForeignKeySpec {
        name: f.name.clone(),
        unique_index_name: f.unique_constraint_name.clone(),
        match_opt: f.match_option,
        update_opt: f.update_rule,
        delete_opt: f.delete_rule,
        ref_db: f.referenced_table_schema_name.clone(),
        ref_table: f.referenced_table_name.clone(),
        columns: f
            .elements
            .iter()
            .map(|e| (column(e.column_opx), e.referenced_column_name.clone()))
            .collect(),
    };
    let check = |c: &CheckConstraint| CheckConstraintSpec {
        name: c.name.clone(),
        check_expr: c.check_clause.clone(),
        is_enforced: c.constraint_state == EnumConstraintState::Enforced,
    };
    let foreign_keys: Vec<_> = original.foreign_keys.iter().map(foreign_key).collect();
    let check_constraints: Vec<_> = original.check_constraints.iter().map(check).collect();
    let info = CreateTable {
        table_name: &original.name,
        create_info: &create_info,
        stats_auto_recalc: number("stats_auto_recalc") as u8,
        storage_media: 0,
        secondary_load: false,
        is_hidden: false,
        is_temporary: false,
        real_row_type: dd_get_old_row_format(original.row_format),
        fields: &fields,
        keys: &share.keys,
        keys_disabled: false,
        foreign_keys: &foreign_keys,
        check_constraints: &check_constraints,
        engine: &Innodb,
        index_flags: &|key, _| index_flags(&share.keys[key as usize]),
    };
    let schema = Schema {
        name: original.schema_ref.clone(),
        ..Schema::default()
    };
    create_table(thd, &schema, &info).unwrap_or_else(|_| panic!("{:?}", thd.da().error()))
}

/// What cannot be opened yet, and why.
const LEFT_OUT: [(&str, &str); 1] = [("strings", "crate `strings` has no operations for ucs2")];

#[test]
fn tables_are_opened_and_made_again() {
    let mut thd = Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+00:00"));
    let mut wrong = Vec::new();
    let mut count = 0;
    for line in include_str!("sdi.tsv").lines() {
        let (name, sdi) = line.split_once('\t').unwrap();
        let mut original: Table = deserialize("Table", sdi.as_bytes(), &NoTablespaces).unwrap();
        if original.partition_type != EnumPartitionType::None || LEFT_OUT.iter().any(|(left, _)| *left == name) {
            continue;
        }
        // The tablespace is not there to be named.
        original.options.remove("explicit_tablespace");
        count += 1;
        let open = OpenAs {
            db: "sdi",
            table_name: name,
            path: "./sdi/x",
            category: TableCategory::User,
            tmp_table: TmpTableType::NoTmpTable,
            table_map_id: 1,
        };
        let whole = Arc::new(original.clone());
        let share = open_table_def(&mut thd, &whole, &open, Arc::new(Innodb))
            .unwrap_or_else(|_| panic!("{name}: {:?}", thd.da().error()));
        let original = without_engine(original);
        let again = made_again(&mut thd, &original, &share);
        let text = |t: &Table| String::from_utf8(serialize("Table", t, &NoTablespaces)).unwrap();
        let (ours, theirs) = (text(&again), text(&original));
        if let Some(i) = ours.bytes().zip(theirs.bytes()).position(|(a, b)| a != b) {
            let near = |t: &str| {
                String::from_utf8_lossy(&t.as_bytes()[i.saturating_sub(60)..][..120.min(t.len() - i)]).into_owned()
            };
            wrong.push(format!("{name}:\n  ours  {}\n  MySQL {}", near(&ours), near(&theirs)));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {count} differ\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

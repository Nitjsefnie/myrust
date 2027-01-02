// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/abstract_table.h, table.h, column.h, column_type_element.h, index.h, index_element.h,
// foreign_key.h, foreign_key_element.h, check_constraint.h, partition.h, partition_value.h, partition_index.h, and their
// sql/dd/impl/types/….

use super::trigger::Trigger;
use crate::object_id::{INVALID_OBJECT_ID, ObjectId, TablespaceId};
use crate::properties::Properties;
use crate::rj::{Json, Writer};
use crate::sdi::{MYSQL_VERSION_ID, SdiContext, SdiField, dd_enum, dd_object};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

dd_enum!(
    /// `Abstract_table::enum_hidden_type`
    TableHidden { Visible = 1, HiddenSystem, HiddenSe, HiddenDdl } default Visible
);
dd_enum!(
    /// `Column::enum_hidden_type`: hidden by the engine, by the server (functional index), by the user (INVISIBLE).
    ColumnHidden { Visible = 1, HiddenSe, HiddenSql, HiddenUser } default Visible
);
dd_enum!(EnumColumnTypes {
    Decimal = 1, Tiny, Short, Long, Float, Double, TypeNull, Timestamp, Longlong, Int24, Date, Time, Datetime, Year, Newdate,
    Varchar, Bit, Timestamp2, Datetime2, Time2, Newdecimal, Enum, Set, TinyBlob, MediumBlob, LongBlob, Blob, VarString,
    String, Geometry, Json, Vector
} default Long);
dd_enum!(EnumColumnKey { None = 1, Primary, Unique, Multiple } default None);
dd_enum!(EnumIndexType { Primary = 1, Unique, Multiple, Fulltext, Spatial } default Multiple);
dd_enum!(EnumIndexAlgorithm { SeSpecific = 1, Btree, Rtree, Hash, Fulltext } default Btree);
dd_enum!(EnumIndexElementOrder { Undef = 1, Asc, Desc } default Asc);
dd_enum!(EnumRule { NoAction = 1, Restrict, Cascade, SetNull, SetDefault } default NoAction);
dd_enum!(EnumMatchOption { None = 1, Partial, Full } default None);
dd_enum!(EnumConstraintState { NotEnforced = 1, Enforced } default Enforced);
dd_enum!(EnumRowFormat { Fixed = 1, Dynamic, Compressed, Redundant, Compact, Paged } default Fixed);
dd_enum!(EnumPartitionType {
    None = 0, Hash, Key51, Key55, LinearHash, LinearKey51, LinearKey55, Range, List, RangeColumns, ListColumns, Auto, AutoLinear
} default None);
dd_enum!(EnumSubpartitionType { None = 0, Hash, Key51, Key55, LinearHash, LinearKey51, LinearKey55 } default None);
dd_enum!(EnumDefaultPartitioning { None = 0, No, Yes, Number } default None);

/// `m_srs_id`: two keys, one of them says whether there is one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SrsId(pub Option<u32>);

impl SdiField for SrsId {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        self.0.is_none().write("srs_id_null", w, ctx);
        self.0.unwrap_or(0).write(key, w, ctx);
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<SrsId> {
        let null = bool::read(from, "srs_id_null", ctx)?;
        u32::read(from, key, ctx).map(|id| SrsId((!null).then_some(id)))
    }
}

/// `dd::String_type` where it has bytes of any character set: the text of an expression, with its literals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpressionText(pub Vec<u8>);

impl std::ops::Deref for ExpressionText {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl SdiField for ExpressionText {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.string(self);
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<ExpressionText> {
        from.get(key)?.as_bytes().map(|text| ExpressionText(text.to_vec()))
    }
}

dd_object!(
    /// One name of an ENUM or a SET, in the character set of the column.
    ColumnTypeElement {
        name: Vec<u8> = Vec::new(), "name";
        /// Counted from 1.
        index: u32 = 0, "index";
    }
);

dd_object!(Column {
    name: String = String::new(), "name";
    type_: EnumColumnTypes = Default::default(), "type";
    is_nullable: bool = true, "is_nullable";
    is_zerofill: bool = false, "is_zerofill";
    is_unsigned: bool = false, "is_unsigned";
    is_auto_increment: bool = false, "is_auto_increment";
    is_virtual: bool = false, "is_virtual";
    hidden: ColumnHidden = Default::default(), "hidden";
    /// Counted from 1.
    ordinal_position: u32 = 0, "ordinal_position";
    char_length: u64 = 0, "char_length";
    numeric_precision: u32 = 0, "numeric_precision";
    numeric_scale: u32 = 0, "numeric_scale";
    numeric_scale_null: bool = true, "numeric_scale_null";
    datetime_precision: u32 = 0, "datetime_precision";
    /// 0 or 1.
    datetime_precision_null: u32 = 1, "datetime_precision_null";
    has_no_default: bool = false, "has_no_default";
    default_value_null: bool = true, "default_value_null";
    srs_id: SrsId = SrsId(None), "srs_id";
    /// As it stands in the record.
    default_value: Vec<u8> = Vec::new(), "default_value";
    default_value_utf8_null: bool = true, "default_value_utf8_null";
    default_value_utf8: String = String::new(), "default_value_utf8";
    default_option: ExpressionText = Default::default(), "default_option";
    update_option: String = String::new(), "update_option";
    comment: String = String::new(), "comment";
    generation_expression: ExpressionText = Default::default(), "generation_expression";
    generation_expression_utf8: String = String::new(), "generation_expression_utf8";
    options: Properties = Properties::default(), "options";
    se_private_data: Properties = Properties::default(), "se_private_data";
    engine_attribute: String = String::new(), "engine_attribute";
    secondary_engine_attribute: String = String::new(), "secondary_engine_attribute";
    column_key: EnumColumnKey = Default::default(), "column_key";
    column_type_utf8: String = String::new(), "column_type_utf8";
    elements: Vec<ColumnTypeElement> = Vec::new(), "elements";
    collation_id: ObjectId = INVALID_OBJECT_ID, "collation_id";
    is_explicit_collation: bool = false, "is_explicit_collation";
});

impl Column {
    pub fn is_generated(&self) -> bool {
        !self.generation_expression.is_empty()
    }

    pub fn is_se_hidden(&self) -> bool {
        self.hidden == ColumnHidden::HiddenSe
    }

    /// `Index_element_impl::is_prefix`, of an element of this length
    pub fn is_prefix(&self, length: u32) -> bool {
        use EnumColumnTypes as T;
        let text = matches!(self.type_, T::Varchar | T::String | T::VarString);
        let blob = matches!(self.type_, T::TinyBlob | T::Blob | T::MediumBlob | T::LongBlob);
        blob || text && u64::from(length) != self.char_length
    }
}

dd_object!(IndexElement {
    ordinal_position: u32 = 0, "ordinal_position";
    /// In bytes; `u32::MAX` for a column that the engine adds.
    length: u32 = u32::MAX, "length";
    order: EnumIndexElementOrder = Default::default(), "order";
    /// The engine adds the column to the key.
    hidden: bool = false, "hidden";
    column_opx: u32 = u32::MAX, "column_opx";
});

dd_object!(Index {
    name: String = String::new(), "name";
    hidden: bool = false, "hidden";
    is_generated: bool = false, "is_generated";
    ordinal_position: u32 = 0, "ordinal_position";
    comment: String = String::new(), "comment";
    options: Properties = Properties::default(), "options";
    se_private_data: Properties = Properties::default(), "se_private_data";
    type_: EnumIndexType = Default::default(), "type";
    algorithm: EnumIndexAlgorithm = Default::default(), "algorithm";
    is_algorithm_explicit: bool = false, "is_algorithm_explicit";
    is_visible: bool = true, "is_visible";
    engine: String = String::new(), "engine";
    engine_attribute: String = String::new(), "engine_attribute";
    secondary_engine_attribute: String = String::new(), "secondary_engine_attribute";
    elements: Vec<IndexElement> = Vec::new(), "elements";
    tablespace_id: TablespaceId = Default::default(), "tablespace_ref";
});

dd_object!(ForeignKeyElement {
    column_opx: u32 = u32::MAX, "column_opx";
    ordinal_position: u32 = 0, "ordinal_position";
    referenced_column_name: String = String::new(), "referenced_column_name";
});

dd_object!(ForeignKey {
    name: String = String::new(), "name";
    match_option: EnumMatchOption = Default::default(), "match_option";
    update_rule: EnumRule = Default::default(), "update_rule";
    delete_rule: EnumRule = Default::default(), "delete_rule";
    /// Empty when the parent table is missing.
    unique_constraint_name: String = String::new(), "unique_constraint_name";
    referenced_table_catalog_name: String = String::new(), "referenced_table_catalog_name";
    referenced_table_schema_name: String = String::new(), "referenced_table_schema_name";
    referenced_table_name: String = String::new(), "referenced_table_name";
    elements: Vec<ForeignKeyElement> = Vec::new(), "elements";
});

dd_object!(CheckConstraint {
    name: String = String::new(), "name";
    constraint_state: EnumConstraintState = Default::default(), "state";
    check_clause: Vec<u8> = Vec::new(), "check_clause";
    check_clause_utf8: String = String::new(), "check_clause_utf8";
});

dd_object!(PartitionValue {
    max_value: bool = false, "max_value";
    null_value: bool = false, "null_value";
    list_num: u32 = 0, "list_num";
    column_num: u32 = 0, "column_num";
    value_utf8: String = String::new(), "value_utf8";
});

dd_object!(PartitionIndex {
    options: Properties = Properties::default(), "options";
    se_private_data: Properties = Properties::default(), "se_private_data";
    index_opx: u32 = u32::MAX, "index_opx";
    tablespace_id: TablespaceId = Default::default(), "tablespace_ref";
});

dd_object!(Partition {
    name: String = String::new(), "name";
    /// The number of the partition a subpartition is a part of, for the tables of the dictionary.
    parent_partition_id: ObjectId = INVALID_OBJECT_ID, "parent_partition_id";
    number: u32 = u32::MAX, "number";
    se_private_id: ObjectId = INVALID_OBJECT_ID, "se_private_id";
    description_utf8: String = String::new(), "description_utf8";
    engine: String = String::new(), "engine";
    comment: String = String::new(), "comment";
    options: Properties = Properties::default(), "options";
    se_private_data: Properties = Properties::default(), "se_private_data";
    values: Vec<PartitionValue> = Vec::new(), "values";
    indexes: Vec<PartitionIndex> = Vec::new(), "indexes";
    subpartitions: Vec<Partition> = Vec::new(), "subpartitions";
    tablespace_id: TablespaceId = Default::default(), "tablespace_ref";
});

/// A table that a foreign key of another refers to it from (`Foreign_key_parent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKeyParent {
    pub child_schema_name: String,
    pub child_table_name: String,
    pub fk_name: String,
    /// Empty when the key has no parent key.
    pub unique_constraint_name: String,
    pub update_rule: EnumRule,
    pub delete_rule: EnumRule,
}

dd_object!(
    /// `Table`, a base table.
    Table {
        name: String = String::new(), "name";
        mysql_version_id: u32 = MYSQL_VERSION_ID, "mysql_version_id";
        /// `YYYYMMDDhhmmss` in UTC.
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        hidden: TableHidden = Default::default(), "hidden";
        options: Properties = Properties::default(), "options";
        columns: Vec<Column> = Vec::new(), "columns";
        /// The name of `schema_id`.
        schema_ref: String = String::new(), "schema_ref";
        se_private_id: ObjectId = INVALID_OBJECT_ID, "se_private_id";
        engine: String = String::new(), "engine";
        last_checked_for_upgrade_version_id: u32 = 0, "last_checked_for_upgrade_version_id";
        comment: String = String::new(), "comment";
        se_private_data: Properties = Properties::default(), "se_private_data";
        engine_attribute: String = String::new(), "engine_attribute";
        secondary_engine_attribute: String = String::new(), "secondary_engine_attribute";
        row_format: EnumRowFormat = Default::default(), "row_format";
        partition_type: EnumPartitionType = Default::default(), "partition_type";
        partition_expression: String = String::new(), "partition_expression";
        partition_expression_utf8: String = String::new(), "partition_expression_utf8";
        default_partitioning: EnumDefaultPartitioning = Default::default(), "default_partitioning";
        subpartition_type: EnumSubpartitionType = Default::default(), "subpartition_type";
        subpartition_expression: String = String::new(), "subpartition_expression";
        subpartition_expression_utf8: String = String::new(), "subpartition_expression_utf8";
        default_subpartitioning: EnumDefaultPartitioning = Default::default(), "default_subpartitioning";
        indexes: Vec<Index> = Vec::new(), "indexes";
        foreign_keys: Vec<ForeignKey> = Vec::new(), "foreign_keys";
        check_constraints: Vec<CheckConstraint> = Vec::new(), "check_constraints";
        partitions: Vec<Partition> = Vec::new(), "partitions";
        collation_id: ObjectId = INVALID_OBJECT_ID, "collation_id";
        tablespace_id: TablespaceId = Default::default(), "tablespace_ref";
    }
    hidden {
        id: ObjectId = INVALID_OBJECT_ID;
        schema_id: ObjectId = INVALID_OBJECT_ID;
        is_temporary: bool = false;
        /// In the order in which they fire, for each event and time.
        triggers: Vec<Trigger> = Vec::new();
    }
);

impl Index {
    /// `is_candidate_key`, or a PRIMARY KEY, whose columns may be prefixes: the first such key is the clustered index. `columns` are those of its table.
    pub fn can_be_primary(&self, columns: &[Column]) -> bool {
        use EnumColumnTypes as T;
        let suits = |e: &IndexElement| {
            let c = &columns[e.column_opx as usize];
            let is_whole = match c.type_ {
                T::Geometry | T::Vector => false,
                T::TinyBlob => e.length == 255,
                T::Blob => e.length == 65_535,
                T::MediumBlob => e.length == (1 << 24) - 1,
                T::LongBlob => e.length == u32::MAX,
                _ => !c.is_prefix(e.length),
            };
            is_whole && !c.is_nullable && !c.is_virtual
        };
        self.type_ == EnumIndexType::Primary
            || self.type_ == EnumIndexType::Unique && self.elements.iter().filter(|e| !e.hidden).all(suits)
    }
}

impl Table {
    /// `fetch_first_tablespace_id`: the tablespace with the serialized form of the table. One with partitions has it in the first alone.
    pub fn first_tablespace_id(&self) -> ObjectId {
        let leaves = self
            .partitions
            .iter()
            .flat_map(|p| std::iter::once(p).chain(&p.subpartitions));
        let of_leaf = |p: &Partition| {
            std::iter::once(p.tablespace_id)
                .chain(p.indexes.iter().map(|i| i.tablespace_id))
                .collect::<Vec<_>>()
        };
        let own = std::iter::once(self.tablespace_id).chain(self.indexes.iter().map(|i| i.tablespace_id));
        let mut all = own.chain(leaves.flat_map(of_leaf)).map(|id| id.0);
        all.find(|id| *id != INVALID_OBJECT_ID).unwrap_or(INVALID_OBJECT_ID)
    }
}

fn compare_names(a: &str, b: &str) -> std::cmp::Ordering {
    system_charset_info.strcasecmp(a.as_bytes(), b.as_bytes()).cmp(&0)
}

impl Table {
    /// `add_column`: at the end.
    pub fn add_column(&mut self) -> &mut Column {
        self.columns.push(Column {
            ordinal_position: self.columns.len() as u32 + 1,
            ..Column::default()
        });
        self.columns.last_mut().expect("just added")
    }

    pub fn add_index(&mut self) -> &mut Index {
        self.indexes.push(Index {
            ordinal_position: self.indexes.len() as u32 + 1,
            ..Index::default()
        });
        self.indexes.last_mut().expect("just added")
    }

    /// The order in which the tables of the dictionary give foreign keys and checks: an object that is changed later has it.
    pub fn sort_constraints(&mut self) {
        self.foreign_keys.sort_by(|a, b| compare_names(&a.name, &b.name));
        self.check_constraints.sort_by(|a, b| compare_names(&a.name, &b.name));
    }

    /// Whether `sort_constraints` would change nothing
    pub fn has_sorted_constraints(&self) -> bool {
        self.foreign_keys
            .is_sorted_by(|a, b| compare_names(&a.name, &b.name).is_le())
            && (self.check_constraints).is_sorted_by(|a, b| compare_names(&a.name, &b.name).is_le())
    }

    pub fn get_column(&self, name: &str) -> Option<&Column> {
        let same = |c: &&Column| system_charset_info.strcasecmp(c.name.as_bytes(), name.as_bytes()) == 0;
        self.columns.iter().find(same)
    }
}

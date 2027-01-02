// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_create_like_table).

//! CREATE TABLE … LIKE.

use super::create::{create_from_definition, end_statement, table_exists, viable_engine, warn_on_deprecated_type};
use super::foreign_key::adjust_fk_children_after_parent_def_change;
use crate::dd_sql_view::{Change, update_referencing_views_metadata};
use crate::handler::{ha_default_handlerton, ha_default_temp_handlerton, table_storage_engine};
use crate::lock::{lock_fk_tables, lock_new_table_name, lock_tablespaces_of, table_lock};
use crate::lock_tables::check_is_locked;
use crate::mdl::{MdlContext, MdlDuration, MdlType};
use crate::sql_alter::{CreateInfo, HA_CREATE_USED_ENGINE, HA_LEX_CREATE_IF_NOT_EXISTS, HA_LEX_CREATE_TMP_TABLE};
use crate::sql_base::{TemporaryTables, find_temporary_table};
use crate::sql_show::create::is_encrypted;
use crate::statement_log;
use crate::table::{TableName, table_name};
use crate::table_generators::print_as_resolved;
use dd::dd_table::get_implicit_tablespace_options;
use dd::dd_table_share::{dd_get_old_field_type, dd_get_old_row_format};
use dd::utils::my_time_t_to_ull_datetime;
use dd::{
    AbstractTable, DictionaryClient, EnumIndexAlgorithm, EnumRowFormat, INVALID_OBJECT_ID, Properties, Table,
    TablespaceId,
};
use errors::*;
use handler::*;
use parser::TableIdent;
use session::sql_mode::MODE_NO_ENGINE_SUBSTITUTION;
use session::{Reported, Severity, Thd};

/// The table that a statement reads, a temporary one before one of the dictionary.
fn source_definition(thd: &mut Thd, source: &TableName) -> Result<Table, Reported> {
    if let Some(place) = find_temporary_table(thd, &source.db, &source.table_name) {
        return Ok(thd.slot::<TemporaryTables>().tables[place].tmp_table_def.clone());
    }
    match DictionaryClient::acquire_abstract_table(thd, &source.db, &source.table_name)? {
        Some(AbstractTable::Table(table)) => Ok(Table::clone(&table)),
        Some(AbstractTable::View(_)) => {
            let args = [(&source.db).into(), (&source.table_name).into(), "BASE TABLE".into()];
            Err(thd.my_error(ER_WRONG_OBJECT, &args))
        }
        None => {
            if DictionaryClient::acquire_schema(thd, &source.db)?.is_none() {
                return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&source.db).into()]));
            }
            Err(thd.my_error(ER_NO_SUCH_TABLE, &[(&source.db).into(), (&source.table_name).into()]))
        }
    }
}

/// The definition without what the engine has added to it, and without what belongs to one table only.
pub(super) fn without_engine_data(def: &mut Table) {
    def.columns.retain(|c| !c.is_se_hidden());
    def.columns
        .iter_mut()
        .for_each(|c| c.se_private_data = Properties::default());
    def.indexes.retain(|i| !i.hidden);
    for (i, index) in def.indexes.iter_mut().enumerate() {
        index.ordinal_position = i as u32 + 1;
        index.elements.retain(|e| !e.hidden);
        index.se_private_data = Properties::default();
        index.tablespace_id = TablespaceId::default();
    }
    def.se_private_id = INVALID_OBJECT_ID;
    def.se_private_data = Properties::default();
    def.id = INVALID_OBJECT_ID;
    if !def.options.get_bool("explicit_tablespace").unwrap_or(false) {
        def.tablespace_id = TablespaceId::default();
    }
    let clear = |part: &mut dd::Partition| {
        (part.se_private_id, part.tablespace_id) = (dd::INVALID_OBJECT_ID, Default::default());
        part.se_private_data = Default::default();
        part.indexes.clear();
    };
    for part in &mut def.partitions {
        clear(part);
        part.subpartitions.iter_mut().for_each(clear);
    }
}

/// CREATE [TEMPORARY] TABLE `name` LIKE `source`: with its keys and checks, without its foreign keys.
pub(super) fn create_like_table(
    thd: &mut Thd,
    name: &TableName,
    source: &TableIdent,
    is_temporary: bool,
    if_not_exists: bool,
) -> Result<(), Reported> {
    let source = table_name(thd, source)?;
    if name.is(&source.db, &source.table_name) {
        return Err(thd.my_error(ER_NONUNIQ_TABLE, &[(&source.table_name).into()]));
    }
    let exists = !is_temporary && lock_new_table_name(thd, name)?;
    if find_temporary_table(thd, &source.db, &source.table_name).is_none() {
        check_is_locked(thd, &source)?;
        let (read, transaction) = (MdlType::SharedRead, MdlDuration::Transaction);
        MdlContext::acquire_lock(thd, &table_lock(&source.db, &source.table_name, read, transaction))?;
        lock_tablespaces_of(thd, std::slice::from_ref(&source), None)?;
    }
    let of_temporary = find_temporary_table(thd, &source.db, &source.table_name).is_some();
    let mut def = source_definition(thd, &source)?;
    // `get_viable_handlerton_for_create_like`
    let default = match is_temporary {
        true => ha_default_temp_handlerton(thd),
        false => ha_default_handlerton(thd),
    };
    let substitution = is_temporary || thd.variables.sql_mode & MODE_NO_ENGINE_SUBSTITUTION == 0;
    let hton = table_storage_engine(thd, &def)?;
    let hton = viable_engine(
        thd,
        &name.table_name,
        is_temporary,
        hton,
        default.filter(|_| substitution),
    )?;
    if def.engine != hton.name() {
        def.engine = hton.name().into();
        let algorithm = match hton.create_handler(false).get_default_index_algorithm() {
            KeyAlgorithm::Hash => EnumIndexAlgorithm::Hash,
            _ => EnumIndexAlgorithm::Btree,
        };
        for index in &mut def.indexes {
            if let EnumIndexAlgorithm::Hash | EnumIndexAlgorithm::Btree = index.algorithm {
                (index.algorithm, index.is_algorithm_explicit) = (algorithm, false);
            }
        }
    }
    let may_be_parent = !is_temporary && !exists && hton.flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0;
    if may_be_parent {
        lock_fk_tables(thd, std::slice::from_ref(name), Vec::new())?;
    }
    let Some(schema) = DictionaryClient::acquire_schema(thd, &name.db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&name.db).into()]));
    };
    if table_exists(thd, name, is_temporary)? {
        if !if_not_exists {
            return Err(thd.my_error(ER_TABLE_EXISTS_ERROR, &[(&name.table_name).into()]));
        }
        thd.push_warning(Severity::Note, ER_TABLE_EXISTS_ERROR, &[(&name.table_name).into()]);
        statement_log::is_not_atomic(thd);
        return end_statement(thd, Ok(()));
    }
    let autoextend_size = get_implicit_tablespace_options(thd, &def)?;
    without_engine_data(&mut def);
    // A column that is made from a field has the field's character set.
    for column in &mut def.columns {
        let t = dd_get_old_field_type(column.type_);
        if t.is_numeric() || t.is_temporal() || t == FieldType::Year {
            column.collation_id = my_charset_numeric.number.into();
        }
        let flags = (column.is_unsigned, column.is_zerofill);
        warn_on_deprecated_type(thd, t, !column.numeric_scale_null, flags);
    }
    def.sort_constraints();
    print_as_resolved(thd, &mut def)?;
    def.name.clone_from(&name.table_name);
    def.schema_ref.clone_from(&schema.name);
    def.schema_id = schema.id;
    def.is_temporary = is_temporary;
    def.foreign_keys.clear();
    def.triggers.clear();
    for (check, number) in def.check_constraints.iter_mut().zip(1..) {
        check.name = format!("{}_chk_{number}", name.table_name);
    }
    if is_temporary && let Some(encrypt_type) = def.options.get_str("encrypt_type") {
        if is_encrypted(encrypt_type.as_bytes()) {
            return Err(thd.my_error(ER_CANNOT_USE_ENCRYPTION_CLAUSE, &["temporary".into()]));
        }
        def.options.remove("encrypt_type");
    }
    if def.options.exists("secondary_load") {
        def.options.set_bool("secondary_load", false);
    }
    let row_type = def.options.get::<u64>("row_type").and_then(EnumRowFormat::from_number);
    let row_type = row_type.map_or(RowType::Default, dd_get_old_row_format);
    let now = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    (def.created, def.last_altered) = (now, now);
    let info = CreateInfo {
        info: HaCreateInfo {
            db_type: Some(hton.clone()),
            used_fields: HA_CREATE_USED_ENGINE,
            autoextend_size,
            row_type,
            key_block_size: def.options.get("key_block_size").unwrap_or(0),
            compress: def.options.get_str("compress").unwrap_or_default().as_bytes().to_vec(),
            options: if if_not_exists { HA_LEX_CREATE_IF_NOT_EXISTS } else { 0 }
                | if is_temporary { HA_LEX_CREATE_TMP_TABLE } else { 0 },
            ..HaCreateInfo::default()
        },
        ..CreateInfo::default()
    };
    let created = create_from_definition(thd, name, &info.info, &hton, def)
        .and_then(|()| match may_be_parent {
            true => match DictionaryClient::acquire_table(thd, &name.db, &name.table_name)? {
                Some(made) => adjust_fk_children_after_parent_def_change(thd, name, &made, None),
                None => Ok(()),
            },
            false => Ok(()),
        })
        .and_then(|()| match is_temporary {
            true => Ok(()),
            false => update_referencing_views_metadata(thd, name, None, Change::Update),
        });
    // A replica does not have the temporary table.
    let created = created.and_then(|()| match of_temporary && !is_temporary {
        true => statement_log::write_as_created(thd, name, &info),
        false => Ok(()),
    });
    end_statement(thd, created)
}

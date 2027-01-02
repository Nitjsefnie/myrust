// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc (mysqld_show_create, store_create_info, mysqld_show_create_db).

//! The statement that would make a table or a database again.

use super::{append_identifier, empty_string};
use crate::auth::precheck;
use crate::sql_alter::{
    CreateInfo, HA_CREATE_USED_AUTOEXTEND_SIZE, HA_CREATE_USED_DEFAULT_CHARSET, HA_CREATE_USED_ENGINE,
    HA_LEX_CREATE_IF_NOT_EXISTS,
};
use crate::sql_base::{OpenedTable, TemporaryTables, close_table, find_temporary_table, open_base_table, open_table};
use crate::sql_parse::Command;
use crate::sql_view::resolve_view;
use crate::table::{TableName, check_and_convert_db_name, same_name, table_name};
use crate::thread_tables::close_thread_tables;
use dd::bootstrapper::INFORMATION_SCHEMA_NAME;
use dd::dd_table::{GENERATED_INVISIBLE_PK_NAME, HA_OPTION_CREATE_EXTERNAL_TABLE, get_implicit_tablespace_options};
use dd::rj::Json;
use dd::{
    DictionaryClient, EnumCheckOption, EnumConstraintState, EnumEncryptionType, EnumRule, EnumSecurityType,
    EnumViewAlgorithm, ForeignKey, View,
};
use errors::*;
use handler::{append_unescaped, *};
use item::{Items, OpenTables, Printer, QT_HIDE_ROLLUP_FUNCTIONS, QT_NO_DEFAULT_DB, QT_TO_ARGUMENT_CHARSET};
use parser::{LexString, TableIdent};
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS};
use query::{Lex, Resolver};
use session::charset::CollationId;
use session::{InternalErrorHandler, MODE_ANSI, MODE_NO_DIR_IN_CREATE, Reported, Severity, SqlCondition, Sqlcom, Thd};
use strings::{
    CharsetInfo, MY_CS_PRIMARY, SqlString, copy_and_convert, my_charset_utf8mb3_general_ci as system_charset_info,
    my_charset_utf8mb4_0900_ai_ci,
};

const NAME_CHAR_LEN: u32 = crate::table::NAME_CHAR_LEN as u32;

/// SHOW CREATE TABLE, SHOW CREATE VIEW
pub fn show_create(command: Command, ident: &TableIdent, only_view: bool) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    precheck::show_create(thd, ident, only_view)?;
    let name = table_name(thd, ident)?;
    let open = if only_view { open_base_table } else { open_table };
    let mut table = match open(thd, &name, MdlType::SharedHighPrio)? {
        OpenedTable::Table(table) => table,
        OpenedTable::View(view) => return show_create_view(thd, protocol, &name, &view),
    };
    let created = if only_view {
        let args = [(&name.db).into(), (&name.table_name).into(), "VIEW".into()];
        Err(thd.my_error(ER_WRONG_OBJECT, &args))
    } else {
        store_create_info(thd, &mut table, None)
    };
    close_table(thd, table);
    let text = created?;
    let columns = [
        empty_string(b"Table", NAME_CHAR_LEN),
        empty_string(b"Create Table", text.len().max(1024) as u32),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    protocol.start_row();
    protocol.store_string(name.table_name.as_bytes(), system_charset_info);
    protocol.store_string(&text, system_charset_info);
    protocol.end_row(thd)?;
    thd.my_eof();
    Ok(())
}

/// `Show_create_error_handler`: a view that is invalid is shown all the same, with a warning.
struct ShowCreateErrorHandler(SqlCondition);

impl InternalErrorHandler for ShowCreateErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        match condition.mysql_errno {
            ER_TABLEACCESS_DENIED_ERROR | ER_COLUMNACCESS_DENIED_ERROR | ER_PROCACCESS_DENIED_ERROR => true,
            ER_BAD_FIELD_ERROR | ER_NO_SUCH_TABLE | ER_SP_DOES_NOT_EXIST => {
                *condition = self.0.clone();
                false
            }
            _ => false,
        }
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

fn show_create_view(thd: &mut Thd, protocol: &mut Protocol, name: &TableName, view: &View) -> Result<(), Reported> {
    precheck::show_create_view(thd, name)?;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        sql_command: Sqlcom::ShowCreate,
        ..Lex::default()
    };
    let args = [(&name.db).into(), (&name.table_name).into()];
    let text = session::message(ER_VIEW_INVALID, thd.message_language, &args);
    let invalid = SqlCondition::new(ER_VIEW_INVALID, Severity::Warning, text);
    thd.push_internal_handler(Box::new(ShowCreateErrorHandler(invalid)));
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let resolved = resolve_view(&mut r, view);
    thd.pop_internal_handler();
    close_thread_tables(thd, &mut tables);
    if resolved.is_err() {
        thd.check_killed()?;
        thd.check_error()?;
    }
    let text = view_store_create_info(thd, &items, &lex, view);
    let collation = |id: u64| CollationId(id as u16).get().unwrap_or(system_charset_info);
    // MY_CS_NAME_SIZE
    const NAME_SIZE: u32 = 32;
    let columns = [
        empty_string(b"View", NAME_CHAR_LEN),
        empty_string(b"Create View", text.len().max(1024) as u32),
        empty_string(b"character_set_client", NAME_SIZE),
        empty_string(b"collation_connection", NAME_SIZE),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    protocol.start_row();
    protocol.store_string(name.table_name.as_bytes(), system_charset_info);
    protocol.store_string(&text, my_charset_utf8mb4_0900_ai_ci);
    let client = collation(view.client_collation_id).csname;
    protocol.store_string(client.as_bytes(), system_charset_info);
    let connection = collation(view.connection_collation_id).m_coll_name;
    protocol.store_string(connection.as_bytes(), system_charset_info);
    protocol.end_row(thd)?;
    thd.my_eof();
    Ok(())
}

/// `view_store_create_info`, `view_store_options`
fn view_store_create_info(thd: &Thd, items: &Items, lex: &Lex, view: &View) -> Vec<u8> {
    let mut out = b"CREATE ".to_vec();
    if thd.variables.sql_mode & MODE_ANSI == 0 {
        out.text(match view.algorithm {
            EnumViewAlgorithm::Undefined => "ALGORITHM=UNDEFINED ",
            EnumViewAlgorithm::TemporaryTable => "ALGORITHM=TEMPTABLE ",
            EnumViewAlgorithm::Merge => "ALGORITHM=MERGE ",
        });
        out.text("DEFINER=");
        append_identifier(thd, &mut out, view.definer_user.as_bytes());
        out.push(b'@');
        append_identifier(thd, &mut out, view.definer_host.as_bytes());
        out.text(match view.security_type {
            EnumSecurityType::Invoker => " SQL SECURITY INVOKER ",
            EnumSecurityType::Default | EnumSecurityType::Definer => " SQL SECURITY DEFINER ",
        });
    }
    out.text("VIEW ");
    if thd.db().is_none_or(|db| **db != *view.schema_ref.as_bytes()) {
        append_identifier(thd, &mut out, view.schema_ref.as_bytes());
        out.push(b'.');
    }
    append_identifier(thd, &mut out, view.name.as_bytes());
    let names = (1..).map_while(|i: u32| view.column_names.get_str(&i.to_string()));
    for (i, name) in names.enumerate() {
        out.text(if i > 0 { "," } else { " (" });
        append_identifier(thd, &mut out, name.as_bytes());
    }
    out.text(if view.column_names.is_empty() { " AS " } else { ") AS " });
    let query_type = QT_TO_ARGUMENT_CHARSET | QT_NO_DEFAULT_DB | QT_HIDE_ROLLUP_FUNCTIONS;
    if let Some(unit) = lex.unit {
        lex.print(&mut Printer::new(items, thd, &mut out, query_type), unit);
    }
    out.text(match view.check_option {
        EnumCheckOption::None => "",
        EnumCheckOption::Local => " WITH LOCAL CHECK OPTION",
        EnumCheckOption::Cascaded => " WITH CASCADED CHECK OPTION",
    });
    out
}

/// Text that is put together.
trait Append {
    fn text(&mut self, text: &str);
}

impl Append for Vec<u8> {
    fn text(&mut self, text: &str) {
        self.extend_from_slice(text.as_bytes());
    }
}

/// ` COMMENT 'text'`
fn append_quoted(out: &mut Vec<u8>, before: &str, value: &[u8], after: &str) {
    out.text(before);
    append_unescaped(out, value);
    out.text(after);
}

/// Whether the name of a collation is told beside that of its character set.
fn append_collation(out: &mut Vec<u8>, charset: &CharsetInfo, before: &str) {
    if charset.state & MY_CS_PRIMARY == 0 || std::ptr::eq(charset, my_charset_utf8mb4_0900_ai_ci) {
        out.text(before);
        out.text(charset.m_coll_name);
    }
}

/// `table_has_generated_invisible_primary_key`
pub fn has_generated_invisible_primary_key(share: &TableShare) -> bool {
    let is_generated = |field: &Field| {
        field.field_name.eq_ignore_ascii_case(GENERATED_INVISIBLE_PK_NAME)
            && field.hidden == HiddenType::HiddenUser
            && field.auto_flags & NEXT_NUMBER != 0
    };
    share.db_type.flags() & HTON_SUPPORTS_GENERATED_INVISIBLE_PK != 0
        && share.has_primary_key()
        && share.fields.first().is_some_and(is_generated)
        && share.keys[share.primary_key as usize].user_parts().len() == 1
}

/// `print_default_clause`: what stands behind DEFAULT, and whether it is in a comment, since the type cannot have one.
/// The row is the one of default values.
pub fn print_default_clause(
    thd: &mut Thd,
    field: &Field,
    row: &Record,
    quoted: bool,
) -> Result<Option<(Vec<u8>, bool)>, Reported> {
    let has_default = field.flags & NO_DEFAULT_VALUE_FLAG == 0 && field.auto_flags & NEXT_NUMBER == 0;
    if field.is_gcol() || !has_default {
        return Ok(None);
    }
    let mut out = Vec::new();
    if let Some(expr) = &field.default_val_expr {
        out.push(b'(');
        out.extend_from_slice(&expr.expr);
        out.push(b')');
        return Ok(Some((out, false)));
    }
    if field.field_type() == FieldType::Blob {
        return Ok(None);
    }
    if field.has_insert_default_datetime_value_expression() {
        out.text(&current_timestamp(field));
        return Ok(Some((out, false)));
    }
    if field.is_null(row) {
        if field.is_nullable() && quoted {
            return Ok(Some((b"NULL".to_vec(), false)));
        }
        return Ok(None);
    }
    let as_a_comment = field.field_type() == FieldType::Json;
    if as_a_comment {
        let args = [(&field.field_name).into()];
        thd.push_warning(Severity::Warning, ER_BLOB_CANT_HAVE_DEFAULT, &args);
    }
    if field.field_type() == FieldType::Bit {
        out.text(&format!("b'{:b}'", field.val_int(thd, row)?));
        return Ok(Some((out, as_a_comment)));
    }
    let mut buf = SqlString::default();
    let value = field.val_str(thd, row, &mut buf)?;
    if value.is_empty() {
        out.text(if quoted { "''" } else { "" });
        return Ok(Some((out, as_a_comment)));
    }
    let mut text = Vec::new();
    // The bytes of a binary column are text only if they are one in UTF-8.
    let cs = match field.charset.csname {
        "binary" => system_charset_info,
        _ => field.charset,
    };
    let errors = if cs.csname == system_charset_info.csname {
        text.extend_from_slice(value);
        u32::from(cs.well_formed_len(value, value.len()).0 != value.len())
    } else {
        copy_and_convert(&mut text, system_charset_info, value, cs)
    };
    if errors > 0 {
        out.text("0x");
        value.iter().for_each(|b| out.text(&format!("{b:02X}")));
    } else if quoted {
        append_unescaped(&mut out, &text);
    } else {
        out = text;
    }
    Ok(Some((out, as_a_comment)))
}

pub(crate) fn current_timestamp(field: &Field) -> String {
    match field.dec {
        0 => "CURRENT_TIMESTAMP".to_owned(),
        dec => format!("CURRENT_TIMESTAMP({dec})"),
    }
}

/// The format of an external table's dates, which `ENGINE_ATTRIBUTE` holds; `None` if it holds something else.
fn external_format(field: &Field) -> Option<Vec<u8>> {
    let json = Json::parse(&field.engine_attribute)?;
    let get = |key: &str| json.get(key);
    let format = match field.field_type() {
        FieldType::Date => get("date_format"),
        FieldType::Time => get("time_format"),
        FieldType::Timestamp | FieldType::Datetime => get("datetime_format").or_else(|| get("timestamp_format")),
        _ => None,
    };
    format?.as_bytes().map(<[u8]>::to_vec)
}

/// MySQL makes a temporary table for it with `create_tmp_table`.
fn is_schema_table(share: &TableShare) -> bool {
    share.db == INFORMATION_SCHEMA_NAME
}

/// One column, without the comma before it.
fn append_column(
    thd: &mut Thd,
    out: &mut Vec<u8>,
    share: &TableShare,
    def: &dd::Table,
    field: &Field,
    row: &Record,
) -> Result<(), Reported> {
    out.text("  ");
    append_identifier(thd, out, field.field_name.as_bytes());
    out.push(b' ');
    let mut sql_type = SqlString::new(system_charset_info);
    field.sql_type(&mut sql_type);
    out.extend_from_slice(sql_type.as_bytes());
    if field.has_charset() {
        let explicit = def
            .get_column(&field.field_name)
            .is_some_and(|c| c.is_explicit_collation);
        let same = |a: &CharsetInfo, b: &CharsetInfo| std::ptr::eq(a, b);
        let default = my_charset_utf8mb4_0900_ai_ci;
        if !same(field.charset, share.table_charset) || explicit {
            out.text(" CHARACTER SET ");
            out.text(field.charset.csname);
        }
        if field.charset.state & MY_CS_PRIMARY == 0
            || explicit
            || same(field.charset, default) && !same(share.table_charset, default)
        {
            out.text(" COLLATE ");
            out.text(field.charset.m_coll_name);
        }
    }
    if let Some(gcol) = &field.gcol_info {
        out.text(" GENERATED ALWAYS AS (");
        out.extend_from_slice(&gcol.expr);
        out.text(if gcol.stored { ") STORED" } else { ") VIRTUAL" });
    }
    if let Some(policy) = &field.masking_policy {
        out.text(" MASKING POLICY ");
        append_identifier(thd, out, policy.as_bytes());
    }
    if field.flags & NOT_NULL_FLAG != 0 {
        out.text(" NOT NULL");
    } else if field.field_type() == FieldType::Timestamp {
        // By default a TIMESTAMP is NOT NULL.
        out.text(" NULL");
    }
    if field.flags & NOT_SECONDARY_FLAG != 0 {
        out.text(" NOT SECONDARY");
    }
    if let FieldKind::Geometry { srid: Some(srid), .. } = field.kind {
        out.text(&format!(" /*!80003 SRID {srid} */"));
    }
    out.text(match field.flags >> FIELD_FLAGS_STORAGE_MEDIA & 3 {
        1 => " /*!50606 STORAGE DISK */",
        2 => " /*!50606 STORAGE MEMORY */",
        _ => "",
    });
    out.text(match field.flags >> FIELD_FLAGS_COLUMN_FORMAT & 3 {
        1 => " /*!50606 COLUMN_FORMAT FIXED */",
        2 => " /*!50606 COLUMN_FORMAT DYNAMIC */",
        _ => "",
    });
    if is_schema_table(share) && !field.is_nullable() && field.field_type() != FieldType::Blob {
        out.text(match field.field_type() {
            FieldType::Datetime => " DEFAULT '0000-00-00 00:00:00'",
            _ if field.is_str() => " DEFAULT ''",
            _ => " DEFAULT '0'",
        });
    } else if let Some((value, as_a_comment)) = print_default_clause(thd, field, row, true)? {
        out.text(if as_a_comment { " /*  DEFAULT " } else { " DEFAULT " });
        out.extend_from_slice(&value);
        out.text(if as_a_comment { " */ " } else { "" });
    }
    if field.has_update_default_datetime_value_expression() {
        out.text(" ON UPDATE ");
        out.text(&current_timestamp(field));
    }
    if field.auto_flags & NEXT_NUMBER != 0 {
        out.text(" AUTO_INCREMENT");
    }
    if field.hidden == HiddenType::HiddenUser {
        out.text(" /*!80023 INVISIBLE */");
    }
    if !field.comment.is_empty() {
        append_quoted(out, " COMMENT ", &field.comment, "");
    }
    if !field.engine_attribute.is_empty() {
        match external_format(field) {
            Some(format) => append_quoted(out, " /*!90300 EXTERNAL_FORMAT ", &format, " */"),
            None => append_quoted(out, " /*!80021 ENGINE_ATTRIBUTE ", &field.engine_attribute, " */"),
        }
    }
    if !field.secondary_engine_attribute.is_empty() {
        let before = " /*!80021 SECONDARY_ENGINE_ATTRIBUTE ";
        append_quoted(out, before, &field.secondary_engine_attribute, " */");
    }
    Ok(())
}

fn append_key(thd: &Thd, out: &mut Vec<u8>, share: &TableShare, i: usize, key: &Key) {
    out.text(",\n  ");
    if i as u32 == share.primary_key && key.name == "PRIMARY" {
        out.text("PRIMARY KEY");
    } else {
        out.text(match key.flags {
            flags if flags & HA_NOSAME != 0 => "UNIQUE KEY ",
            flags if flags & HA_FULLTEXT != 0 => "FULLTEXT KEY ",
            flags if flags & HA_SPATIAL != 0 => "SPATIAL KEY ",
            _ => "KEY ",
        });
        append_identifier(thd, out, key.name.as_bytes());
    }
    out.text(" (");
    for (j, part) in key.user_parts().iter().enumerate() {
        if j > 0 {
            out.push(b',');
        }
        let field = &share.fields[part.field_index as usize];
        match &field.gcol_info {
            Some(gcol) if field.is_field_for_functional_index() => {
                out.push(b'(');
                out.extend_from_slice(&gcol.expr);
                out.push(b')');
            }
            _ => append_identifier(thd, out, field.field_name.as_bytes()),
        }
        if u32::from(part.length) != field.key_length() && key.flags & (HA_FULLTEXT | HA_SPATIAL) == 0 {
            let charset = part.prefix_field.as_ref().map_or(field.charset, |f| f.charset);
            out.text(&format!("({})", u32::from(part.length) / charset.mbmaxlen));
        }
        if part.key_part_flag & HA_REVERSE_SORT != 0 {
            out.text(" DESC");
        }
    }
    out.push(b')');
    store_key_options(thd, out, share, key);
    if let Some(parser) = &key.parser_name {
        out.text(" /*!50100 WITH PARSER ");
        append_identifier(thd, out, parser.as_bytes());
        out.text(" */ ");
    }
}

fn store_key_options(thd: &Thd, out: &mut Vec<u8>, share: &TableShare, key: &Key) {
    if thd.variables.sql_mode & MODE_ANSI != 0 {
        return;
    }
    if key.is_algorithm_explicit {
        out.text(match key.algorithm {
            KeyAlgorithm::Btree => " USING BTREE",
            KeyAlgorithm::Hash => " USING HASH",
            KeyAlgorithm::Rtree => " USING RTREE",
            _ => "",
        });
    }
    if key.flags & HA_USES_BLOCK_SIZE != 0 && share.key_block_size != key.block_size {
        out.text(&format!(" KEY_BLOCK_SIZE={}", key.block_size));
    }
    if key.flags & HA_USES_COMMENT != 0 {
        append_quoted(out, " COMMENT ", &key.comment, "");
    }
    if !key.is_visible {
        out.text(" /*!80000 INVISIBLE */");
    }
    if !key.engine_attribute.is_empty() {
        append_quoted(out, " /*!80021 ENGINE_ATTRIBUTE ", &key.engine_attribute, " */");
    }
    if !key.secondary_engine_attribute.is_empty() {
        let before = " /*!80021 SECONDARY_ENGINE_ATTRIBUTE ";
        append_quoted(out, before, &key.secondary_engine_attribute, " */");
    }
}

/// `print_foreign_key_info`
fn print_foreign_key(thd: &Thd, out: &mut Vec<u8>, db: &str, def: &dd::Table, fk: &ForeignKey) {
    let list = |out: &mut Vec<u8>, names: &mut dyn Iterator<Item = &String>| {
        out.text(" (");
        for (i, name) in names.enumerate() {
            out.text(if i > 0 { ", " } else { "" });
            append_identifier(thd, out, name.as_bytes());
        }
        out.push(b')');
    };
    out.text(",\n  CONSTRAINT ");
    append_identifier(thd, out, fk.name.as_bytes());
    out.text(" FOREIGN KEY");
    let columns = fk.elements.iter();
    list(
        out,
        &mut columns.clone().map(|e| &def.columns[e.column_opx as usize].name),
    );
    out.text(" REFERENCES ");
    if !same_name(db, &fk.referenced_table_schema_name) {
        append_identifier(thd, out, fk.referenced_table_schema_name.as_bytes());
        out.push(b'.');
    }
    append_identifier(thd, out, fk.referenced_table_name.as_bytes());
    list(out, &mut columns.map(|e| &e.referenced_column_name));
    for (rule, event) in [(fk.delete_rule, " ON DELETE"), (fk.update_rule, " ON UPDATE")] {
        let action = match rule {
            EnumRule::NoAction => continue,
            EnumRule::Restrict => " RESTRICT",
            EnumRule::Cascade => " CASCADE",
            EnumRule::SetNull => " SET NULL",
            EnumRule::SetDefault => " SET DEFAULT",
        };
        out.text(event);
        out.text(action);
    }
}

/// `is_encrypted`
pub(crate) fn is_encrypted(encrypt_type: &[u8]) -> bool {
    !encrypt_type.is_empty() && !encrypt_type.eq_ignore_ascii_case(b"n")
}

/// `store_create_info`: the CREATE TABLE statement. `for_log`: it is not for SHOW but for the log, which gets what this statement has made, and of the engine
/// and the character set only what it has named.
pub fn store_create_info(thd: &mut Thd, table: &mut Table, for_log: Option<&CreateInfo>) -> Result<Vec<u8>, Reported> {
    let share = table.share.clone();
    let own;
    let def: &dd::Table = match find_temporary_table(thd, &share.db, &share.table_name) {
        Some(place) if share.tmp_table != TmpTableType::NoTmpTable => {
            own = thd.slot::<TemporaryTables>().tables[place].tmp_table_def.clone();
            &own
        }
        _ => {
            let def = share.dd_table.as_ref().and_then(|def| def.downcast_ref());
            def.expect("the table comes from the dictionary")
        }
    };
    let mut out = Vec::new();
    out.text(
        if share.tmp_table != TmpTableType::NoTmpTable || is_schema_table(&share) {
            "CREATE TEMPORARY TABLE "
        } else if share.db_create_options & HA_OPTION_CREATE_EXTERNAL_TABLE != 0 {
            "CREATE EXTERNAL TABLE "
        } else {
            "CREATE TABLE "
        },
    );
    if for_log.is_some_and(|info| info.info.options & HA_LEX_CREATE_IF_NOT_EXISTS != 0) {
        out.text("IF NOT EXISTS ");
    }
    if for_log.is_some() && thd.db().is_none_or(|db| **db != *share.db.as_bytes()) {
        append_identifier(thd, &mut out, share.db.as_bytes());
        out.push(b'.');
    }
    append_identifier(thd, &mut out, share.table_name.as_bytes());
    out.text(" (\n");
    let skip_gipk = for_log.is_none()
        && has_generated_invisible_primary_key(&share)
        && !thd.variables.show_gipk_in_create_table_and_information_schema;
    let shown = share.fields.iter().skip(skip_gipk.into());
    for (i, field) in shown.filter(|f| !f.is_hidden_by_system()).enumerate() {
        out.text(if i > 0 { ",\n" } else { "" });
        append_column(thd, &mut out, &share, def, field, &share.default_values)?;
    }
    for (i, key) in share.keys.iter().enumerate().skip(skip_gipk.into()) {
        append_key(thd, &mut out, &share, i, key);
    }
    for fk in &def.foreign_keys {
        print_foreign_key(thd, &mut out, &share.db, def, fk);
    }
    for check in &def.check_constraints {
        out.text(",\n  CONSTRAINT ");
        append_identifier(thd, &mut out, check.name.as_bytes());
        out.text(" CHECK (");
        out.extend_from_slice(&check.check_clause);
        out.push(b')');
        if check.constraint_state == EnumConstraintState::NotEnforced {
            out.text(" /*!80016 NOT ENFORCED */");
        }
    }
    out.text("\n)");
    let of_select = |i: &CreateInfo| i.select_field_count > 0 && i.hton().flags() & HTON_SUPPORTS_ATOMIC_DDL != 0;
    if for_log.is_some_and(|i| of_select(i) || i.transactional_ddl) {
        out.text(" START TRANSACTION");
    }
    if thd.variables.sql_mode & MODE_ANSI == 0 {
        append_table_options(thd, &mut out, table, def, (skip_gipk, for_log))?;
        if let Some(info) = &share.part_info {
            out.extend(crate::sql_partition::show_partitioning(thd, info));
        }
    }
    Ok(out)
}

/// ` NAME=n` for what is not 0.
fn append_number(out: &mut Vec<u8>, name: &str, value: u64) {
    if value != 0 {
        out.text(&format!(" {name}={value}"));
    }
}

fn append_table_options(
    thd: &mut Thd,
    out: &mut Vec<u8>,
    table: &mut Table,
    def: &dd::Table,
    (skip_gipk, for_log): (bool, Option<&CreateInfo>),
) -> Result<(), Reported> {
    let share = table.share.clone();
    let names = |what| for_log.is_none_or(|info| info.uses(what));
    let is_temporary = share.tmp_table != TmpTableType::NoTmpTable;
    let explicit = is_temporary || def.options.get_bool("explicit_tablespace").unwrap_or(false);
    let tablespace = share.tablespace.as_ref().filter(|_| explicit);
    let storage_media: u32 = def.options.get("storage").unwrap_or(0);
    if tablespace.is_some() || storage_media != 0 {
        out.text(" /*!50100");
        if let Some(tablespace) = tablespace {
            out.text(" TABLESPACE ");
            append_identifier(thd, out, tablespace.as_bytes());
        }
        out.text(match storage_media {
            1 => " STORAGE DISK",
            2 => " STORAGE MEMORY",
            _ => "",
        });
        out.text(" */");
    }
    let autoextend_size = match for_log {
        Some(info) if info.uses(HA_CREATE_USED_AUTOEXTEND_SIZE) => info.info.autoextend_size,
        Some(_) => 0,
        None => get_implicit_tablespace_options(thd, def)?,
    };
    if autoextend_size > 0 {
        out.text(&format!(" /*!80023 AUTOEXTEND_SIZE={autoextend_size} */"));
    }
    if names(HA_CREATE_USED_ENGINE) {
        out.text(" ENGINE=");
        let has_blob = || share.fields.iter().any(|f| f.field_type() == FieldType::Blob);
        out.text(match is_schema_table(&share) && has_blob() {
            true => "InnoDB",
            false => table.file.table_type(),
        });
    }
    if share.found_next_number_field.is_some() && !skip_gipk {
        // `update_create_info` of the engines
        if let Err(error) = table.info(thd, HA_STATUS_AUTO) {
            return Err(table.print_error(thd, error));
        }
        let next = table.file.stats().auto_increment_value;
        append_number(out, "AUTO_INCREMENT", if next > 1 { next } else { 0 });
    }
    if names(HA_CREATE_USED_DEFAULT_CHARSET) {
        out.text(" DEFAULT CHARSET=");
        out.text(share.table_charset.csname);
        append_collation(out, share.table_charset, " COLLATE=");
    }
    append_number(out, "MIN_ROWS", share.min_rows);
    append_number(out, "MAX_ROWS", share.max_rows);
    append_number(out, "AVG_ROW_LENGTH", share.avg_row_length.into());
    let options = [
        (HA_OPTION_PACK_KEYS, " PACK_KEYS=1"),
        (HA_OPTION_NO_PACK_KEYS, " PACK_KEYS=0"),
        (HA_OPTION_STATS_PERSISTENT, " STATS_PERSISTENT=1"),
        (HA_OPTION_NO_STATS_PERSISTENT, " STATS_PERSISTENT=0"),
    ];
    for (_, text) in options.iter().filter(|(bit, _)| share.db_create_options & bit != 0) {
        out.text(text);
    }
    out.text(match share.stats_auto_recalc {
        Some(true) => " STATS_AUTO_RECALC=1",
        Some(false) => " STATS_AUTO_RECALC=0",
        None => "",
    });
    append_number(out, "STATS_SAMPLE_PAGES", share.stats_sample_pages.into());
    let options = [
        (HA_OPTION_CHECKSUM, " CHECKSUM=1"),
        (HA_OPTION_DELAY_KEY_WRITE, " DELAY_KEY_WRITE=1"),
    ];
    for (_, text) in options.iter().filter(|(bit, _)| share.db_create_options & bit != 0) {
        out.text(text);
    }
    let row_type = match thd.variables.show_create_table_verbosity {
        true => share.real_row_type,
        false => share.row_type,
    };
    if thd.variables.show_create_table_verbosity || row_type != RowType::Default {
        out.text(" ROW_FORMAT=");
        out.text(ha_row_type(row_type));
    }
    append_number(out, "KEY_BLOCK_SIZE", share.key_block_size.into());
    if !share.compress.is_empty() {
        append_quoted(out, " COMPRESSION=", &share.compress, "");
    }
    if should_print_encryption_clause(thd, &share)? {
        // A table in a general tablespace has the clause in a comment.
        let general = tablespace.is_some_and(|name| {
            !["innodb_file_per_table", "innodb_temporary", "innodb_system", "mysql"].contains(&name.as_str())
        });
        out.text(if general {
            " /*!80016 ENCRYPTION="
        } else {
            " ENCRYPTION="
        });
        let own: &[u8] = if share.encrypt_type.is_empty() {
            b"N"
        } else {
            &share.encrypt_type
        };
        append_unescaped(out, own);
        out.text(if general { " */" } else { "" });
    }
    if !share.comment.is_empty() {
        append_quoted(out, " COMMENT=", &share.comment, "");
    }
    if !share.connect_string.is_empty() {
        append_quoted(out, " CONNECTION=", &share.connect_string, "");
    }
    if let Some(engine) = &share.secondary_engine
        && !is_temporary
        && !thd.variables.show_create_table_skip_secondary_engine
    {
        out.text(" SECONDARY_ENGINE=");
        out.extend_from_slice(engine);
    }
    if !share.engine_attribute.is_empty() {
        // Written again from its value, as MySQL does.
        let text = match Json::parse(&share.engine_attribute) {
            Some(json @ Json::Object(_)) if for_log.is_none() => json.to_text(),
            _ => share.engine_attribute.clone(),
        };
        if text != b"{}" {
            append_quoted(out, " /*!80021 ENGINE_ATTRIBUTE=", &text, " */");
        }
    }
    if !share.secondary_engine_attribute.is_empty() {
        let before = " /*!80021 SECONDARY_ENGINE_ATTRIBUTE=";
        append_quoted(out, before, &share.secondary_engine_attribute, " */");
    }
    let directories = [("DATA", "data_file_name"), ("INDEX", "index_file_name")];
    for (what, key) in directories {
        if let Some(name) = def.options.get_str(key)
            && thd.variables.sql_mode & MODE_NO_DIR_IN_CREATE == 0
        {
            let length = name.rfind('/').map_or(0, |at| at + 1);
            out.text(&format!(" {what} DIRECTORY='{}'", &name[..length]));
        }
    }
    Ok(())
}

/// `ha_row_type`
pub fn ha_row_type(row_type: RowType) -> &'static str {
    match row_type {
        RowType::Default => "",
        RowType::Fixed => "FIXED",
        RowType::Dynamic => "DYNAMIC",
        RowType::Compressed => "COMPRESSED",
        RowType::Redundant => "REDUNDANT",
        RowType::Compact => "COMPACT",
        RowType::Paged => "PAGED",
    }
}

/// The clause is told when the table is encrypted, or when its database has another default.
fn should_print_encryption_clause(thd: &mut Thd, share: &TableShare) -> Result<bool, Reported> {
    if share.tmp_table != TmpTableType::NoTmpTable {
        return Ok(false);
    }
    let Some(schema) = DictionaryClient::acquire_schema(thd, &share.db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&share.db).into()]));
    };
    let encrypted = is_encrypted(&share.encrypt_type);
    Ok(encrypted || (schema.default_encryption == EnumEncryptionType::Yes) != encrypted)
}

/// SHOW CREATE DATABASE
pub fn show_create_database(command: Command, name: &LexString, if_not_exists: bool) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let db = check_and_convert_db_name(thd, name)?;
    crate::auth::precheck::show_create_database(thd, &db)?;
    let (mut charset, mut encrypted, mut read_only) = (system_charset_info, false, false);
    if !db.eq_ignore_ascii_case(dd::bootstrapper::INFORMATION_SCHEMA_NAME) {
        crate::lock::mdl_lock_schema(thd, &db, crate::mdl::MdlDuration::Transaction)?;
        let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
            return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
        };
        let collation = CollationId(schema.default_collation_id as u16).get();
        charset = collation.unwrap_or_else(|| thd.variables.collation_server.get().expect("a server has one"));
        encrypted = schema.default_encryption == EnumEncryptionType::Yes;
        read_only = schema.read_only();
    }
    let columns = [
        empty_string(b"Database", NAME_CHAR_LEN),
        empty_string(b"Create Database", 1024),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    let mut out = b"CREATE DATABASE ".to_vec();
    out.text(if if_not_exists { "/*!32312 IF NOT EXISTS*/ " } else { "" });
    append_identifier(thd, &mut out, db.as_bytes());
    out.text(" /*!40100 DEFAULT CHARACTER SET ");
    out.text(charset.csname);
    append_collation(&mut out, charset, " COLLATE ");
    out.text(" */ /*!80016 DEFAULT ENCRYPTION=");
    out.text(if encrypted { "'Y' */" } else { "'N' */" });
    out.text(if read_only { " /* READ ONLY = 1 */" } else { "" });
    protocol.start_row();
    protocol.store_string(db.as_bytes(), system_charset_info);
    protocol.store_string(&out, system_charset_info);
    protocol.end_row(thd)?;
    thd.my_eof();
    Ok(())
}

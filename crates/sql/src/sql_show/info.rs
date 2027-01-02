// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/info_schema/show.cc, sql/dd/info_schema/show_query_builder.cc, sql/sql_show_status.cc,
// sql/sql_show.cc (the statements that read a schema table).

//! The SHOW statements that are queries: a SELECT over a derived table over a view of `information_schema`, in which the columns have
//! the names that SHOW gives them, so that LIKE and WHERE can use these.

use crate::sql_base::find_temporary_table;
use crate::sql_parse::Command;
use crate::sql_select;
use crate::system_tables::TableStatistics;
use crate::table::{TableName, check_and_convert_db_name, lower_case};
use dd::DictionaryClient;
use errors::{ER_BAD_DB_ERROR, ER_NO_DB_ERROR, ER_NO_SUCH_TABLE, ER_UNKNOWN_TABLE};
use parser::client_charset::Utf8mb4;
use parser::{
    Expr, LexString, ParserOptions, PtQueryExpressionBody, PtQuerySpecification, QueryExpressionBodyKind, ShowCmdType,
    Statement, TableIdent, VarType, WildOrWhere,
};
use session::auth_acls::SELECT_ACL;
use session::{GLOBAL, MODE_NO_BACKSLASH_ESCAPES, Reported, Sqlcom, Thd};
use strings::{SqlString, my_charset_utf8mb4_bin};

/// A SHOW statement as a query.
struct ShowQuery<'a> {
    sql_command: Sqlcom,
    /// The view, with its database.
    from: (&'a str, &'a str),
    /// The columns of the view, and what SHOW calls them. Those that begin with a dot are for the order only.
    columns: Vec<(&'a str, String)>,
    /// On the columns of the view.
    conditions: Vec<String>,
    order: &'a [&'a str],
    extended: bool,
    /// The temporary table that it is about: `from` is the table of its columns or keys then.
    temporary: Option<TableName>,
}

const INFORMATION_SCHEMA: &str = "information_schema";

fn identifier(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn literal(thd: &Thd, text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text).replace('\'', "''");
    match thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES {
        0 => format!("_utf8mb4'{}'", text.replace('\\', "\\\\")),
        _ => format!("_utf8mb4'{text}'"),
    }
}

/// `PTI_text_literal_text_string`: takes the pattern as text of the client, though the parser has converted it already, and converts it into the
/// character set of the connection; here it is UTF-8 in the end.
fn pattern(thd: &Thd, wild: &[u8]) -> Vec<u8> {
    let client = thd.variables.character_set_client.get();
    let connection = thd.variables.collation_connection.get();
    let (Some(client), Some(connection)) = (client, connection) else {
        return wild.to_vec();
    };
    let mut text = SqlString::from_bytes(wild, client);
    for to in [connection, my_charset_utf8mb4_bin] {
        let mut converted = SqlString::default();
        converted.copy_converted(text.as_bytes(), text.charset(), to);
        text = SqlString::from_vec(converted.into_vec(), to);
    }
    text.into_vec()
}

/// `convert_table_name_case`
fn name_case(name: &[u8]) -> Vec<u8> {
    match GLOBAL.lower_case_table_names.get() {
        0 => name.to_vec(),
        _ => lower_case(&String::from_utf8_lossy(name)).into_bytes(),
    }
}

fn columns<'a>(names: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
    names
        .iter()
        .map(|(field, alias)| (*field, (*alias).to_owned()))
        .collect()
}

/// `alias (pattern)`
fn with_pattern(alias: String, wild: Option<&LexString>) -> String {
    match wild {
        Some(wild) => format!("{alias} ({})", String::from_utf8_lossy(wild)),
        None => alias,
    }
}

fn specification(body: &mut PtQueryExpressionBody) -> &mut PtQuerySpecification {
    match &mut body.kind {
        QueryExpressionBodyKind::QuerySpecification(block) => block,
        QueryExpressionBodyKind::QueryExpression(expression) => specification(&mut expression.body),
        _ => unreachable!("the query below has one block"),
    }
}

impl ShowQuery<'_> {
    fn text(&self, like: &str) -> String {
        let hidden = |alias: &str| alias.starts_with('.');
        let shown = self.columns.iter().filter(|c| !hidden(&c.1)).map(|c| identifier(&c.1));
        let inner = self
            .columns
            .iter()
            .map(|(field, alias)| format!("{field} AS {}", identifier(alias)));
        let (schema, view) = self.from;
        let conditions = match self.conditions.is_empty() {
            true => String::new(),
            false => format!(" WHERE {}", self.conditions.join(" AND ")),
        };
        let mut text = format!(
            "SELECT {} FROM (SELECT {} FROM {schema}.{view}{conditions}) {view}{like}",
            shown.collect::<Vec<_>>().join(", "),
            inner.collect::<Vec<_>>().join(", ")
        );
        for (i, column) in self.order.iter().enumerate() {
            text.push_str(if i == 0 { " ORDER BY " } else { ", " });
            text.push_str(&identifier(column));
        }
        text
    }

    /// `prepare_like_item`, or the condition after WHERE.
    fn run(self, command: Command, like: &str, filter: WildOrWhere) -> Result<(), Reported> {
        let Command {
            thd,
            protocol,
            param_list,
            params,
            only_prepare,
            ..
        } = command;
        let like = filter.wild.map(|wild| {
            format!(
                " WHERE {} LIKE {}",
                identifier(like),
                literal(thd, &pattern(thd, &wild))
            )
        });
        let text = self.text(&like.unwrap_or_default()).into_bytes();
        let options = ParserOptions {
            charset: &Utf8mb4,
            sql_mode: thd.variables.sql_mode,
            ..query::parser_options(thd)?
        };
        let (parsed, _) = query::parse_sql(thd, &text, &options)?;
        let Statement::Select(mut select) = parsed.statement else {
            unreachable!("it is a query")
        };
        if let Some(where_) = filter.where_ {
            specification(&mut select.qe).opt_where_clause = Some(where_);
        }
        let slot = thd.slot::<TableStatistics>();
        (slot.sql_command, slot.extended_show) = (self.sql_command, self.extended);
        slot.temporary = self.temporary;
        let sql_command = self.sql_command;
        let command = Command {
            thd: &mut *thd,
            protocol,
            text: text.into(),
            param_list,
            params,
            only_prepare,
        };
        let result = sql_select::execute(
            command,
            sql_command,
            Box::new(move |r| {
                let cmd = sql_select::make_cmd(r, *select)?;
                r.lex.sql_command = sql_command;
                Ok(cmd)
            }),
        );
        *thd.slot::<TableStatistics>() = TableStatistics::default();
        result
    }
}

/// The database that the statement names, or the current one. It must be there, which is told to everybody.
fn database(thd: &mut Thd, name: Option<&LexString>) -> Result<String, Reported> {
    let db = match (name, thd.db().cloned()) {
        (Some(name), _) => check_and_convert_db_name(thd, name)?,
        (None, Some(db)) => String::from_utf8_lossy(&db).into_owned(),
        (None, None) => return Err(thd.my_error(ER_NO_DB_ERROR, &[])),
    };
    let db = match db.eq_ignore_ascii_case(INFORMATION_SCHEMA) {
        true => INFORMATION_SCHEMA.to_owned(),
        false => db,
    };
    if DictionaryClient::acquire_schema(thd, &db)?.is_none() {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    }
    Ok(db)
}

/// The database of a statement about all that is in it: who asks has some privilege there.
fn visible_database(thd: &mut Thd, name: Option<&LexString>) -> Result<String, Reported> {
    let db = database(thd, name)?;
    crate::auth::precheck::show_schema(thd, &db)?;
    Ok(db)
}

/// SHOW CHARACTER SET
pub fn show_charsets(command: Command, filter: WildOrWhere) -> Result<(), Reported> {
    let is_general = command
        .thd
        .variables
        .default_collation_for_utf8mb4
        .get()
        .is_some_and(|c| c.m_coll_name == "utf8mb4_general_ci");
    let default = if is_general {
        "IF(CHARACTER_SET_NAME = 'utf8mb4', 'utf8mb4_general_ci', DEFAULT_COLLATE_NAME)"
    } else {
        "DEFAULT_COLLATE_NAME"
    };
    let query = ShowQuery {
        sql_command: Sqlcom::ShowCharsets,
        from: (INFORMATION_SCHEMA, "CHARACTER_SETS"),
        columns: columns(&[
            ("CHARACTER_SET_NAME", "Charset"),
            ("DESCRIPTION", "Description"),
            (default, "Default collation"),
            ("MAXLEN", "Maxlen"),
        ]),
        conditions: Vec::new(),
        order: &["Charset"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Charset", filter)
}

/// SHOW COLLATION
pub fn show_collations(command: Command, filter: WildOrWhere) -> Result<(), Reported> {
    let is_general = command
        .thd
        .variables
        .default_collation_for_utf8mb4
        .get()
        .is_some_and(|c| c.m_coll_name == "utf8mb4_general_ci");
    let default = if is_general {
        "IF(CHARACTER_SET_NAME = 'utf8mb4', IF(COLLATION_NAME = 'utf8mb4_general_ci', 'Yes', ''), IS_DEFAULT)"
    } else {
        "IS_DEFAULT"
    };
    let query = ShowQuery {
        sql_command: Sqlcom::ShowCollations,
        from: (INFORMATION_SCHEMA, "COLLATIONS"),
        columns: columns(&[
            ("COLLATION_NAME", "Collation"),
            ("CHARACTER_SET_NAME", "Charset"),
            ("ID", "Id"),
            (default, "Default"),
            ("IS_COMPILED", "Compiled"),
            ("SORTLEN", "Sortlen"),
            ("PAD_ATTRIBUTE", "Pad_attribute"),
        ]),
        conditions: Vec::new(),
        order: &["Collation"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Collation", filter)
}

/// SHOW DATABASES
pub fn show_databases(command: Command, mut filter: WildOrWhere) -> Result<(), Reported> {
    let alias = with_pattern("Database".into(), filter.wild.as_ref());
    filter.wild = filter.wild.map(|wild| name_case(&wild)[..].into());
    let query = ShowQuery {
        sql_command: Sqlcom::ShowDatabases,
        from: (INFORMATION_SCHEMA, "SCHEMATA"),
        columns: vec![("SCHEMA_NAME", alias.clone())],
        conditions: Vec::new(),
        order: &[],
        extended: false,
        temporary: None,
    };
    // WHERE asks for the column by its plain name, which it has when there is no pattern.
    let order = [alias.as_str()];
    ShowQuery { order: &order, ..query }.run(command, &alias, filter)
}

const TABLE_STATUS: [(&str, &str); 17] = [
    ("ENGINE", "Engine"),
    ("VERSION", "Version"),
    ("ROW_FORMAT", "Row_format"),
    ("TABLE_ROWS", "Rows"),
    ("AVG_ROW_LENGTH", "Avg_row_length"),
    ("DATA_LENGTH", "Data_length"),
    ("MAX_DATA_LENGTH", "Max_data_length"),
    ("INDEX_LENGTH", "Index_length"),
    ("DATA_FREE", "Data_free"),
    ("AUTO_INCREMENT", "Auto_increment"),
    ("CREATE_TIME", "Create_time"),
    ("UPDATE_TIME", "Update_time"),
    ("CHECK_TIME", "Check_time"),
    ("TABLE_COLLATION", "Collation"),
    ("CHECKSUM", "Checksum"),
    ("CREATE_OPTIONS", "Create_options"),
    ("TABLE_COMMENT", "Comment"),
];

/// SHOW TABLES, SHOW TABLE STATUS: `status` is `None` for the latter.
pub fn show_tables(
    command: Command,
    how: Option<ShowCmdType>,
    db: Option<&LexString>,
    mut filter: WildOrWhere,
) -> Result<(), Reported> {
    let db = visible_database(command.thd, db)?;
    let alias = match how {
        None => "Name".to_owned(),
        Some(_) => with_pattern(format!("Tables_in_{db}"), filter.wild.as_ref()),
    };
    filter.wild = filter.wild.map(|wild| name_case(&wild)[..].into());
    let mut names = vec![("TABLE_NAME", alias.clone())];
    match how {
        None => names.extend(columns(&TABLE_STATUS)),
        Some(ShowCmdType::FullShow | ShowCmdType::ExtendedFullShow) => names.push(("TABLE_TYPE", "Table_type".into())),
        Some(_) => {}
    }
    let conditions = vec![format!("TABLE_SCHEMA = {}", literal(command.thd, db.as_bytes()))];
    let order = [alias.as_str()];
    let query = ShowQuery {
        sql_command: if how.is_none() {
            Sqlcom::ShowTableStatus
        } else {
            Sqlcom::ShowTables
        },
        from: (INFORMATION_SCHEMA, "TABLES"),
        columns: names,
        conditions,
        order: &order,
        extended: matches!(how, Some(ShowCmdType::ExtendedShow | ShowCmdType::ExtendedFullShow)),
        temporary: None,
    };
    query.run(command, &alias, filter)
}

/// The database and the name of the table, which must be there: `Sql_cmd_show_table_base::check_parameters`.
fn existing_table(thd: &mut Thd, ident: &TableIdent) -> Result<Vec<String>, Reported> {
    let name = crate::table::table_name(thd, ident)?;
    let table_name = name.table_name;
    let db = database(thd, Some(&LexString::from(name.db.as_str())))?;
    if DictionaryClient::acquire_abstract_table(thd, &db, &table_name)?.is_none() {
        return Err(match db == INFORMATION_SCHEMA {
            true => thd.my_error(ER_UNKNOWN_TABLE, &[(&table_name).into(), (&db).into()]),
            false => thd.my_error(ER_NO_SUCH_TABLE, &[(&db).into(), (&table_name).into()]),
        });
    }
    // A privilege on one of its columns will do.
    ::auth::check_table_access(thd, SELECT_ACL, db.as_bytes(), table_name.as_bytes(), true)?;
    Ok(vec![
        format!("TABLE_SCHEMA = {}", literal(thd, db.as_bytes())),
        format!("TABLE_NAME = {}", literal(thd, table_name.as_bytes())),
    ])
}

/// The temporary table of that name. Its columns and keys are in no dictionary.
fn temporary_table(thd: &mut Thd, ident: &TableIdent) -> Result<Option<TableName>, Reported> {
    let name = crate::table::table_name(thd, ident)?;
    Ok(find_temporary_table(thd, &name.db, &name.table_name).map(|_| name))
}

/// SHOW COLUMNS, DESCRIBE
pub fn show_columns(
    command: Command,
    how: ShowCmdType,
    ident: &TableIdent,
    filter: WildOrWhere,
) -> Result<(), Reported> {
    let temporary = temporary_table(command.thd, ident)?;
    let conditions = match temporary {
        Some(_) => Vec::new(),
        None => existing_table(command.thd, ident)?,
    };
    let is_full = matches!(how, ShowCmdType::FullShow | ShowCmdType::ExtendedFullShow);
    let mut names = columns(&[("COLUMN_NAME", "Field"), ("COLUMN_TYPE", "Type")]);
    if is_full {
        names.push(("COLLATION_NAME", "Collation".into()));
    }
    names.extend(columns(&[
        ("IS_NULLABLE", "Null"),
        ("COLUMN_KEY", "Key"),
        ("COLUMN_DEFAULT", "Default"),
        ("EXTRA", "Extra"),
    ]));
    if is_full {
        names.extend(columns(&[("PRIVILEGES", "Privileges"), ("COLUMN_COMMENT", "Comment")]));
    }
    let (from, order): (_, &[_]) = match temporary {
        Some(_) => ("TMP_TABLE_COLUMNS", &[]),
        None => {
            names.push(("ORDINAL_POSITION", ".Position".into()));
            ("COLUMNS", &[".Position"])
        }
    };
    let query = ShowQuery {
        sql_command: Sqlcom::ShowFields,
        from: (INFORMATION_SCHEMA, from),
        columns: names,
        conditions,
        temporary,
        order,
        extended: matches!(how, ShowCmdType::ExtendedShow | ShowCmdType::ExtendedFullShow),
    };
    query.run(command, "Field", filter)
}

/// SHOW INDEX
pub fn show_keys(command: Command, extended: bool, ident: &TableIdent, where_: Option<Expr>) -> Result<(), Reported> {
    let temporary = temporary_table(command.thd, ident)?;
    let conditions = match temporary {
        Some(_) => Vec::new(),
        None => existing_table(command.thd, ident)?,
    };
    let mut names = columns(&[
        ("TABLE_NAME", "Table"),
        ("NON_UNIQUE", "Non_unique"),
        ("INDEX_NAME", "Key_name"),
        ("SEQ_IN_INDEX", "Seq_in_index"),
        ("COLUMN_NAME", "Column_name"),
        ("COLLATION", "Collation"),
        ("CARDINALITY", "Cardinality"),
        ("SUB_PART", "Sub_part"),
        ("PACKED", "Packed"),
        ("NULLABLE", "Null"),
        ("INDEX_TYPE", "Index_type"),
        ("COMMENT", "Comment"),
        ("INDEX_COMMENT", "Index_comment"),
        ("IS_VISIBLE", "Visible"),
        ("EXPRESSION", "Expression"),
    ]);
    let (from, order): (_, &[_]) = match temporary {
        Some(_) => ("TMP_TABLE_KEYS", &[]),
        None => {
            names.extend(columns(&[
                ("INDEX_ORDINAL_POSITION", ".Index"),
                ("COLUMN_ORDINAL_POSITION", ".Column"),
            ]));
            ("SHOW_STATISTICS", &[".Index", ".Column"])
        }
    };
    let query = ShowQuery {
        sql_command: Sqlcom::ShowKeys,
        from: (INFORMATION_SCHEMA, from),
        columns: names,
        conditions,
        temporary,
        order,
        extended,
    };
    query.run(command, "Key_name", WildOrWhere { wild: None, where_ })
}

const CREATION_CONTEXT: [(&str, &str); 3] = [
    ("CHARACTER_SET_CLIENT", "character_set_client"),
    ("COLLATION_CONNECTION", "collation_connection"),
    ("DATABASE_COLLATION", "Database Collation"),
];

/// SHOW TRIGGERS
pub fn show_triggers(command: Command, db: Option<&LexString>, filter: WildOrWhere) -> Result<(), Reported> {
    let db = visible_database(command.thd, db)?;
    let mut names = columns(&[
        ("TRIGGER_NAME", "Trigger"),
        ("EVENT_MANIPULATION", "Event"),
        ("EVENT_OBJECT_TABLE", "Table"),
        ("ACTION_STATEMENT", "Statement"),
        ("ACTION_TIMING", "Timing"),
        ("CREATED", "Created"),
        ("SQL_MODE", "sql_mode"),
        ("DEFINER", "Definer"),
    ]);
    names.extend(columns(&CREATION_CONTEXT));
    names.push(("ACTION_ORDER", ".Order".into()));
    let query = ShowQuery {
        sql_command: Sqlcom::ShowTriggers,
        from: (INFORMATION_SCHEMA, "TRIGGERS"),
        columns: names,
        conditions: vec![format!("EVENT_OBJECT_SCHEMA = {}", literal(command.thd, db.as_bytes()))],
        order: &["Table", "Event", "Timing", ".Order"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Table", filter)
}

/// SHOW PROCEDURE STATUS and its like; `routine_type` as `information_schema.ROUTINES` has it.
pub fn show_routines(
    command: Command,
    sql_command: Sqlcom,
    routine_type: &str,
    filter: WildOrWhere,
) -> Result<(), Reported> {
    let mut names = columns(&[
        ("ROUTINE_SCHEMA", "Db"),
        ("ROUTINE_NAME", "Name"),
        ("ROUTINE_TYPE", "Type"),
        ("EXTERNAL_LANGUAGE", "Language"),
        ("DEFINER", "Definer"),
        ("LAST_ALTERED", "Modified"),
        ("CREATED", "Created"),
        ("SECURITY_TYPE", "Security_type"),
        ("ROUTINE_COMMENT", "Comment"),
    ]);
    names.extend(columns(&CREATION_CONTEXT));
    let query = ShowQuery {
        sql_command,
        from: (INFORMATION_SCHEMA, "ROUTINES"),
        columns: names,
        conditions: vec![format!("ROUTINE_TYPE = '{routine_type}'")],
        order: &["Db", "Name"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Name", filter)
}

/// SHOW LIBRARY STATUS
pub fn show_libraries(command: Command, filter: WildOrWhere) -> Result<(), Reported> {
    let query = ShowQuery {
        sql_command: Sqlcom::ShowStatusLibrary,
        from: (INFORMATION_SCHEMA, "LIBRARIES"),
        columns: columns(&[
            ("LIBRARY_SCHEMA", "Db"),
            ("LIBRARY_NAME", "Name"),
            ("LANGUAGE", "Language"),
            ("CREATOR", "Creator"),
            ("LAST_ALTERED", "Modified"),
            ("CREATED", "Created"),
            ("LIBRARY_COMMENT", "Comment"),
        ]),
        conditions: Vec::new(),
        order: &["Db", "Name"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Name", filter)
}

/// SHOW EVENTS
pub fn show_events(command: Command, db: Option<&LexString>, filter: WildOrWhere) -> Result<(), Reported> {
    let db = visible_database(command.thd, db)?;
    crate::auth::precheck::show_events(command.thd, &db)?;
    let mut names = columns(&[
        ("EVENT_SCHEMA", "Db"),
        ("EVENT_NAME", "Name"),
        ("DEFINER", "Definer"),
        ("TIME_ZONE", "Time zone"),
        ("EVENT_TYPE", "Type"),
        ("EXECUTE_AT", "Execute at"),
        ("INTERVAL_VALUE", "Interval value"),
        ("INTERVAL_FIELD", "Interval field"),
        ("STARTS", "Starts"),
        ("ENDS", "Ends"),
        ("STATUS", "Status"),
        ("ORIGINATOR", "Originator"),
    ]);
    names.extend(columns(&CREATION_CONTEXT));
    let query = ShowQuery {
        sql_command: Sqlcom::ShowEvents,
        from: (INFORMATION_SCHEMA, "EVENTS"),
        columns: names,
        conditions: vec![format!("EVENT_SCHEMA = {}", literal(command.thd, db.as_bytes()))],
        order: &["Db", "Name"],
        extended: false,
        temporary: None,
    };
    query.run(command, "Name", filter)
}

/// SHOW VARIABLES, SHOW STATUS
pub fn show_variables(command: Command, is_status: bool, scope: VarType, filter: WildOrWhere) -> Result<(), Reported> {
    let table = match (is_status, scope == VarType::Global) {
        (true, true) => "global_status",
        (true, false) => "session_status",
        (false, true) => "global_variables",
        (false, false) => "session_variables",
    };
    let query = ShowQuery {
        sql_command: if is_status {
            Sqlcom::ShowStatus
        } else {
            Sqlcom::ShowVariables
        },
        from: ("performance_schema", table),
        columns: columns(&[("VARIABLE_NAME", "Variable_name"), ("VARIABLE_VALUE", "Value")]),
        conditions: Vec::new(),
        order: &[],
        extended: false,
        temporary: None,
    };
    query.run(command, "Variable_name", filter)
}

/// SHOW ENGINES, SHOW PLUGINS, SHOW PROCESSLIST, SHOW OPEN TABLES: tables that the server fills.
pub fn show_state(
    command: Command,
    sql_command: Sqlcom,
    table: &str,
    names: &[(&str, &str)],
    conditions: Vec<String>,
    filter: WildOrWhere,
) -> Result<(), Reported> {
    // Of these statements only SHOW OPEN TABLES has LIKE.
    let like = "Table";
    let query = ShowQuery {
        sql_command,
        from: (INFORMATION_SCHEMA, table),
        columns: columns(names),
        conditions,
        order: &[],
        extended: false,
        temporary: None,
    };
    query.run(command, like, filter)
}

/// SHOW COUNT(*) WARNINGS, SHOW COUNT(*) ERRORS
pub fn show_count(command: Command, what: &str) -> Result<(), Reported> {
    let text = format!("SELECT @@session.{}_count", &what[..what.len() - 1]).into_bytes();
    let Command { thd, protocol, .. } = command;
    // `DA_KEEP_DIAGNOSTICS`: the conditions are still there, and the variables tell of them.
    let da = thd.da();
    da.saved_counts = da.counts;
    let options = query::parser_options(thd)?;
    let (parsed, _) = query::parse_sql(thd, &text, &options)?;
    let Statement::Select(select) = parsed.statement else {
        unreachable!("it is a query")
    };
    let command = Command {
        thd,
        protocol,
        text: text.into(),
        param_list: Vec::new(),
        params: Vec::new(),
        only_prepare: None,
    };
    sql_select::execute(command, Sqlcom::Select, Box::new(|r| sql_select::make_cmd(r, *select)))
}

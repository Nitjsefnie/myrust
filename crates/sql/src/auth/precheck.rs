// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authorization.cc (check_table_access, create_table_precheck and the like), the precheck() of the
// statements (sql/sql_select.cc, sql_insert.cc, sql_update.cc, sql_delete.cc, sql_load.cc), sql/sql_parse.cc (mysql_execute_command),
// sql/table.cc (prepare_security).

//! What a statement may do with its tables, asked before it opens them. The columns are checked where their names are resolved.

use crate::sql_base::find_temporary_table;
use crate::table::{TableName, table_name};
use ::auth::*;
use errors::*;
use handler::ThrLockType;
use item::{ItemKind, TableId};
use parser::TableType;
use parser::{
    AlterInstance, AlterTableActions, CloneStatement, IntoDestinationKind, PtShow, PtTableConstraintDef, Statement,
    TableIdent,
};
use parser::{
    CreateTableDefinition, PtAlterTableStandaloneAction as Action, PtAlterTableStmt, PtCreateTableOption,
    PtCreateTableStmt, PtDdlTableOption, PtPartDefinition, PtPartitionOption, PtTableElement,
};
use parser::{
    REFRESH_FOR_EXPORT, REFRESH_GRANT, REFRESH_OPTIMIZER_COSTS, REFRESH_READ_LOCK, REFRESH_STATUS, REFRESH_TABLES,
    REFRESH_USER_RESOURCES,
};
use query::{Resolver, view_error_handler};
use session::auth_acls::*;
use session::security_ctx::SecurityContext;
use session::{Reported, Sqlcom, Thd};
use std::sync::Arc;

/// Runs a check as the account that a view runs as.
fn with_ctx<T>(thd: &mut Thd, ctx: &Option<Arc<SecurityContext>>, f: impl FnOnce(&mut Thd) -> T) -> T {
    let Some(ctx) = ctx else { return f(thd) };
    let own = std::mem::replace(&mut thd.security_ctx, SecurityContext::clone(ctx));
    let result = f(thd);
    thd.security_ctx = own;
    result
}

/// What the statement wants of a table that it names.
fn want_of(r: &Resolver, t: TableId) -> u64 {
    let is_written = r.lex[t].lock_type >= ThrLockType::WriteAllowWrite;
    match r.lex.sql_command {
        Sqlcom::LockTables => LOCK_TABLES_ACL | SELECT_ACL,
        _ if !is_written => SELECT_ACL,
        Sqlcom::Insert | Sqlcom::InsertSelect | Sqlcom::Replace | Sqlcom::ReplaceSelect | Sqlcom::Load => {
            r.lex.insert_privilege
        }
        Sqlcom::Update => UPDATE_ACL,
        Sqlcom::Delete => DELETE_ACL,
        _ => SELECT_ACL,
    }
}

/// `table_requires_process_priv`, and what `i_s.cc` shows only to who may see the whole server
fn requires_process(table: &[u8]) -> bool {
    let prefix = table.get(..7).unwrap_or_default();
    table.eq_ignore_ascii_case(b"FILES")
        || prefix.eq_ignore_ascii_case(b"INNODB_") && !table.eq_ignore_ascii_case(b"INNODB_FT_DEFAULT_STOPWORD")
}

/// `check_table_access` for tables of the statement: first the databases of all, then the tables.
fn check_tables(r: &mut Resolver, tables: &[(TableId, u64)]) -> Result<(), Reported> {
    for &(t, want) in tables {
        let db = r.lex[t].db.clone();
        let privilege = check_access(r.thd, want, CheckDb::Name(&db), false)?;
        if db.eq_ignore_ascii_case(b"information_schema") && requires_process(&r.lex[t].table_name) {
            check_global_access(r.thd, PROCESS_ACL)?;
        }
        r.lex[t].grant.privilege |= privilege;
    }
    for &(t, want) in tables {
        let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        if find_temporary_table(r.thd, &text(&db), &text(&name)).is_some() {
            r.lex[t].grant.privilege |= TMP_TABLE_ACLS;
            continue;
        }
        let mut grant = r.lex[t].grant;
        check_grant(r.thd, want, (&db, &name), false, &mut grant)?;
        r.lex[t].grant = grant;
    }
    Ok(())
}

/// `check_locking_clause_access`: who locks rows could change them, too.
fn check_locking_clause_access(r: &mut Resolver, tables: &[TableId]) -> Result<(), Reported> {
    for &t in tables {
        if r.lex[t].lock_type < ThrLockType::WriteAllowWrite {
            continue;
        }
        let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
        let may = |want| may_access_table(r.thd, want, &db, &name, false).is_some();
        if ![UPDATE_ACL, DELETE_ACL, LOCK_TABLES_ACL].into_iter().any(may) {
            let ctx = &r.thd.security_ctx;
            let (user, host) = (ctx.priv_user.clone(), ctx.host_or_ip().to_vec());
            let text = "SELECT with locking clause";
            let args = [text.into(), (&user).into(), (&host).into(), (&name[..]).into()];
            return Err(r.thd.my_error(ER_TABLEACCESS_DENIED_ERROR, &args));
        }
    }
    Ok(())
}

/// `Sql_cmd_dml::precheck` of each statement, and what others ask of the tables in their expressions.
pub fn check_statement(r: &mut Resolver) -> Result<(), Reported> {
    if r.lex.sql_command == Sqlcom::CreateView {
        // It has asked already.
        return Ok(());
    }
    if r.thd.security_ctx.skip_grants || r.lex.parsing_system_view || r.thd.is_bootstrap_system_thread() {
        for t in &mut r.lex.table_refs {
            t.grant.privilege = ALL_ACCESS;
        }
        return Ok(());
    }
    let writes_file = r
        .lex
        .result
        .as_ref()
        .is_some_and(|into| !matches!(into.kind, IntoDestinationKind::SelectVarList(_)));
    if writes_file {
        check_global_access(r.thd, FILE_ACL)?;
    }
    check_file(r.thd, r.lex.sql_command == Sqlcom::Load && !r.lex.is_local_load)?;
    for t in &mut r.lex.table_refs {
        if t.is_internal() {
            t.grant.privilege = SELECT_ACL;
        }
    }
    let tables = r.lex.query_tables.iter().copied();
    let named: Vec<TableId> = tables.filter(|&t| !r.lex[t].is_internal()).collect();
    match r.lex.sql_command {
        Sqlcom::UpdateMulti => {
            for &t in &named {
                let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
                match may_access_table(r.thd, UPDATE_ACL, &db, &name, false) {
                    Some(grant) => r.lex[t].grant = grant,
                    None => check_tables(r, &[(t, SELECT_ACL)])?,
                }
            }
            Ok(())
        }
        Sqlcom::DeleteMulti => {
            let all: Vec<_> = named.iter().map(|&t| (t, SELECT_ACL)).collect();
            check_tables(r, &all)?;
            let is_target = |t: &TableId| r.lex[*t].lock_type >= ThrLockType::WriteAllowWrite;
            let targets: Vec<_> = named
                .iter()
                .filter(|t| is_target(t))
                .map(|&t| (t, DELETE_ACL))
                .collect();
            check_tables(r, &targets)
        }
        command => {
            let wanted: Vec<_> = named.iter().map(|&t| (t, want_of(r, t))).collect();
            if command == Sqlcom::Select || wanted.is_empty() {
                check_tables(r, &wanted)?;
                return check_locking_clause_access(r, &named);
            }
            // `check_one_table_access`
            check_tables(r, &wanted[..1])?;
            check_tables(r, &wanted[1..])
        }
    }
}

/// `prepare_security`, `check_view_privileges`: the tables of a view, once its query is taken apart. They are read and written as its definer, or as
/// who uses it. What is missing is told as an error of the view.
pub fn check_view(r: &mut Resolver, view: TableId) -> Result<(), Reported> {
    let is_below = |r: &Resolver, t: TableId| r.lex[t].referencing_view == Some(view);
    let all = (0..r.lex.table_refs.len() as u32).map(TableId);
    let below: Vec<TableId> = all.filter(|&t| is_below(r, t)).collect();
    let v = r.lex[view].view.clone().expect("a view");
    if r.thd.security_ctx.skip_grants || v.is_system_view {
        for t in below {
            r.lex[t].grant.privilege = ALL_ACCESS;
        }
        return Ok(());
    }
    let db = r.thd.db().cloned();
    let ctx = match v.suid {
        false => r.lex[view].security_ctx.clone(),
        true => match acl_getroot(&v.definer_user, &v.definer_host, db.as_deref()) {
            Some(ctx) => Some(Arc::new(ctx)),
            None if matches!(r.lex.sql_command, Sqlcom::ShowCreate | Sqlcom::ShowFields) => None,
            None if r.thd.security_ctx.check_access(SUPER_ACL) => {
                let args = [(&v.definer_user[..]).into(), (&v.definer_host[..]).into()];
                return Err(r.thd.my_error(ER_NO_SUCH_USER, &args));
            }
            None => return Err(access_denied_error(r.thd)),
        },
    };
    if r.lex.is_explain && !r.lex[view].db.eq_ignore_ascii_case(b"information_schema") {
        // EXPLAIN shows how the view is made and how many rows there are: as who runs it, not as the definer.
        let shown = below.iter().filter(|&&t| !r.lex[t].is_internal());
        let may = |t: TableId, want| may_access_table(r.thd, want, &r.lex[t].db, &r.lex[t].table_name, false).is_some();
        if !may(view, SHOW_VIEW_ACL) || !shown.copied().all(|t| may(t, SELECT_ACL)) {
            return Err(r.thd.my_error(ER_VIEW_NO_EXPLAIN, &[]));
        }
    }
    let describes = matches!(r.lex.sql_command, Sqlcom::ShowCreate | Sqlcom::ShowFields);
    for t in below {
        let want = want_of(r, t);
        r.lex[t].security_ctx = ctx.clone();
        if r.lex[t].is_internal() {
            r.lex[t].grant.privilege = SELECT_ACL;
            continue;
        }
        let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
        r.lex[t].grant = with_ctx(r.thd, &ctx, |thd| {
            fill_effective_table_privileges(&thd.security_ctx, &db, &name)
        });
        if describes || !r.lex.query_tables.contains(&t) {
            continue;
        }
        if r.lex.sql_command == Sqlcom::LockTables {
            check_lock_below(r, (view, t), &ctx)?;
            continue;
        }
        let handler = view_error_handler(r.thd, r.lex, view);
        r.thd.push_internal_handler(handler);
        let checked = with_ctx(r.thd, &ctx, |thd| check_table_access(thd, want, &db, &name, false));
        r.thd.pop_internal_handler();
        checked?;
    }
    Ok(())
}

/// `check_lock_view_underlying_table_access`: mysqldump locks a view only to show it, so that it is enough if who asks may lock the table.
fn check_lock_below(
    r: &mut Resolver,
    (view, t): (TableId, TableId),
    ctx: &Option<Arc<SecurityContext>>,
) -> Result<(), Reported> {
    let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
    let want = match is_lock_granted_by_acl(&db, &name) {
        true => LOCK_TABLES_ACL | SELECT_ACL,
        false => SELECT_ACL,
    };
    let may = |thd: &mut Thd| may_access_table(thd, want, &db, &name, false).is_some();
    if with_ctx(r.thd, ctx, may) || may(r.thd) {
        return Ok(());
    }
    let view = r.lex[t].belong_to_view.unwrap_or(view);
    let (db, name) = (r.lex[view].db.clone(), r.lex[view].table_name.clone());
    Err(r.thd.my_error(ER_VIEW_INVALID, &[(&db[..]).into(), (&name[..]).into()]))
}

/// A privilege on a table that is no temporary one.
pub fn check_table(thd: &mut Thd, want: u64, table: &TableIdent, any: bool) -> Result<(), Reported> {
    let name = table_name(thd, table)?;
    if find_temporary_table(thd, &name.db, &name.table_name).is_some() {
        return Ok(());
    }
    check_table_access(thd, want, name.db.as_bytes(), name.table_name.as_bytes(), any).map(|_| ())
}

/// `check_fk_parent_table_access`: one of the privileges for the parent of each foreign key
fn check_parents<'a>(
    thd: &mut Thd,
    child: &TableIdent,
    elements: impl Iterator<Item = &'a PtTableElement>,
) -> Result<(), Reported> {
    for element in elements {
        let key = match element {
            PtTableElement::Column(c) => c.opt_column_constraint.as_deref(),
            PtTableElement::Constraint(c) => match &**c {
                PtTableConstraintDef::ForeignKey(key) => Some(key),
                _ => None,
            },
        };
        let Some(key) = key else { continue };
        let mut parent = key.references.referenced_table.clone();
        if parent.db.is_none() {
            parent.db = child.db.clone();
        }
        let name = table_name(thd, &parent)?;
        check_parent(thd, &name)?;
    }
    Ok(())
}

/// The same for one parent; ALTER TABLE asks only once it has its own table.
pub fn check_parent(thd: &mut Thd, parent: &TableName) -> Result<(), Reported> {
    let (db, table) = (parent.db.as_bytes(), parent.table_name.as_bytes());
    // ER_TABLEACCESS_DENIED_ERROR or that of the database, which comes first.
    check_access(thd, FK_ACLS, CheckDb::Name(db), false)?;
    if thd.security_ctx.skip_grants || check_some_access(thd, FK_ACLS, db, table) {
        return Ok(());
    }
    let full = [db, b".", table].concat();
    Err(table_access_denied(thd, REFERENCES_ACL, &full))
}

/// `has_external_data_or_index_dir`, of partitions that are named
fn has_external_dir(partitions: &[PtPartDefinition]) -> bool {
    let is_dir = |o: &PtPartitionOption| {
        matches!(
            o,
            PtPartitionOption::DataDirectory(_) | PtPartitionOption::IndexDirectory(_)
        )
    };
    partitions.iter().any(|p| {
        let below = p.opt_sub_partitions.iter().flatten();
        p.opt_part_options.iter().any(is_dir) || below.flat_map(|s| &s.options).any(is_dir)
    })
}

/// Who says where files lie has the privilege for files.
fn check_file(thd: &mut Thd, is_needed: bool) -> Result<(), Reported> {
    match is_needed {
        true => check_access(thd, FILE_ACL, CheckDb::Any, false).map(|_| ()),
        false => Ok(()),
    }
}

const FK_ACLS: u64 = REFERENCES_ACL;

/// `create_view_precheck`
pub fn create_view(r: &mut Resolver, view: &TableName, replaces: bool) -> Result<(), Reported> {
    if r.thd.security_ctx.skip_grants || r.thd.is_bootstrap_system_thread() {
        return Ok(());
    }
    let (db, name) = (view.db.as_bytes(), view.table_name.as_bytes());
    check_table_access(r.thd, CREATE_VIEW_ACL, db, name, false)?;
    if replaces {
        check_table_access(r.thd, DROP_ACL, db, name, false)?;
    }
    for t in r.lex.query_tables.clone() {
        if r.lex[t].is_internal() {
            r.lex[t].grant.privilege = SELECT_ACL;
            continue;
        }
        let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
        if !check_some_access(r.thd, VIEW_ANY_ACL, &db, &name) {
            let ctx = &r.thd.security_ctx;
            let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
            let args = ["ANY".into(), (&user).into(), (&host).into(), (&name[..]).into()];
            return Err(r.thd.my_error(ER_TABLEACCESS_DENIED_ERROR, &args));
        }
        r.lex[t].grant = fill_effective_table_privileges(&r.thd.security_ctx, &db, &name);
    }
    for block in r.lex.query_blocks.iter().map(|b| b.fields.clone()).collect::<Vec<_>>() {
        for item in block {
            if !r.items[item].base.hidden && matches!(r.items[item].kind, ItemKind::Field(_)) {
                r.lex.any_privileges.push((item, 0));
            }
        }
    }
    Ok(())
}

/// Nobody gets a privilege on a column by making a view on it.
pub fn check_view_columns(r: &mut Resolver, view: &TableName) -> Result<(), Reported> {
    if r.thd.security_ctx.skip_grants || r.thd.is_bootstrap_system_thread() {
        return Ok(());
    }
    let (db, name) = (view.db.as_bytes(), view.table_name.as_bytes());
    let grant = fill_effective_table_privileges(&r.thd.security_ctx, db, name);
    let (mut all, mut wrong) = (VIEW_ANY_ACL, None);
    for (item, rights) in r.lex.any_privileges.clone() {
        let column = r.items[item].base.item_name.name.clone().unwrap_or_default();
        let on_view = get_column_grant(&r.thd.security_ctx, grant, db, name, &column) & VIEW_ANY_ACL;
        all &= rights;
        if on_view & !rights != 0 {
            wrong = Some(column);
        }
    }
    match wrong {
        Some(column) if all == 0 => Err(column_access_denied(r.thd, "create view", name, &column)),
        _ => Ok(()),
    }
}

/// `Sql_cmd_show_create_table::execute_inner`: any privilege on the whole table, or SELECT on a view
pub fn show_create(thd: &mut Thd, ident: &TableIdent, only_view: bool) -> Result<(), Reported> {
    let name = table_name(thd, ident)?;
    let (db, table) = (name.db.as_bytes(), name.table_name.as_bytes());
    let is_temporary = !only_view && find_temporary_table(thd, &name.db, &name.table_name).is_some();
    if thd.security_ctx.skip_grants || is_temporary {
        return Ok(());
    }
    let may = match only_view {
        // Its own error comes first.
        true => check_table_access(thd, SELECT_ACL, db, table, false).is_ok(),
        false => {
            let all = fill_effective_table_privileges(&thd.security_ctx, db, table);
            check_some_access(thd, TABLE_OP_ACLS, db, table) && all.privilege & TABLE_OP_ACLS != 0
                || db.eq_ignore_ascii_case(b"information_schema")
                || db.eq_ignore_ascii_case(b"performance_schema") && check_some_access(thd, TABLE_OP_ACLS, db, table)
        }
    };
    if may {
        return Ok(());
    }
    let ctx = &thd.security_ctx;
    let (user, host) = (ctx.priv_user.clone(), ctx.host_or_ip().to_vec());
    let args = ["SHOW".into(), (&user).into(), (&host).into(), table.into()];
    Err(thd.my_error(ER_TABLEACCESS_DENIED_ERROR, &args))
}

/// `parse_view_definition`, of the view that SHOW CREATE names
pub fn show_create_view(thd: &mut Thd, view: &TableName) -> Result<(), Reported> {
    if view.db.eq_ignore_ascii_case("information_schema") {
        return Ok(());
    }
    let (db, name) = (view.db.as_bytes(), view.table_name.as_bytes());
    check_table_access(thd, SHOW_VIEW_ACL, db, name, false).map(|_| ())
}

/// `is_reload_request_denied`
pub fn check_reload(thd: &mut Thd, op_type: u32) -> Result<(), Reported> {
    if thd.security_ctx.check_access(RELOAD_ACL) {
        return Ok(());
    }
    let dynamic = [
        (REFRESH_GRANT, "FLUSH_PRIVILEGES"),
        (REFRESH_OPTIMIZER_COSTS, "FLUSH_OPTIMIZER_COSTS"),
        (REFRESH_STATUS, "FLUSH_STATUS"),
        (REFRESH_USER_RESOURCES, "FLUSH_USER_RESOURCES"),
        (REFRESH_TABLES | REFRESH_FOR_EXPORT | REFRESH_READ_LOCK, "FLUSH_TABLES"),
    ];
    let mut rest = op_type;
    for (bits, privilege) in dynamic {
        rest &= !bits;
        if op_type & bits != 0 && !thd.security_ctx.has_global_grant(privilege) {
            let text = format!("RELOAD or {privilege}");
            return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[(&text).into()]));
        }
    }
    if rest == 0 {
        Ok(())
    } else {
        check_global_access(thd, RELOAD_ACL)
    }
}

/// `create_table_precheck`; the tables of the query are checked when they are opened.
fn create_table(thd: &mut Thd, create: &PtCreateTableStmt) -> Result<(), Reported> {
    if let CreateTableDefinition::Elements(e) = &create.definition {
        let is_dir = |o: &PtCreateTableOption| {
            matches!(
                o,
                PtCreateTableOption::DataDirectory(_) | PtCreateTableOption::IndexDirectory(_)
            )
        };
        check_file(thd, e.opt_create_table_options.iter().any(is_dir))?;
    }
    let name = table_name(thd, &create.table_name)?;
    let (db, table) = (name.db.as_bytes(), name.table_name.as_bytes());
    let has_query =
        matches!(&create.definition, CreateTableDefinition::Elements(e) if e.opt_query_expression.is_some());
    let want = match create.table_type {
        TableType::Temporary => CREATE_TMP_ACL,
        _ if has_query => CREATE_ACL | INSERT_ACL,
        _ => CREATE_ACL,
    };
    let privilege = check_access(thd, want, CheckDb::Name(db), false)?;
    if want != CREATE_TMP_ACL {
        check_grant(thd, want, (db, table), false, &mut GrantInfo { privilege })?;
    }
    match &create.definition {
        CreateTableDefinition::Like(source) => check_table(thd, SELECT_ACL, source, false),
        CreateTableDefinition::Elements(e) => {
            let elements = e.opt_table_element_list.iter().flatten();
            check_parents(thd, &create.table_name, elements)?;
            let partitions = e.opt_partitioning.as_ref().and_then(|p| p.part_defs.as_deref());
            check_file(thd, has_external_dir(partitions.unwrap_or_default()))
        }
    }
}

/// What `Sql_cmd_alter_table_exchange_partition`, `_truncate_partition` and ALTER TABLE ask for a change of partitions. ANALYZE PARTITION and
/// the like ask as the statements without partitions do.
fn alter_partitions(thd: &mut Thd, table: &TableIdent, action: &Action) -> Result<(), Reported> {
    let want = match action {
        Action::ExchangePartition { table_name, .. } => {
            let want = ALTER_ACL | DROP_ACL | INSERT_ACL | CREATE_ACL;
            check_table(thd, want, table, false)?;
            return check_table(thd, want, table_name, false);
        }
        Action::TruncatePartition { .. } => DROP_ACL,
        Action::DropPartition { .. } => ALTER_ACL | DROP_ACL,
        Action::AddPartitionDefList { def_list, .. } | Action::ReorganizePartitionInto { into: def_list, .. } => {
            check_file(thd, has_external_dir(def_list))?;
            ALTER_ACL
        }
        _ => ALTER_ACL,
    };
    check_table(thd, want, table, false)
}

/// `Sql_cmd_alter_table::execute`
fn alter_table(thd: &mut Thd, alter: &PtAlterTableStmt) -> Result<(), Reported> {
    let list = match &alter.actions {
        AlterTableActions::List(list) => list,
        AlterTableActions::Standalone(action) => return alter_partitions(thd, &alter.table_name, action),
    };
    let partitions = list.iter().find_map(|option| match option {
        PtDdlTableOption::PartitionBy(p) => p.part_defs.as_deref(),
        _ => None,
    });
    check_file(thd, has_external_dir(partitions.unwrap_or_default()))?;
    let new_name = list.iter().find_map(|option| match option {
        PtDdlTableOption::Rename(name) => Some(name),
        _ => None,
    });
    let want = ALTER_ACL | if new_name.is_some() { DROP_ACL } else { 0 };
    check_table(thd, want, &alter.table_name, false)?;
    let Some(new_name) = new_name else { return Ok(()) };
    let mut new_name = new_name.clone();
    if new_name.db.is_none() {
        new_name.db = alter.table_name.db.clone();
    }
    check_table(thd, INSERT_ACL | CREATE_ACL, &new_name, false)
}

/// What a statement asks for that is not ported yet, so that its error is that of MySQL for who may not run it.
pub fn check_unported(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    let in_mysql = |thd: &mut Thd, want| check_access(thd, want, CheckDb::Name(b"mysql"), true).map(|_| ());
    let system_table =
        |thd: &mut Thd, want, name: &[u8]| check_table_access(thd, want, b"mysql", name, false).map(|_| ());
    match statement {
        Statement::ChangeReplicationSource { .. }
        | Statement::ChangeReplicationFilter { .. }
        | Statement::StartReplica(_)
        | Statement::StopReplica { .. } => check_any_global(thd, SUPER_ACL, &["REPLICATION_SLAVE_ADMIN"]),
        Statement::StartGroupReplication { .. } | Statement::StopGroupReplication => {
            check_any_global(thd, SUPER_ACL, &["GROUP_REPLICATION_ADMIN"])
        }
        Statement::BinlogBase64Event { .. } => {
            let ctx = &thd.security_ctx;
            let may = ["BINLOG_ADMIN", "REPLICATION_APPLIER"]
                .iter()
                .any(|p| ctx.has_global_grant(p));
            if may || ctx.check_access(SUPER_ACL) {
                return Ok(());
            }
            let text = "SUPER, BINLOG_ADMIN or REPLICATION_APPLIER";
            Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[text.into()]))
        }
        Statement::Tablespace(_) => check_global_access(thd, CREATE_TABLESPACE_ACL),
        Statement::CreateServer(_) | Statement::AlterServer(_) | Statement::DropServer { .. } => {
            check_global_access(thd, SUPER_ACL)
        }
        Statement::CreateSrs(_) | Statement::DropSrs { .. } => {
            let ctx = &thd.security_ctx;
            if ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CREATE_SPATIAL_REFERENCE_SYSTEM") {
                return Ok(());
            }
            let what = match statement {
                Statement::DropSrs { .. } => "DROP SPATIAL REFERENCE SYSTEM",
                _ => "CREATE SPATIAL REFERENCE SYSTEM",
            };
            Err(thd.my_error(ER_CMD_NEED_SUPER_OR_CREATE_SPATIAL_REFERENCE_SYSTEM, &[what.into()]))
        }
        Statement::CreateResourceGroup { .. }
        | Statement::AlterResourceGroup { .. }
        | Statement::DropResourceGroup { .. } => check_any_global(thd, 0, &["RESOURCE_GROUP_ADMIN"]),
        Statement::SetResourceGroup { .. } => {
            let ctx = &thd.security_ctx;
            let may = ["RESOURCE_GROUP_ADMIN", "RESOURCE_GROUP_USER"]
                .iter()
                .any(|p| ctx.has_global_grant(p));
            if may {
                return Ok(());
            }
            let text = "RESOURCE_GROUP_ADMIN OR RESOURCE_GROUP_USER";
            Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[text.into()]))
        }
        Statement::AlterInstance(action) => match action {
            AlterInstance::RotateInnodbMasterKey => check_any_global(thd, SUPER_ACL, &["ENCRYPTION_KEY_ADMIN"]),
            AlterInstance::RotateBinlogMasterKey => check_any_global(thd, SUPER_ACL, &["BINLOG_ENCRYPTION_ADMIN"]),
            AlterInstance::ReloadTls { .. } => check_any_global(thd, 0, &["CONNECTION_ADMIN"]),
            AlterInstance::EnableInnodbRedo | AlterInstance::DisableInnodbRedo => {
                check_any_global(thd, 0, &["INNODB_REDO_LOG_ENABLE"])
            }
            AlterInstance::ReloadKeyring => check_any_global(thd, 0, &["ENCRYPTION_KEY_ADMIN"]),
        },
        Statement::InstallPlugin { .. } => system_table(thd, INSERT_ACL, b"plugin"),
        Statement::UninstallPlugin { .. } => system_table(thd, DELETE_ACL, b"plugin"),
        Statement::InstallComponent { .. } => system_table(thd, INSERT_ACL, b"component"),
        Statement::UninstallComponent { .. } => system_table(thd, DELETE_ACL, b"component"),
        Statement::CreateUdf(_) => in_mysql(thd, INSERT_ACL),
        Statement::ImportTable { .. } => check_access(thd, FILE_ACL, CheckDb::None, true).map(|_| ()),
        Statement::Clone(clone) => {
            let privilege = match clone {
                CloneStatement::Local { .. } => "BACKUP_ADMIN",
                _ => "CLONE_ADMIN",
            };
            check_any_global(thd, 0, &[privilege])
        }
        Statement::RestartServer => check_global_access(thd, SHUTDOWN_ACL),
        _ => Ok(()),
    }
}

/// `check_privileges` of the SHOW statements that read no table. Those that do ask for SELECT on it when it is opened.
pub fn check_show(thd: &mut Thd, show: &PtShow) -> Result<(), Reported> {
    match show {
        PtShow::BinlogEvents { .. } | PtShow::RelaylogEvents { .. } | PtShow::Replicas => {
            check_global_access(thd, REPL_SLAVE_ACL)
        }
        PtShow::EngineMutex { .. } | PtShow::EngineStatus { .. } => check_global_access(thd, PROCESS_ACL),
        PtShow::EngineLogs { .. } => check_access(thd, FILE_ACL, CheckDb::Any, false).map(|_| ()),
        PtShow::Processlist { .. } if thd.security_ctx.priv_user.is_empty() => check_global_access(thd, PROCESS_ACL),
        _ => Ok(()),
    }
}

/// `Sql_cmd_show_events::check_privileges`; the two schemas have no events, and nobody the privilege in them.
pub fn show_events(thd: &mut Thd, db: &str) -> Result<(), Reported> {
    if db.eq_ignore_ascii_case("information_schema") || db.eq_ignore_ascii_case("performance_schema") {
        return Ok(());
    }
    check_access(thd, EVENT_ACL, CheckDb::Name(db.as_bytes()), false).map(|_| ())
}

/// `mysqld_show_create_db`: who may do nothing in a database does not see it either.
pub fn show_create_database(thd: &mut Thd, db: &str) -> Result<(), Reported> {
    let (ctx, name) = (&thd.security_ctx, db.as_bytes());
    let in_db = acl_read().map_or(0, |acl| acl.db_access(ctx, name, false)) | ctx.master_access_on(name);
    if ctx.skip_grants || in_db & DB_OP_ACLS != 0 || check_grant_db(ctx, name) {
        return Ok(());
    }
    let (user, host) = (ctx.priv_user.clone(), ctx.host_or_ip().to_vec());
    Err(thd.my_error(ER_DBACCESS_DENIED_ERROR, &[(&user).into(), (&host).into(), db.into()]))
}

/// `Sql_cmd_show_schema_base::check_privileges`
pub fn show_schema(thd: &mut Thd, db: &str) -> Result<(), Reported> {
    let found = check_access(thd, SELECT_ACL, CheckDb::Name(db.as_bytes()), false)?;
    let ctx = &thd.security_ctx;
    if found & DB_OP_ACLS != 0 || check_grant_db(ctx, db.as_bytes()) {
        return Ok(());
    }
    let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
    Err(thd.my_error(ER_DBACCESS_DENIED_ERROR, &[(&user).into(), (&host).into(), db.into()]))
}

/// What `mysql_execute_command` asks before a statement that changes definitions.
pub fn check_ddl(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    if thd.security_ctx.skip_grants {
        return Ok(());
    }
    match statement {
        Statement::CreateTable(create) => create_table(thd, create),
        Statement::AlterTable(alter) => alter_table(thd, alter),
        Statement::CreateIndex(create) => check_table(thd, INDEX_ACL, &create.table_ident, false),
        Statement::DropIndex(drop) => check_table(thd, INDEX_ACL, &drop.table_ident, false),
        Statement::TruncateTable(table) => check_table(thd, DROP_ACL, table, false),
        Statement::RenameTable(pairs) => {
            for (old, new) in pairs {
                check_table(thd, ALTER_ACL | DROP_ACL, old, false)?;
                check_table(thd, INSERT_ACL | CREATE_ACL, new, false)?;
            }
            Ok(())
        }
        Statement::DropTable {
            tables, drop_temporary, ..
        } => match drop_temporary {
            true => Ok(()),
            false => tables
                .iter()
                .try_for_each(|table| check_table(thd, DROP_ACL, table, false)),
        },
        Statement::DropView { tables, .. } => tables
            .iter()
            .try_for_each(|table| check_table(thd, DROP_ACL, table, false)),
        _ => Ok(()),
    }
}

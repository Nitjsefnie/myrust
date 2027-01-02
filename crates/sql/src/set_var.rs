// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/set_var.cc (sql_set_variables, set_var::set_var, set_var_collation_client), sql/parse_tree_nodes.cc
// (PT_set and its values), sql/sql_yacc.yy (SET TRANSACTION).

//! SET.

use crate::sql_parse::Command;
use crate::sql_prepare;
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use errors::{
    ER_COLLATION_CHARSET_MISMATCH, ER_INSTALL_COMPONENT_SET_NULL_VALUE, ER_SET_CONSTANTS_ONLY,
    ER_WARN_DEPRECATED_IDENT, ER_WRONG_TYPE_FOR_VAR,
};
use handler::FieldType;
use item::item_func_var::{ItemFuncSetUserVar, UserVarUpdate};
use item::{CachedValue, Item, ItemId, ItemKind, Items, OpenTables, QueryBlockId};
use parser::{
    Expr, InstallComponentSetElement, LexString, OptionValueKind, PtOptionValue, PtSet, PtStartOptionValueList,
    TxIsolation,
};
use query::{Lex, ParamValue, ParseContext, Resolver};
use session::charset::{CharsetInfo, CollationId};
use session::set_var::{SetValue, SetVar, SetVarBase, SetVarCollationClient, VarType, sql_set_variables};
use session::system_variables::global_system_variables;
use session::{Reported, Thd};
use std::sync::Arc;

type Assignment = Box<dyn SetVarBase>;

/// All values are looked at before the first is stored: a SET with an error changes nothing.
pub fn execute(command: Command, set: PtSet) -> Result<(), Reported> {
    if let PtStartOptionValueList::Password(set) = &set.list {
        return set_password(command, set);
    }
    let Command {
        thd,
        protocol,
        only_prepare,
        ..
    } = command;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        param_values: command.params,
        ..Default::default()
    };
    let mut resolver = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    if let Some(answer) = only_prepare {
        let prepared = prepare(&mut resolver, set.list);
        let prepared = prepared.and_then(|()| sql_prepare::end_prepare(&mut resolver, protocol, answer));
        close_thread_tables(thd, &mut tables);
        return prepared;
    }
    let list = assignments(&mut resolver, set.list);
    sql_prepare::keep_types(&mut resolver);
    close_thread_tables(thd, &mut tables);
    let mut list = list?;
    sql_set_variables(thd, &mut list)?;
    thd.check_error()?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `mysql_test_set_fields`
fn prepare(resolver: &mut Resolver, list: PtStartOptionValueList) -> Result<(), Reported> {
    let PtStartOptionValueList::Values(values) = list else {
        return Ok(());
    };
    let mut scope = VarType::Session;
    for PtOptionValue { type_, value, .. } in values {
        scope = type_.map_or(scope, var_type);
        let (scope, prefix, name, expr) = match value {
            OptionValueKind::UserVar { name, expr } => {
                resolve_user_variable(resolver, &name, expr, false)?;
                continue;
            }
            OptionValueKind::ScopedSystemVariable {
                opt_prefix,
                name,
                opt_expr,
                ..
            }
            | OptionValueKind::Variable {
                opt_prefix,
                name,
                opt_expr,
                ..
            } => (scope, opt_prefix, name, opt_expr),
            OptionValueKind::SystemVariable {
                scope,
                opt_prefix,
                name,
                opt_expr,
                ..
            } => (var_type(scope), opt_prefix, name, opt_expr),
            _ => continue,
        };
        let name = whole_name(prefix, &name);
        SetVar::new(resolver.thd, scope, &name, SetValue::Default)?.check_scope(resolver.thd)?;
        if let Some(expr) = expr {
            let _ = resolve_value(resolver, expr, &name, false)?;
        }
    }
    Ok(())
}

/// `set_var_password`
fn set_password(command: Command, set: &parser::PtSetPassword) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let (new, old) = (set.password.as_deref(), set.current_password.as_deref());
    let made_up = crate::auth::change_password(thd, set.user.as_deref(), new, old, set.retain_current_password)?;
    if made_up.is_empty() {
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    crate::auth::send_password_result_set(thd, protocol, &made_up)
}

fn id(charset: &CharsetInfo) -> CollationId {
    CollationId(charset.number as u16)
}

fn assignments(resolver: &mut Resolver, list: PtStartOptionValueList) -> Result<Vec<Assignment>, Reported> {
    let mut out = Vec::new();
    match list {
        PtStartOptionValueList::Values(values) => {
            // `lex->option_type`: a scope holds for the values behind it that name none.
            let mut scope = VarType::Session;
            for PtOptionValue { type_, value, .. } in values {
                scope = type_.map_or(scope, var_type);
                out.push(assignment(resolver, scope, value)?);
            }
        }
        PtStartOptionValueList::Transaction { type_, characteristics } => {
            if let Some(read_only) = characteristics.read_only {
                let value = SetValue::Int(read_only.into());
                out.push(variable(resolver, var_type(type_), b"transaction_read_only", value)?);
            }
            if let Some(isolation) = characteristics.isolation {
                let name = match isolation {
                    TxIsolation::ReadUncommitted => "READ-UNCOMMITTED",
                    TxIsolation::ReadCommitted => "READ-COMMITTED",
                    TxIsolation::RepeatableRead => "REPEATABLE-READ",
                    TxIsolation::Serializable => "SERIALIZABLE",
                };
                let value = SetValue::Str(name.into());
                out.push(variable(resolver, var_type(type_), b"transaction_isolation", value)?);
            }
        }
        PtStartOptionValueList::Password(_) => unreachable!("it is a statement of its own"),
    }
    Ok(out)
}

fn assignment(resolver: &mut Resolver, scope: VarType, value: OptionValueKind) -> Result<Assignment, Reported> {
    match value {
        OptionValueKind::ScopedSystemVariable {
            opt_prefix,
            name,
            opt_expr,
            ..
        }
        | OptionValueKind::Variable {
            opt_prefix,
            name,
            opt_expr,
            ..
        } => with_value(resolver, scope, opt_prefix, name, opt_expr),
        OptionValueKind::SystemVariable {
            scope,
            opt_prefix,
            name,
            opt_expr,
            ..
        } => with_value(resolver, var_type(scope), opt_prefix, name, opt_expr),
        OptionValueKind::UserVar { name, expr } => user_variable(resolver, &name, expr),
        OptionValueKind::Charset { opt_charset } => {
            let client = opt_charset.unwrap_or_else(default_client);
            Ok(Box::new(SetVarCollationClient {
                character_set_client: id(client),
                character_set_results: id(client),
                collation_connection: resolver.thd.variables.collation_database,
            }))
        }
        OptionValueKind::Names {
            opt_charset,
            opt_collation,
        } => {
            let client = opt_charset.unwrap_or_else(default_client);
            let collation = match opt_collation {
                Some(collation) if collation.csname != client.csname => {
                    let args = [collation.m_coll_name.into(), client.csname.into()];
                    return Err(resolver.thd.my_error(ER_COLLATION_CHARSET_MISMATCH, &args));
                }
                Some(collation) => collation,
                None if id(client) == session::charset::UTF8MB4_0900_AI_CI => {
                    let default = resolver.thd.variables.default_collation_for_utf8mb4;
                    default.get().expect("it cannot be NULL")
                }
                None => client,
            };
            Ok(Box::new(SetVarCollationClient {
                character_set_client: id(collation),
                character_set_results: id(collation),
                collation_connection: id(collation),
            }))
        }
        OptionValueKind::WrongNames { .. } => unreachable!("the parser refuses it"),
    }
}

/// `set_var_user`
struct SetVarUser(Option<UserVarUpdate>);

impl SetVarBase for SetVarUser {
    fn resolve(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
    fn check(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
    fn update(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        self.0.take().map_or(Ok(()), |update| update.update(thd))
    }
}

/// `set_var_user::light_check`
fn resolve_user_variable(
    resolver: &mut Resolver,
    name: &[u8],
    expr: Expr,
    lock: bool,
) -> Result<(ItemFuncSetUserVar, ItemId), Reported> {
    let block = top_level_block(resolver)?;
    let arg = resolver.itemize(&mut ParseContext::new(block), expr)?;
    let set = ItemFuncSetUserVar::new(name);
    let mut item = resolver.items.add(Item::func(Box::new(set.clone()), [arg]));
    open_value_tables(resolver, lock)?;
    resolver.fix_fields(&mut item)?;
    Ok((set, item))
}

fn user_variable(resolver: &mut Resolver, name: &[u8], expr: Expr) -> Result<Assignment, Reported> {
    let (set, item) = resolve_user_variable(resolver, name, expr, true)?;
    let block = top_level_block(resolver)?;
    resolver.optimize_lone_subqueries(block)?;
    let args = resolver.items.children(item);
    let update = resolver.eval(|cx| set.check(cx, &args))?;
    Ok(Box::new(SetVarUser(Some(update))))
}

fn top_level_block(resolver: &mut Resolver) -> Result<QueryBlockId, Reported> {
    match resolver.lex.unit {
        Some(unit) => Ok(resolver.lex[unit].query_blocks[0]),
        None => resolver.new_top_level_query(),
    }
}

/// The tables of the subqueries in one value; those of the values before it are done with.
fn open_value_tables(resolver: &mut Resolver, lock: bool) -> Result<(), Reported> {
    close_thread_tables(resolver.thd, resolver.tables);
    open_tables(resolver)?;
    if lock {
        lock_tables(resolver)?;
    }
    resolver.lex.query_tables.clear();
    Ok(())
}

fn default_client() -> &'static CharsetInfo {
    let client = global_system_variables().character_set_client;
    client.get().expect("it cannot be NULL")
}

fn whole_name(prefix: Option<LexString>, name: &LexString) -> Vec<u8> {
    match prefix {
        Some(prefix) => [prefix.as_bytes(), b".", name.as_bytes()].concat(),
        None => name.as_bytes().to_vec(),
    }
}

fn with_value(
    resolver: &mut Resolver,
    scope: VarType,
    prefix: Option<LexString>,
    name: LexString,
    expr: Option<Expr>,
) -> Result<Assignment, Reported> {
    let name = whole_name(prefix, &name);
    let value = match expr {
        Some(expr) => value_of(resolver, expr, &name)?,
        None => SetValue::Default,
    };
    // FULL is a word here, not a name.
    let conditions = &resolver.thd.da().conditions;
    if conditions.iter().any(|c| c.mysql_errno == ER_WARN_DEPRECATED_IDENT) {
        resolver.thd.da().reset_conditions();
    }
    variable(resolver, scope, &name, value)
}

fn variable(resolver: &mut Resolver, scope: VarType, name: &[u8], value: SetValue) -> Result<Assignment, Reported> {
    Ok(Box::new(SetVar::new(resolver.thd, scope, name, value)?))
}

/// A value of INSTALL COMPONENT … SET: as text for the component, and as a value for `mysqld-auto.cnf`.
pub(crate) struct InstallValue {
    /// With the component's name before it
    pub name: String,
    pub text: Vec<u8>,
    scope: VarType,
    value: SetValue,
}

/// `PT_install_component`, and the values in `Sql_cmd_install_component::execute`
pub(crate) fn values_of_install(
    thd: &mut Thd,
    (text, param_positions, param_values): (Arc<[u8]>, Vec<u32>, Vec<ParamValue>),
    urns: &[String],
    set: Vec<InstallComponentSetElement>,
) -> Result<Vec<InstallValue>, Reported> {
    const PREFIX: &str = "file://component_";
    // A name without the component's is a name of the only one.
    let component = match urns {
        [urn] if urn.get(..PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(PREFIX)) => Some(&urn[PREFIX.len()..]),
        _ => None,
    };
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text,
        param_positions,
        param_values,
        ..Default::default()
    };
    let resolver = &mut Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = top_level_block(resolver)?;
    let mut out = Vec::new();
    for InstallComponentSetElement {
        type_,
        opt_prefix,
        name,
        expr,
    } in set
    {
        let prefix = opt_prefix.as_ref().map(|p| String::from_utf8_lossy(p).into_owned());
        let prefix = prefix.or(component.map(str::to_string));
        let last = String::from_utf8_lossy(&name).into_owned();
        let full = prefix.map_or_else(|| last.clone(), |prefix| format!("{prefix}.{last}"));
        let mut item = resolver.itemize(&mut ParseContext::new(block), expr)?;
        let (value, text) = if let ItemKind::Field(f) = &resolver.items[item].kind {
            if f.ident.table_name.is_some() {
                return Err(resolver.thd.my_error(ER_WRONG_TYPE_FOR_VAR, &[(&last).into()]));
            }
            let word = f.ident.field_name.to_vec();
            (SetValue::Str(word.clone()), word)
        } else {
            let is_not_constant =
                resolver
                    .items
                    .walk(item, item::Walk::Prefix, &mut |items, id| match &items[id].kind {
                        ItemKind::Sum(_) | ItemKind::Subselect(_) => true,
                        ItemKind::Func(f) => f.imp.functype() == item::Functype::FuncSp,
                        _ => false,
                    });
            if is_not_constant {
                return Err(resolver.thd.my_error(ER_SET_CONSTANTS_ONLY, &[]));
            }
            resolver.fix_fields(&mut item)?;
            resolver.check_cols(item, 1)?;
            let value = value_of_item(resolver, item)?;
            let mut text = item::Buf::new();
            let is_null = resolver.eval(|cx| Ok(cx.val_str(item, &mut text)?.is_none()))?;
            resolver.thd.check_error()?;
            if is_null {
                return Err(resolver
                    .thd
                    .my_error(ER_INSTALL_COMPONENT_SET_NULL_VALUE, &[(&full).into()]));
            }
            (value, text.as_bytes().to_vec())
        };
        out.push(InstallValue {
            name: full,
            text,
            scope: var_type(type_),
            value,
        });
    }
    Ok(out)
}

/// The rest of `Sql_cmd_install_component::execute`: what is to be persisted, and whether the types of the values are right
pub(crate) fn set_installed_values(thd: &mut Thd, values: Vec<InstallValue>) -> Result<(), Reported> {
    let mut list: Vec<Assignment> = Vec::new();
    for InstallValue { name, scope, value, .. } in values {
        let is_persisted = matches!(scope, VarType::Persist | VarType::PersistOnly);
        let scope = if is_persisted {
            VarType::PersistOnly
        } else {
            VarType::Global
        };
        let set = SetVar::new(thd, scope, name.as_bytes(), value)?;
        if is_persisted {
            list.push(Box::new(set));
        } else {
            set.check_update_type(thd)?;
        }
    }
    sql_set_variables(thd, &mut list)
}

/// `set_var::light_check` of the value; `Err` inside: a name that is a word here, `SET default_storage_engine = InnoDB`
fn resolve_value(
    resolver: &mut Resolver,
    expr: Expr,
    name: &[u8],
    lock: bool,
) -> Result<Result<ItemId, Box<[u8]>>, Reported> {
    let block = top_level_block(resolver)?;
    let mut item = resolver.itemize(&mut ParseContext::new(block), expr)?;
    if let ItemKind::Field(f) = &resolver.items[item].kind {
        if f.ident.table_name.is_some() {
            return Err(resolver.thd.my_error(ER_WRONG_TYPE_FOR_VAR, &[name.into()]));
        }
        return Ok(Err(f.ident.field_name.to_vec().into()));
    }
    open_value_tables(resolver, lock)?;
    resolver.fix_fields(&mut item)?;
    resolver
        .items_context()
        .param_type_is_default(&[item], FieldType::Varchar)?;
    resolver.check_cols(item, 1)?;
    Ok(Ok(item))
}

/// The value of the expression for a variable, in the type it is computed in.
fn value_of(resolver: &mut Resolver, expr: Expr, name: &[u8]) -> Result<SetValue, Reported> {
    let item = match resolve_value(resolver, expr, name, true)? {
        Ok(item) => item,
        Err(word) => return Ok(SetValue::Str(word.into())),
    };
    let block = top_level_block(resolver)?;
    resolver.optimize_lone_subqueries(block)?;
    value_of_item(resolver, item)
}

fn value_of_item(resolver: &mut Resolver, item: ItemId) -> Result<SetValue, Reported> {
    let unsigned = resolver.items[item].base.unsigned_flag;
    let value = resolver.eval(|cx| cx.val_native(item))?;
    resolver.thd.check_error()?;
    Ok(match value {
        CachedValue::Null => SetValue::Null,
        CachedValue::Int(v) if unsigned => SetValue::Uint(v as u64),
        CachedValue::Int(v) => SetValue::Int(v),
        CachedValue::Real(v) => SetValue::Real(v),
        CachedValue::Decimal(v) => SetValue::Decimal(mysys::my_decimal::my_decimal2double(&v)),
        CachedValue::String(s) => SetValue::Str(s.as_bytes().to_vec()),
        CachedValue::Json(ref v) => SetValue::Str(item::json_text(v)),
        // Its `result_type` is that of a text.
        CachedValue::Date(_) | CachedValue::Time(_) | CachedValue::Datetime(_) => {
            let mut text = item::Buf::new();
            let is_null = resolver.eval(|cx| Ok(cx.val_str(item, &mut text)?.is_none()))?;
            resolver.thd.check_error()?;
            match is_null {
                true => SetValue::Null,
                false => SetValue::Str(text.as_bytes().to_vec()),
            }
        }
    })
}

fn var_type(scope: parser::VarType) -> VarType {
    match scope {
        parser::VarType::Default => VarType::Default,
        parser::VarType::Session => VarType::Session,
        parser::VarType::Global => VarType::Global,
        parser::VarType::Persist => VarType::Persist,
        parser::VarType::PersistOnly => VarType::PersistOnly,
    }
}

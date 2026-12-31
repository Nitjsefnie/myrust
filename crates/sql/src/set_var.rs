// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/set_var.cc (sql_set_variables, set_var::set_var, set_var_collation_client), sql/parse_tree_nodes.cc
// (PT_set and its values), sql/sql_yacc.yy (SET TRANSACTION).

//! SET.

use crate::sql_parse::Command;
use errors::{ER_COLLATION_CHARSET_MISMATCH, ER_WRONG_VALUE_FOR_VAR};
use item::{CachedValue, ItemKind, Items, OpenTables};
use parser::{Expr, LexString, OptionValueKind, PtOptionValue, PtSet, PtStartOptionValueList, TxIsolation};
use query::{Lex, ParseContext, Resolver};
use session::Reported;
use session::charset::{CharsetInfo, CollationId};
use session::set_var::{SetValue, SetVar, VarType};
use session::system_variables::global_system_variables;

/// `set_var_base`
enum Assignment {
    Variable(SetVar),
    /// `set_var_collation_client`: SET NAMES, SET CHARACTER SET.
    CollationClient {
        client: &'static CharsetInfo,
        connection: CollationId,
        results: &'static CharsetInfo,
    },
}

/// All values are looked at before the first is stored: a SET with an error changes nothing.
pub fn execute(command: Command, set: PtSet) -> Result<(), Reported> {
    let thd = command.thd;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        ..Default::default()
    };
    let mut resolver = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let list = assignments(&mut resolver, set.list)?;
    let mut checked = Vec::new();
    for mut assignment in list {
        match &mut assignment {
            Assignment::Variable(var) => var.check(thd)?,
            Assignment::CollationClient { client, .. } if client.mbminlen > 1 => {
                let args = ["character_set_client".into(), client.csname.into()];
                return Err(thd.my_error(ER_WRONG_VALUE_FOR_VAR, &args));
            }
            Assignment::CollationClient { .. } => {}
        }
        checked.push(assignment);
    }
    for assignment in checked {
        match assignment {
            Assignment::Variable(mut var) => var.update(thd)?,
            Assignment::CollationClient {
                client,
                connection,
                results,
            } => {
                thd.variables.character_set_client = id(client);
                thd.variables.character_set_results = id(results);
                thd.variables.collation_connection = connection;
            }
        }
    }
    thd.check_error()?;
    thd.my_ok(0, 0, b"");
    Ok(())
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
        PtStartOptionValueList::Password(_) => return Err(resolver.not_supported("SET PASSWORD")),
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
        OptionValueKind::UserVar { .. } => Err(resolver.not_supported("SET @variable")),
        OptionValueKind::Charset { opt_charset } => {
            let client = opt_charset.unwrap_or_else(default_client);
            Ok(Assignment::CollationClient {
                client,
                connection: resolver.thd.variables.collation_database,
                results: client,
            })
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
            Ok(Assignment::CollationClient {
                client: collation,
                connection: id(collation),
                results: collation,
            })
        }
        OptionValueKind::WrongNames { .. } => unreachable!("the parser refuses it"),
    }
}

fn default_client() -> &'static CharsetInfo {
    let client = global_system_variables().character_set_client;
    client.get().expect("it cannot be NULL")
}

fn with_value(
    resolver: &mut Resolver,
    scope: VarType,
    prefix: Option<LexString>,
    name: LexString,
    expr: Option<Expr>,
) -> Result<Assignment, Reported> {
    let name = match prefix {
        Some(prefix) => [prefix.as_bytes(), b".", name.as_bytes()].concat(),
        None => name.as_bytes().to_vec(),
    };
    let value = match expr {
        Some(expr) => value_of(resolver, expr)?,
        None => SetValue::Default,
    };
    variable(resolver, scope, &name, value)
}

fn variable(resolver: &mut Resolver, scope: VarType, name: &[u8], value: SetValue) -> Result<Assignment, Reported> {
    let var = SetVar::new(resolver.thd, scope, name, value)?;
    var.resolve(resolver.thd)?;
    Ok(Assignment::Variable(var))
}

/// The value of the expression, in the type it is computed in.
fn value_of(resolver: &mut Resolver, expr: Expr) -> Result<SetValue, Reported> {
    let block = match resolver.lex.unit {
        Some(unit) => resolver.lex[unit].query_blocks[0],
        None => resolver.new_top_level_query()?,
    };
    let mut item = resolver.itemize(&mut ParseContext::new(block), expr)?;
    if let ItemKind::Field(f) = &resolver.items[item].kind {
        // A name is a word here: `SET default_storage_engine = InnoDB`.
        return Ok(SetValue::Str(f.ident.field_name.to_vec()));
    }
    resolver.fix_fields(&mut item)?;
    resolver.check_cols(item, 1)?;
    for query in resolver.lex[block].inner_query_expressions.clone() {
        if !resolver.lex[query].optimized {
            resolver.optimize_expression(query)?;
        }
    }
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
        CachedValue::Date(_) | CachedValue::Time(_) | CachedValue::Datetime(_) => {
            return Err(resolver.not_supported("SET to a date or time"));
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

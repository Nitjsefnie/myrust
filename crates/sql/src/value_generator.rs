// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (Value_generator::print_expr, pre_validate_value_generator_expr), sql/table.cc
// (Sql_mode_parse_guard), sql/item_*.h (check_function_as_value_generator).

//! The expressions of a table's definition: generated columns, defaults, checks and functional indexes, as DDL treats them.

use crate::table::same_ident;
use errors::*;
use handler::*;
use item::item_func_sp::ItemFuncSp;
use item::{
    CachedValue, Functype, ItemId, ItemKind, Items, OpenTables, QT_FORCE_INTRODUCERS, QT_NO_DB, QT_NO_TABLE, TableId,
    Walk,
};
use parser::{Expr, FuncDecClass, PtExprKind};
use query::{Lex, ParseContext, Resolver};
use session::sql_mode::*;
use session::{Reported, Thd};
use std::sync::Arc;

/// `Value_generator_source`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    GeneratedColumn,
    DefaultExpression,
    CheckConstraint,
}

/// The items of a DDL statement, which it needs until the table is made.
pub struct StatementItems {
    items: Items,
    tables: OpenTables,
    lex: Lex,
}

/// What stands after DEFAULT.
pub enum DefaultLiteral {
    Null,
    /// `NOW(n)`
    Now(u8),
    Value(ConstantValue),
    /// `b''` or `x''` for a column of numbers: no value fits.
    EmptyHex,
}

/// `Sql_mode_parse_guard`: the text is one that the default SQL mode reads the same.
pub(crate) fn with_parse_mode<R>(thd: &mut Thd, f: impl FnOnce(&mut Thd) -> R) -> R {
    let mode = thd.variables.sql_mode;
    thd.variables.sql_mode &=
        !(MODE_ANSI_QUOTES | MODE_PIPES_AS_CONCAT | MODE_IGNORE_SPACE | MODE_NO_BACKSLASH_ESCAPES | MODE_ANSI);
    let result = f(thd);
    thd.variables.sql_mode = mode;
    result
}

/// `Value_generator::print_expr`
pub(crate) fn print_expr(thd: &mut Thd, items: &Items, item: ItemId) -> Vec<u8> {
    let flags = QT_NO_DB | QT_NO_TABLE | QT_FORCE_INTRODUCERS;
    with_parse_mode(thd, |thd| items.to_text(thd, item, flags))
}

impl StatementItems {
    /// `text` is the statement, in which the positions of its tree count.
    pub fn new(text: &[u8]) -> StatementItems {
        StatementItems {
            items: Items::default(),
            tables: OpenTables::default(),
            lex: Lex {
                text: text.into(),
                ..Lex::default()
            },
        }
    }

    fn resolver<'a>(&'a mut self, thd: &'a mut Thd) -> Resolver<'a> {
        Resolver {
            thd,
            items: &mut self.items,
            tables: &mut self.tables,
            lex: &mut self.lex,
        }
    }

    /// `Item::itemize`
    pub fn itemize(&mut self, thd: &mut Thd, expr: Expr) -> Result<ItemId, Reported> {
        let mut resolver = self.resolver(thd);
        let block = match resolver.lex.unit {
            Some(unit) => resolver.lex[unit].query_blocks[0],
            None => resolver.new_top_level_query()?,
        };
        resolver.itemize(&mut ParseContext::new(block), expr)
    }

    /// The value of a literal for a column of a type.
    pub fn default_literal(
        &mut self,
        thd: &mut Thd,
        expr: Expr,
        field_type: FieldType,
    ) -> Result<DefaultLiteral, Reported> {
        if matches!(expr.kind, PtExprKind::NegLiteral { .. }) {
            let PtExprKind::NegLiteral { literal } = expr.into_inner().kind else {
                unreachable!("just seen")
            };
            let value = self.default_literal(thd, literal, field_type)?;
            return Ok(match value {
                DefaultLiteral::Value(value) => DefaultLiteral::Value(negated(value)),
                other => other,
            });
        }
        match &expr.kind {
            PtExprKind::Null => return Ok(DefaultLiteral::Null),
            PtExprKind::FuncDec {
                class: FuncDecClass::ItemFuncNowLocal,
                dec,
                ..
            } => return Ok(DefaultLiteral::Now(*dec)),
            _ => {}
        }
        let mut item = self.itemize(thd, expr)?;
        let is_hex = matches!(self.items[item].kind, ItemKind::HexBin(_));
        let mut resolver = self.resolver(thd);
        resolver.fix_fields(&mut item)?;
        let unsigned = resolver.items[item].base.unsigned_flag;
        let decimals = resolver.items[item].base.decimals;
        // `Item_hex_string::save_in_field`: a number for a column of numbers.
        let is_number = field_type.is_numeric() || matches!(field_type, FieldType::Bit | FieldType::Year);
        if is_hex && is_number {
            if let ItemKind::HexBin(value) = &resolver.items[item].kind
                && value.as_bytes().is_empty()
            {
                return Ok(DefaultLiteral::EmptyHex);
            }
            let value = resolver.eval(|cx| cx.val_int(item))?.unwrap_or(0);
            return Ok(DefaultLiteral::Value(ConstantValue::Int { value, unsigned: true }));
        }
        let value = resolver.eval(|cx| cx.val_native(item))?;
        thd.check_error()?;
        Ok(DefaultLiteral::Value(match value {
            CachedValue::Null => return Ok(DefaultLiteral::Null),
            CachedValue::Int(value) => ConstantValue::Int { value, unsigned },
            CachedValue::Real(value) => ConstantValue::Real(value),
            CachedValue::Decimal(value) => ConstantValue::Decimal(value),
            CachedValue::String(value) => ConstantValue::Str(value),
            CachedValue::Json(value) => {
                let text = item::SqlString::from_vec(item::json_text(&value), strings::my_charset_utf8mb4_bin);
                ConstantValue::Str(text)
            }
            CachedValue::Date(value) => ConstantValue::Date(value),
            CachedValue::Time(value) => ConstantValue::Time(value, decimals),
            CachedValue::Datetime(value) => ConstantValue::Datetime(value, decimals),
        }))
    }

    /// `Sql_check_constraint_spec::print_expr`
    pub fn print(&self, thd: &mut Thd, item: ItemId) -> Vec<u8> {
        print_expr(thd, &self.items, item)
    }

    /// Whether DEFAULT(column) is in the expression.
    pub fn has_default_function(&self, item: ItemId) -> bool {
        let is = |items: &Items, id: ItemId| matches!(items[id].kind, ItemKind::DefaultValue(_));
        let mut found = false;
        self.items.walk(item, Walk::Prefix, &mut |items, id| {
            found |= is(items, id);
            found
        });
        found
    }

    /// The names of all columns in the expression (`collect_item_field_processor`).
    pub fn columns(&self, item: ItemId) -> Vec<String> {
        let mut names = Vec::new();
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                names.push(String::from_utf8_lossy(&f.ident.field_name).into_owned());
            }
            false
        });
        names
    }

    pub fn is_column(&self, item: ItemId) -> bool {
        matches!(self.items[item].kind, ItemKind::Field(_))
    }

    /// `Item::is_bool_func`
    pub fn is_bool_func(&self, item: ItemId) -> bool {
        match &self.items[item].kind {
            ItemKind::Func(f) => f.imp.is_bool_func(),
            ItemKind::Cond(_) => true,
            ItemKind::Subselect(s) => !matches!(s.kind, item::SubselectKind::SingleRow),
            _ => false,
        }
    }

    /// `fix_value_generator_fields`: gives the names of an expression the columns of a table that is not there yet. `refused`
    /// says which column may not be used, and with which error.
    fn resolve_against(
        &mut self,
        thd: &mut Thd,
        item: &mut ItemId,
        columns: &[CreateField],
        place: &str,
        refused: impl Fn(usize, &CreateField) -> Option<u32>,
    ) -> Result<(), Reported> {
        let definition = |c: &CreateField| ColumnDefinition {
            field: FieldDefinition {
                field_name: "",
                auto_flags: match c.default_val_expr {
                    Some(_) => GENERATED_FROM_EXPRESSION,
                    None => 0,
                },
                ..c.definition()
            },
            has_no_default: c.flags & NO_DEFAULT_VALUE_FLAG != 0,
            ..ColumnDefinition::default()
        };
        let share = TableShare::new(Arc::new(NoEngine::default()));
        let share = share.from_definition(thd, columns.iter().map(definition).collect(), &[])?;
        let table = Table::new(Arc::new(share));
        let mut names = Vec::new();
        self.items.walk(*item, Walk::Prefix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                names.push((id, String::from_utf8_lossy(&f.ident.field_name).into_owned()));
            }
            false
        });
        let table_id = TableId(self.tables.tables.len() as u32);
        for (id, name) in names {
            let Some(number) = columns.iter().position(|c| same_ident(&c.field_name, &name)) else {
                return Err(thd.my_error(ER_BAD_FIELD_ERROR, &[(&name).into(), place.into()]));
            };
            if columns[number].sql_type == FieldType::Vector {
                let args = [(&name).into(), "GENERATED COLUMN".into()];
                return Err(thd.my_error(ER_INCORRECT_TYPE, &args));
            }
            if let Some(code) = refused(number, &columns[number]) {
                return Err(thd.my_error(code, &[]));
            }
            self.items.set_field(id, table_id, &table, number as u16);
        }
        self.tables.tables.push(Some(Box::new(table)));
        self.resolver(thd).fix_fields(item)
    }

    /// What opening the new table finds in the expressions of its generated columns, defaults and checks: `generators` are those
    /// by their columns, `checks` by their names.
    pub fn resolve_generators(
        &mut self,
        thd: &mut Thd,
        columns: &[CreateField],
        generators: &[(String, ItemId, Source)],
        checks: &[(String, ItemId)],
    ) -> Result<(), Reported> {
        let is_generated = |c: &CreateField| c.gcol_info.is_some() || c.default_val_expr.is_some();
        let is_numbered = |c: &CreateField| c.auto_flags & NEXT_NUMBER != 0;
        for (name, item, source) in generators {
            let own = columns.iter().position(|c| same_ident(&c.field_name, name));
            let own = own.unwrap_or(columns.len());
            let (place, prior, number) = match source {
                Source::GeneratedColumn => (
                    "generated column function",
                    ER_GENERATED_COLUMN_NON_PRIOR,
                    ER_GENERATED_COLUMN_REF_AUTO_INC,
                ),
                _ => (
                    "default value expression",
                    ER_DEFAULT_VAL_GENERATED_NON_PRIOR,
                    ER_DEFAULT_VAL_GENERATED_REF_AUTO_INC,
                ),
            };
            let refused = |i: usize, c: &CreateField| match () {
                () if is_generated(c) && i >= own => Some(prior),
                () if is_numbered(c) => Some(number),
                () => None,
            };
            let checked = self.resolve_against(thd, &mut item.clone(), columns, place, refused);
            // These two tell the column that asks.
            checked.or_else(|reported| self.name_the_column(thd, name, &[prior, number], reported))?;
        }
        for (name, item) in checks {
            let code = ER_CHECK_CONSTRAINT_REFERS_AUTO_INCREMENT_COLUMN;
            let place = format!("check constraint {name} expression");
            let refused = |_: usize, c: &CreateField| is_numbered(c).then_some(code);
            let checked = self.resolve_against(thd, &mut item.clone(), columns, &place, refused);
            checked.or_else(|reported| self.name_the_column(thd, name, &[code], reported))?;
        }
        Ok(())
    }

    /// Raises an error of `codes` again, with a name.
    fn name_the_column(&self, thd: &mut Thd, name: &str, codes: &[u32], reported: Reported) -> Result<(), Reported> {
        let code = thd.da().error().map_or(0, |e| e.mysql_errno);
        if !codes.contains(&code) {
            return Err(reported);
        }
        thd.da().reset_status();
        thd.da().reset_conditions();
        Err(thd.my_error(code, &[name.into()]))
    }

    /// `Item_field::replace_field_processor`, `generate_create_field`: the column that holds the values of an expression of a key.
    pub fn generate_create_field(
        &mut self,
        thd: &mut Thd,
        mut item: ItemId,
        columns: &[CreateField],
    ) -> Result<CreateField, Reported> {
        self.resolve_against(thd, &mut item, columns, "functional index", |_, _| None)?;
        let base = &self.items[item].base;
        let cs = base.collation.collation;
        let characters = base.max_length / cs.mbmaxlen;
        let fraction = |width: u32| width + u32::from(base.decimals) + u32::from(base.decimals != 0);
        let (sql_type, length) = match base.data_type {
            FieldType::Varchar | FieldType::VarString | FieldType::String if characters > 512 => {
                (get_blob_type_from_length(base.max_length as usize), characters)
            }
            FieldType::VarString => (FieldType::Varchar, characters),
            t @ (FieldType::Varchar | FieldType::String) => (t, characters),
            FieldType::Date | FieldType::Newdate => (FieldType::Newdate, MAX_DATE_WIDTH),
            FieldType::Time | FieldType::Time2 => (FieldType::Time2, fraction(MAX_TIME_WIDTH)),
            FieldType::Datetime | FieldType::Datetime2 => (FieldType::Datetime2, fraction(MAX_DATETIME_WIDTH)),
            FieldType::Timestamp | FieldType::Timestamp2 => (FieldType::Timestamp2, fraction(MAX_DATETIME_WIDTH)),
            t if t.is_blob() => (t, base.max_length),
            t => (t, base.max_length),
        };
        let mut field = CreateField::init_for_tmp_table(
            sql_type,
            length,
            base.decimals.into(),
            base.nullable,
            base.unsigned_flag,
            0,
            "",
        );
        field.charset = if sql_type.is_numeric() || sql_type.is_temporal() {
            my_charset_numeric
        } else {
            cs
        };
        field.flags =
            if base.nullable { 0 } else { NOT_NULL_FLAG } | if base.unsigned_flag { UNSIGNED_FLAG } else { 0 };
        Ok(field)
    }

    /// `pre_validate_value_generator_expr`: refuses what is not the same each time.
    pub fn pre_validate(&self, thd: &mut Thd, item: ItemId, name: &str, source: Source) -> Result<(), Reported> {
        let (row, function, unnamed) = match source {
            Source::GeneratedColumn => (
                ER_GENERATED_COLUMN_ROW_VALUE,
                ER_GENERATED_COLUMN_NAMED_FUNCTION_IS_NOT_ALLOWED,
                ER_GENERATED_COLUMN_FUNCTION_IS_NOT_ALLOWED,
            ),
            Source::DefaultExpression => (
                ER_DEFAULT_VAL_GENERATED_ROW_VALUE,
                ER_DEFAULT_VAL_GENERATED_NAMED_FUNCTION_IS_NOT_ALLOWED,
                ER_DEFAULT_VAL_GENERATED_FUNCTION_IS_NOT_ALLOWED,
            ),
            Source::CheckConstraint => (
                ER_CHECK_CONSTRAINT_ROW_VALUE,
                ER_CHECK_CONSTRAINT_NAMED_FUNCTION_IS_NOT_ALLOWED,
                ER_CHECK_CONSTRAINT_FUNCTION_IS_NOT_ALLOWED,
            ),
        };
        if matches!(self.items[item].kind, ItemKind::Row(_)) {
            return Err(thd.my_error(row, &[name.into()]));
        }
        let mut banned = None;
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            banned = match &items[id].kind {
                ItemKind::Func(f) => match f.imp.as_any().downcast_ref::<ItemFuncSp>() {
                    Some(stored) => Some((function, stored.quoted_name())),
                    None if f.imp.functype() == Functype::Udf => Some((function, f.imp.func_name().to_owned())),
                    None => banned_function(f.imp.func_name(), source).map(|n| {
                        // `Item_var_func`
                        let is_variable = matches!(n, "get_user_var" | "set_user_var" | "get_system_var");
                        let code = match source {
                            _ if !is_variable => function,
                            Source::CheckConstraint => ER_CHECK_CONSTRAINT_VARIABLES,
                            _ => ER_DEFAULT_VAL_GENERATED_VARIABLES,
                        };
                        (code, n.to_owned())
                    }),
                },
                ItemKind::Sum(s) => Some((function, s.imp.func_name().to_owned())),
                ItemKind::InsertValue(_) => Some((function, "values".to_owned())),
                ItemKind::Subselect(_) | ItemKind::Param(_) | ItemKind::Ref(_) | ItemKind::TriggerField { .. } => {
                    Some((unnamed, String::new()))
                }
                _ => None,
            };
            banned.is_some()
        });
        match banned {
            None => Ok(()),
            Some((code, function)) => Err(thd.my_error(code, &[name.into(), (&function).into()])),
        }
    }
}

/// `Item_num::neg`
fn negated(value: ConstantValue) -> ConstantValue {
    match value {
        ConstantValue::Int { value, .. } => ConstantValue::Int {
            value: value.wrapping_neg(),
            unsigned: false,
        },
        ConstantValue::Real(value) => ConstantValue::Real(-value),
        ConstantValue::Decimal(mut value) => {
            mysys::my_decimal::my_decimal_neg(&mut value);
            ConstantValue::Decimal(value)
        }
        other => other,
    }
}

/// `check_function_as_value_generator` of the classes that refuse.
fn banned_function(name: &'static str, source: Source) -> Option<&'static str> {
    // Not even as a default.
    const ALWAYS: [&str; 24] = [
        "last_insert_id",
        "benchmark",
        "sleep",
        "get_lock",
        "release_lock",
        "release_all_locks",
        "source_pos_wait",
        "get_user_var",
        "set_user_var",
        "get_system_var",
        "match",
        "is_free_lock",
        "is_used_lock",
        "row_count",
        "found_rows",
        "load_file",
        "wait_for_executed_gtid_set",
        "gtid_subset",
        "json_table",
        "updatexml",
        "sp",
        "encrypt",
        "values",
        "master_pos_wait",
    ];
    // They differ from row to row or from statement to statement.
    const NOT_THE_SAME: [&str; 18] = [
        "connection_id",
        "rand",
        "uuid_short",
        "uuid",
        "etag",
        "database",
        "version",
        "user",
        "current_user",
        "system_user",
        "session_user",
        "current_role",
        "curtime",
        "utc_time",
        "curdate",
        "utc_date",
        "now",
        "utc_timestamp",
    ];
    const NOT_GENERATED: [&str; 4] = ["statement_digest", "statement_digest_text", "sysdate", "unix_timestamp"];
    let is_one_of = |list: &[&str]| list.contains(&name);
    let banned = is_one_of(&ALWAYS)
        || source != Source::DefaultExpression && is_one_of(&NOT_THE_SAME)
        || source == Source::GeneratedColumn && is_one_of(&NOT_GENERATED);
    banned.then_some(name)
}

// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.cc (unpack_value_generator, fix_value_generator_fields, update_generated_columns), sql/sql_base.cc
// (invoke_table_check_constraints), sql/sql_data_change.cc (set_function_defaults).

//! The expressions of an opened table: its generated columns, defaults and CHECK constraints, made from their texts and computed for a row.

use crate::error_handler::{FunctionalIndexErrorHandler, WarningsStand};
use crate::handler::open_as;
use crate::sql_partition::{open_partitioning, set_part_info};
use crate::sql_table::build_table_filename;
use crate::table::same_ident;
use crate::value_generator::{print_expr, with_parse_mode};
use dd::ExpressionText;
use dd::dd_table::convert_and_print;
use dd::dd_table_share::open_table_def;
use errors::*;
use handler::*;
use item::item_json_func::ItemFuncJsonSchema;
use item::{EvalContext, ItemId, ItemKind, Items, NoServices, OpenTables, Place, TableId, Walk};
use parser::{GrammarSelector, ParserOptions, PartialTree, Statement};
use query::{Lex, ParseContext, Resolver, parse_sql, parser_options};
use session::{Reported, Thd};
use std::sync::Arc;

/// The items and what they are resolved against: a table of the same definition whose record is lent to them.
struct Expressions {
    items: Items,
    tables: OpenTables,
    /// The columns by their numbers.
    generated: Vec<(u16, ItemId)>,
    defaults: Vec<(u16, ItemId)>,
    checks: Vec<Check>,
}

struct Check {
    name: String,
    item: ItemId,
    base_columns: Bitmap,
}

const TABLE: TableId = TableId(0);

/// Whether a table has expressions at all.
fn has_expressions(share: &TableShare) -> bool {
    share.vfields > 0 || share.gen_def_field_count > 0 || enforced_checks(share).next().is_some()
}

/// The names and texts of the checks.
fn enforced_checks(share: &TableShare) -> impl Iterator<Item = (&str, &[u8])> {
    let def = share.dd_table.as_ref().and_then(|t| t.downcast_ref::<dd::Table>());
    let checks = def.map_or(&[][..], |def| &def.check_constraints);
    let enforced = checks
        .iter()
        .filter(|c| c.constraint_state == dd::EnumConstraintState::Enforced);
    enforced.map(|c| (c.name.as_str(), &c.check_clause[..]))
}

/// Whether `verify_data_with_check_constraints` has anything to look at.
pub fn has_enforced_checks(share: &TableShare) -> bool {
    enforced_checks(share).next().is_some()
}

/// Finds out which columns the expressions of a new description read (`base_columns_map`). Their texts become those of the resolved items, which are what
/// MySQL prints: a literal is in the character set that it is compared in.
pub fn set_base_columns(thd: &mut Thd, share: TableShare) -> Result<TableShare, Reported> {
    if share.vfields == 0 && share.gen_def_field_count == 0 {
        return set_part_info(thd, share);
    }
    let shared = Arc::new(share);
    thd.push_internal_handler(Box::new(WarningsStand));
    let expressions = Expressions::new(thd, &shared);
    thd.pop_internal_handler();
    let expressions = expressions?;
    let columns: Vec<_> = expressions
        .generated
        .iter()
        .chain(&expressions.defaults)
        .map(|&(column, item)| {
            (
                column,
                expressions.named_columns(item),
                expressions.base_columns(item),
                expressions.print(thd, item),
            )
        })
        .collect();
    drop(expressions);
    let mut share = Arc::try_unwrap(shared).unwrap_or_else(|shared| TableShare::clone(&shared));
    for (column, named_columns, base_columns, text) in columns {
        let field = &mut share.fields[column as usize];
        for generator in [&mut field.gcol_info, &mut field.default_val_expr]
            .into_iter()
            .flatten()
        {
            generator.named_columns = named_columns.clone();
            generator.base_columns = base_columns.clone();
            generator.expr.clone_from(&text);
        }
    }
    set_part_info(thd, share)
}

/// Gives a description the texts of its table's resolved expressions, which ALTER TABLE and CREATE TABLE ... LIKE store.
pub fn print_resolved(thd: &mut Thd, share: &Arc<TableShare>, def: &mut dd::Table) -> Result<(), Reported> {
    for field in &share.fields {
        let Some(column) = def.columns.iter_mut().find(|c| c.name == field.field_name) else {
            continue;
        };
        if let Some(generator) = &field.gcol_info {
            column.generation_expression = ExpressionText(generator.expr.clone());
            column.generation_expression_utf8 = convert_and_print(&generator.expr);
        }
        if let Some(generator) = &field.default_val_expr {
            column.default_option = ExpressionText(generator.expr.clone());
            column.default_value_utf8 = convert_and_print(&generator.expr);
        }
    }
    if def.check_constraints.is_empty() {
        return Ok(());
    }
    let mut expressions = Expressions::empty(share);
    for check in &mut def.check_constraints {
        thd.push_internal_handler(Box::new(WarningsStand));
        let item = with_parse_mode(thd, |thd| {
            expressions.unpack_value_generator(thd, &check.check_clause, GENERATED)
        });
        thd.pop_internal_handler();
        let item = item?;
        check.check_clause = expressions.print(thd, item);
        check.check_clause_utf8 = convert_and_print(&check.check_clause);
    }
    Ok(())
}

/// The same for a description whose table is not open.
pub fn print_as_resolved(thd: &mut Thd, def: &mut dd::Table) -> Result<(), Reported> {
    let has_expression = |c: &dd::Column| c.is_generated() || !c.default_option.is_empty();
    if def.check_constraints.is_empty() && !def.columns.iter().any(has_expression) {
        return Ok(());
    }
    let whole: Arc<dyn std::any::Any + Send + Sync> = Arc::new(def.clone());
    let share = unpack_table(thd, &whole)?.share.clone();
    print_resolved(thd, &share, def)
}

/// Gives a table that was opened what its expressions are computed with.
pub fn open_generators(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    if has_expressions(&table.share) {
        table.generators = Some(Box::new(Expressions::new(thd, &table.share)?));
    }
    open_partitioning(thd, table)
}

/// `handler::my_prepare_gcolumn_template`: the table that a description tells of, with its expressions. The engine opens nothing.
pub fn unpack_table(thd: &mut Thd, def: &Arc<dyn std::any::Any + Send + Sync>) -> Result<Table, Reported> {
    let def = def.clone().downcast::<dd::Table>().expect("a description");
    let path = build_table_filename(&def.schema_ref, &def.name, "", 0);
    let hton = ha_resolve_by_name(&def.engine)
        .ok_or_else(|| thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&def.engine).into()]))?;
    let share = open_table_def(thd, &def, &open_as(&def.schema_ref, &def.name, &path), hton)?;
    let mut table = Table::new(Arc::new(set_base_columns(thd, share)?));
    open_generators(thd, &mut table)?;
    Ok(table)
}

/// What an error calls the place of a name, but for defaults
const GENERATED: &str = "generated column function";

impl Expressions {
    fn empty(share: &Arc<TableShare>) -> Expressions {
        Expressions {
            items: Items::default(),
            tables: OpenTables {
                tables: vec![Some(Box::new(Table::new(share.clone())))],
            },
            generated: Vec::new(),
            defaults: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn new(thd: &mut Thd, share: &Arc<TableShare>) -> Result<Expressions, Reported> {
        let mut all = Expressions::empty(share);
        with_parse_mode(thd, |thd| all.unpack(thd, share))?;
        Ok(all)
    }

    /// `Value_generator::print_expr`
    fn print(&self, thd: &mut Thd, item: ItemId) -> Vec<u8> {
        print_expr(thd, &self.items, item)
    }

    fn unpack(&mut self, thd: &mut Thd, share: &TableShare) -> Result<(), Reported> {
        for field in &share.fields {
            if let Some(generator) = &field.gcol_info {
                let item = self.unpack_value_generator(thd, &generator.expr, GENERATED)?;
                self.generated.push((field.field_index, item));
            }
            if let Some(generator) = &field.default_val_expr {
                let item = self.unpack_value_generator(thd, &generator.expr, "default value expression")?;
                self.defaults.push((field.field_index, item));
            }
        }
        for (name, expr) in enforced_checks(share) {
            let item = self.unpack_value_generator(thd, expr, GENERATED)?;
            if let ItemKind::Func(func) = &self.items[item].kind
                && let Some(valid) = func.imp.as_any().downcast_ref::<ItemFuncJsonSchema>()
            {
                valid.in_check_constraint.set(!valid.report);
            }
            self.checks.push(Check {
                name: name.to_owned(),
                item,
                base_columns: self.base_columns(item),
            });
        }
        Ok(())
    }

    /// `unpack_value_generator`, `fix_value_generator_fields`
    fn unpack_value_generator(&mut self, thd: &mut Thd, expr: &[u8], place: &str) -> Result<ItemId, Reported> {
        let text = [b"parse_gcol_expr (", expr, b")"].concat();
        let options = ParserOptions {
            selector: GrammarSelector::GeneratedColumn,
            charset: &parser::client_charset::Utf8mb4,
            ..parser_options(thd)?
        };
        let (parsed, _) = parse_sql(thd, &text, &options)?;
        let Statement::Partial(PartialTree::Expression(tree)) = parsed.statement else {
            unreachable!("the selector asks for an expression");
        };
        let mut lex = Lex {
            text: parsed.cpp.text(&text).into(),
            ..Default::default()
        };
        let mut r = Resolver {
            thd,
            items: &mut self.items,
            tables: &mut self.tables,
            lex: &mut lex,
        };
        let block = r.new_top_level_query()?;
        let mut item = r.itemize(&mut ParseContext::new(block), tree)?;
        let mut names = Vec::new();
        r.items.walk(item, Walk::Prefix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                names.push((id, String::from_utf8_lossy(&f.ident.field_name).into_owned()));
            }
            false
        });
        for (id, name) in names {
            let fields = &r.tables[TABLE].share.fields;
            let Some(number) = fields.iter().position(|f| same_ident(&f.field_name, &name)) else {
                let args = [(&name).into(), place.into()];
                return Err(r.thd.my_error(ER_BAD_FIELD_ERROR, &args));
            };
            r.items.set_field(id, TABLE, &r.tables[TABLE], number as u16);
        }
        // A function that makes a text has it in the character set of the table, whatever the session's is.
        let of_table = r.tables[TABLE].share.table_charset.number as u16;
        let connection = &mut r.thd.variables.collation_connection;
        let saved = std::mem::replace(connection, session::charset::CollationId(of_table));
        let fixed = r.fix_fields(&mut item);
        r.thd.variables.collation_connection = saved;
        fixed?;
        Ok(item)
    }

    /// `register_base_columns`: the columns that an expression reads, and those that its virtual columns are computed from.
    fn base_columns(&self, item: ItemId) -> Bitmap {
        let fields = &self.tables[TABLE].share.fields;
        let mut all = self.named_columns(item);
        let mut waiting: Vec<u32> = all.iter().collect();
        while let Some(column) = waiting.pop() {
            let generated = self.generated.iter().find(|g| u32::from(g.0) == column);
            let Some(&(_, item)) = generated.filter(|_| fields[column as usize].is_virtual_gcol()) else {
                continue;
            };
            for base in self
                .named_columns(item)
                .iter()
                .filter(|&c| !all.is_set(c))
                .collect::<Vec<_>>()
            {
                all.set(base);
                waiting.push(base);
            }
        }
        all
    }

    fn named_columns(&self, item: ItemId) -> Bitmap {
        let mut columns = Bitmap::new(self.tables[TABLE].share.fields.len() as u32);
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind {
                columns.set(f.field_index.into());
            }
            false
        });
        columns
    }

    /// Lends the row to the items while `f` runs.
    fn with_row<T>(&mut self, thd: &mut Thd, row: &mut Record, f: impl FnOnce(&mut EvalContext) -> T) -> T {
        std::mem::swap(row, &mut self.tables[TABLE].record[0]);
        let result = f(&mut EvalContext {
            thd,
            items: &self.items,
            tables: &mut self.tables,
            services: &NoServices,
        });
        std::mem::swap(row, &mut self.tables[TABLE].record[0]);
        result
    }
}

/// Computes a column from its expression.
fn save(cx: &mut EvalContext, column: u16, item: ItemId) -> Result<(), Reported> {
    let share = cx.tables[TABLE].share.clone();
    let field = &share.fields[column as usize];
    let names = FunctionalIndexErrorHandler::of_field(cx.thd, &share, field);
    let is_hidden = names.is_some();
    if let Some(names) = names {
        cx.thd.push_internal_handler(names);
    }
    let _ = cx.save_in_field(item, field, Place::Table(TABLE, 0), Saving::default());
    if is_hidden {
        cx.thd.pop_internal_handler();
    }
    cx.thd.check_error()
}

impl ValueGenerators for Expressions {
    /// `update_generated_columns`
    fn update_generated_columns(
        &mut self,
        thd: &mut Thd,
        row: &mut Record,
        columns: &Bitmap,
        virtual_only: bool,
    ) -> Result<(), Reported> {
        let share = self.tables[TABLE].share.clone();
        let wanted = |column: u16| {
            columns.is_set(column.into()) && !(virtual_only && !share.fields[column as usize].is_virtual_gcol())
        };
        let generated: Vec<_> = self.generated.iter().copied().filter(|g| wanted(g.0)).collect();
        if generated.is_empty() {
            return Ok(());
        }
        self.with_row(thd, row, |cx| {
            generated.iter().try_for_each(|&(column, item)| save(cx, column, item))
        })
    }

    fn expression(&self, column: u16) -> Option<(&dyn std::any::Any, u32)> {
        let item = self.generated.iter().find(|g| g.0 == column)?.1;
        Some((&self.items, item.0))
    }

    fn store_default(&mut self, thd: &mut Thd, row: &mut Record, column: u16) -> Result<(), Reported> {
        let default = self.defaults.iter().find(|d| d.0 == column);
        let &(column, item) = default.expect("the column has such a default");
        self.with_row(thd, row, |cx| save(cx, column, item))
    }

    /// `invoke_table_check_constraints`
    fn check_constraints(&mut self, thd: &mut Thd, row: &mut Record, changed: Option<&Bitmap>) -> Result<(), Reported> {
        let is_asked = |c: &&Check| changed.is_none_or(|changed| c.base_columns.overlaps(changed));
        let checks: Vec<_> = self.checks.iter().filter(is_asked).map(|c| c.item).collect();
        for item in checks {
            let holds = self.with_row(thd, row, |cx| cx.val_bool(item));
            if thd.check_error().is_err() {
                thd.da().reset_status();
            } else if !matches!(holds, Ok(Some(false))) {
                continue;
            }
            let check = self.checks.iter().find(|c| c.item == item);
            let name = check.map_or(String::new(), |c| c.name.clone());
            return Err(thd.my_error(ER_CHECK_CONSTRAINT_VIOLATED, &[(&name).into()]));
        }
        Ok(())
    }
}

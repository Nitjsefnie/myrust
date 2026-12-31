// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/dd_view.cc (fill_dd_view_definition and what it calls), sql/sql_view.cc (the text in mysql_register_view).

//! What the dictionary keeps of a resolved view.

use super::columns::view_fields;
use crate::value_generator::with_parse_mode;
use dd::dd_table::{DEFAULT_CATALOG_NAME, fill_dd_columns_from_create_fields};
use dd::{View, ViewTable};
use handler::TmpTableType;
use item::QueryExpressionId;
use item::{Printer, QT_HIDE_ROLLUP_FUNCTIONS, QT_TO_ARGUMENT_CHARSET, QT_TO_SYSTEM_CHARSET, QT_WITHOUT_INTRODUCERS};
use parser::ViewAlgorithm;
use query::Resolver;
use session::Reported;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info, my_charset_utf8mb4_0900_ai_ci};

/// The query of a view as it is parsed again, and as `information_schema.VIEWS` shows it.
pub struct ViewText {
    pub definition: Vec<u8>,
    pub definition_utf8: Vec<u8>,
}

impl ViewText {
    /// Of a view that can be merged ORDER BY has the expressions, not their names.
    pub fn print(r: &mut Resolver, unit: QueryExpressionId, algorithm: ViewAlgorithm) -> ViewText {
        if r.lex.is_mergeable(unit) && algorithm != ViewAlgorithm::Temptable {
            let block = r.lex[unit].query_blocks[0];
            r.lex[block].order_list.iter_mut().for_each(|o| o.used_alias = None);
        }
        let (lex, items) = (&*r.lex, &*r.items);
        with_parse_mode(r.thd, |thd| {
            let print = |query_type| {
                let mut out = Vec::new();
                lex.print(&mut Printer::new(items, thd, &mut out, query_type), unit);
                out
            };
            ViewText {
                definition: print(QT_TO_ARGUMENT_CHARSET | QT_HIDE_ROLLUP_FUNCTIONS),
                definition_utf8: print(QT_TO_SYSTEM_CHARSET | QT_WITHOUT_INTRODUCERS),
            }
        })
    }

    /// The definition is kept in the character set of the client that made the view.
    fn in_charset(&self, client: &'static CharsetInfo) -> Vec<u8> {
        if client.csname == system_charset_info.csname || client.csname == my_charset_utf8mb4_0900_ai_ci.csname {
            return self.definition.clone();
        }
        let mut out = Vec::new();
        strings::copy_and_convert(&mut out, client, &self.definition, my_charset_utf8mb4_0900_ai_ci);
        out
    }
}

/// `fill_dd_view_definition`: the caller has set the name, the options and who made it.
pub fn fill_dd_view_definition(r: &mut Resolver, view: &mut View, text: ViewText) -> Result<(), Reported> {
    let client = session::charset::CollationId(view.client_collation_id as u16).get();
    view.definition = text.in_charset(client.unwrap_or(system_charset_info));
    view.definition_utf8 = String::from_utf8_lossy(&text.definition_utf8).into_owned();
    view.options.remove("materialization_engine");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = dd::utils::my_time_t_to_ull_datetime(now.map_or(0, |d| d.as_secs()));
    let part = |divisor: u64, modulus: u64| now / divisor % modulus;
    let timestamp = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        part(10_000_000_000, 10_000),
        part(100_000_000, 100),
        part(1_000_000, 100),
        part(10_000, 100),
        part(100, 100),
        part(1, 100)
    );
    view.options.set("timestamp", timestamp);
    view.options.set_bool("view_valid", true);
    view.options.set("view_type", "SQL");
    let mode = std::mem::replace(&mut r.thd.variables.sql_mode, 0);
    let columns =
        view_fields(r, &view.column_names).and_then(|fields| fill_dd_columns_from_create_fields(r.thd, &fields));
    r.thd.variables.sql_mode = mode;
    view.columns = columns?;
    view.tables = view_tables(r);
    Ok(())
}

/// `fill_dd_view_tables`: each once, and not those below another view.
fn view_tables(r: &Resolver) -> Vec<ViewTable> {
    let mut tables: Vec<ViewTable> = Vec::new();
    for &id in &r.lex.query_tables {
        let t = &r.lex[id];
        let is_name = t.is_view || t.derived.is_none() && !t.is_recursive_reference && t.common_table_expr.is_none();
        let open = r.tables.tables.get(id.0 as usize).and_then(Option::as_ref);
        let is_temporary = !t.is_view && open.is_some_and(|table| table.share.tmp_table != TmpTableType::NoTmpTable);
        if !is_name || t.referencing_view.is_some() || is_temporary {
            continue;
        }
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let (table_schema, table_name) = (text(&t.db), text(&t.table_name));
        if tables
            .iter()
            .any(|v| v.table_schema == table_schema && v.table_name == table_name)
        {
            continue;
        }
        tables.push(ViewTable {
            table_catalog: DEFAULT_CATALOG_NAME.into(),
            table_schema,
            table_name,
        });
    }
    tables
}

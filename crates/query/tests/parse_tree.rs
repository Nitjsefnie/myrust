//! From text to a resolved query, without tables: the names of the columns, or the error MySQL 9.7.4 answers with.

use item::*;
use parser::{ParserOptions, Statement, parse};
use query::*;
use session::Thd;

fn prepare(sql: &str) -> Result<String, String> {
    let (mut thd, mut items, mut tables) = (Thd::new(1), Items::default(), OpenTables::default());
    thd.set_query(Some(sql.as_bytes().into()));
    let parsed = parse(sql.as_bytes(), &ParserOptions::default()).expect("it parses");
    let mut lex = Lex {
        text: sql.as_bytes().into(),
        param_positions: parsed.param_list,
        yacc_lock_type: handler::ThrLockType::ReadDefault,
        ..Default::default()
    };
    let mut resolver = Resolver {
        thd: &mut thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let (Statement::Select(select) | Statement::Do(select)) = parsed.statement else {
        panic!("{sql}: {:?}", parsed.statement);
    };
    let result = resolver.new_top_level_query().and_then(|_| {
        resolver.contextualize_select(*select)?;
        let unit = resolver.lex.unit.unwrap();
        resolver.prepare_expression(unit, 0, 0)
    });
    if result.is_err() {
        let e = thd.da().error().expect("it was reported");
        return Err(format!(
            "{} {}",
            e.mysql_errno,
            String::from_utf8_lossy(&e.message_text)
        ));
    }
    let first = lex[lex.unit.unwrap()].query_blocks[0];
    let visible = lex[first].fields.iter().filter(|&&i| !items[i].base.hidden);
    let names = visible.map(|&i| String::from_utf8_lossy(items[i].base.item_name.as_bytes()).into_owned());
    Ok(names.collect::<Vec<_>>().join("|"))
}

#[test]
fn select_without_tables() {
    for (sql, expected) in [
        ("select 1+ 2, 'a' 'b', 3 as x, NULL", Ok("1+ 2|a|x|NULL")),
        ("select 1 as a, 2 order by A", Ok("a|2")),
        ("(select 1 limit 2) limit 1", Ok("1")),
        ("select 1 where 1 = 1 and 2 in (1,2) or not 3", Ok("1")),
        ("select (select 1), exists(select 2)", Ok("(select 1)|exists(select 2)")),
        ("select a", Err("1054 Unknown column 'a' in 'field list'")),
        ("select (select a)", Err("1054 Unknown column 'a' in 'field list'")),
        ("select 1 having b", Err("1054 Unknown column 'b' in 'having clause'")),
        ("select 1 order by 2", Err("1054 Unknown column '2' in 'order clause'")),
        ("select all distinct 1", Err("1221 Incorrect usage of ALL and DISTINCT")),
        ("select 1 from t1", Err("1046 No database selected")),
        ("select 1 from d.t, d.t", Err("1066 Not unique table/alias: 't'")),
        (
            "select 1 in (select 1 limit 1)",
            Err("1235 This version of MySQL doesn't yet support 'LIMIT & IN/ALL/ANY/SOME subquery'"),
        ),
        (
            "select (select sql_calc_found_rows 1)",
            Err("1234 Incorrect usage/placement of 'SQL_CALC_FOUND_ROWS'"),
        ),
        ("select (1,2)", Err("1241 Operand should contain 1 column(s)")),
    ] {
        assert_eq!(prepare(sql).as_deref().map_err(String::as_str), expected, "{sql}");
    }
}

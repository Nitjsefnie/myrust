// Copyright (c) 2026, Oracle and/or its affiliates.

//! The shape of the trees, and the errors that the actions of the grammar raise, with MySQL 9.7.4's own texts.

use parser::*;

fn select(text: &str) -> PtQueryExpression {
    match parse(text.as_bytes(), &ParserOptions::default()).unwrap().statement {
        Statement::Select(select) => match select.qe.into_inner().kind {
            QueryExpressionBodyKind::QueryExpression(expression) => expression,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_select() {
    let query = select(
        "select distinct a.b x, 1+2*3 from t1 a join t2 join t3 on 1 where a and b and c order by 1 desc limit 5,6",
    );
    assert_eq!(query.order.unwrap().value[0].direction, EnumOrder::Desc);
    assert!(query.limit.unwrap().is_offset_first);
    let QueryExpressionBodyKind::QuerySpecification(block) = query.body.into_inner().kind else {
        panic!()
    };
    assert_eq!(block.options, SELECT_DISTINCT);
    // `1+2*3`, whose name is its text.
    let PtExprKind::ExprWithAlias { expr, expr_loc, alias } = &block.item_list.value[1].kind else {
        panic!()
    };
    assert_eq!((expr_loc.start, expr_loc.end, alias.is_none()), (23, 28, true));
    let PtExprKind::Func { class, args } = &expr.kind else {
        panic!()
    };
    assert_eq!(*class, FuncClass::ItemFuncPlus);
    assert!(matches!(
        args[1].kind,
        PtExprKind::Func {
            class: FuncClass::ItemFuncMul,
            ..
        }
    ));
    // One AND of three, and the cross join below the join with a condition.
    let PtExprKind::Func { class, args } = &block.opt_where_clause.as_ref().unwrap().kind else {
        panic!()
    };
    assert_eq!((*class, args.len()), (FuncClass::ItemCondAnd, 3));
    let TableReferenceKind::JoinedTable(join) = &block.from_clause[0].kind else {
        panic!()
    };
    assert!(matches!(join.condition, JoinCondition::On(_)));
    let TableReferenceKind::JoinedTable(cross) = &join.left.kind else {
        panic!()
    };
    assert!(matches!(cross.condition, JoinCondition::None));
}

/// Neither building nor freeing a deep tree needs a deep stack.
#[test]
fn a_long_sum() {
    let query = select(&format!("select 1{}", "+1".repeat(100_000)));
    drop(query);
}

#[test]
fn errors_of_actions() {
    for (text, error) in [
        ("", "1065 Query was empty"),
        (
            "select 1 = all (select 1) from (select 1)",
            "1248 Every derived table must have its own alias",
        ),
        ("select 1 <=> all (select 1)", "1064 near '<=> all (select 1)'"),
        (
            "select cast(1 as decimal(0,5))",
            "1427 For float(M,D), double(M,D) or decimal(M,D), M must be >= D (column '').",
        ),
        (
            "select cast(1 as decimal(66))",
            "1426 Too-big precision 66 specified for '1'. Maximum is 65.",
        ),
        (
            "select cast(1 as time(7))",
            "1426 Too-big precision 7 specified for 'CAST'. Maximum is 6.",
        ),
        ("select @@global.session.x", "1064 near 'session.x'"),
        ("select 1 collate nix", "1273 Unknown collation: 'nix'"),
        ("select convert(1 using nix)", "1115 Unknown character set: 'nix'"),
        (
            "select json_duality_object('a':1)",
            "6484 JSON_DUALITY_OBJECT() can only be used to define a JSON duality view.",
        ),
    ] {
        let message = parse(text.as_bytes(), &ParserOptions::default()).unwrap_err().message;
        let said = String::from_utf8(message.to_text()).unwrap();
        let (code, wanted) = error.split_once(' ').unwrap_or((error, ""));
        assert!(
            message.code.to_string() == code && said.contains(wanted),
            "{text}: {} {said}",
            message.code
        );
    }
}

// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! What the tests share.
#![allow(dead_code)]

use handler::{BINARY_FLAG, FieldType, NOT_NULL_FLAG, UNSIGNED_FLAG};
use item::item_cmpfunc::*;
use item::item_create::{create_native, create_temporal_literal, find_native_function_builder};
use item::item_func::{ItemFuncMinus, ItemFuncPlus};
use item::*;
use session::{Reported, Thd};
use strings::my_charset_utf8mb4_0900_ai_ci;

/// The expressions of the tests have no names.
pub struct NoNames;

impl NameResolver for NoNames {
    /// A column of the only table.
    fn resolve_field(
        &mut self,
        _: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported> {
        let table = &tables[TableId(0)];
        let name = items[*item].base.item_name.as_bytes();
        let found = table.share.fields.iter().position(|f| f.field_name.as_bytes() == name);
        let index = found.expect("the column is in the table");
        items.set_field(*item, TableId(0), table, index as u16);
        items[*item].base.used_tables = 1;
        if let ItemKind::Field(f) = &mut items[*item].kind {
            f.ident.db_name = Some(table.share.db.as_bytes().into());
            f.ident.table_name = Some(table.share.table_name.as_bytes().into());
        }
        Ok(())
    }
    fn resolve_ref(&mut self, _: &mut Thd, _: &mut Items, _: &mut OpenTables, _: &mut ItemId) -> Result<(), Reported> {
        unreachable!()
    }
    fn resolve_subquery(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!()
    }
    fn init_sum_func_check(&mut self, _: &mut Thd, _: &mut Items, _: ItemId) -> Result<(), Reported> {
        Ok(())
    }
    fn check_sum_func(&mut self, _: &mut Thd, _: &mut Items, _: &mut ItemId) -> Result<(), Reported> {
        Ok(())
    }
}

/// Reads an expression of the tests, with the precedence of MySQL's grammar, and makes its items: what crate `query` does from the parse tree.
pub struct ExpressionParser<'a, 'b> {
    cx: &'a mut ResolveContext<'b>,
    tokens: Vec<String>,
    at: usize,
}

type Made = Result<ItemId, Reported>;

fn tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let end = if first == '\'' {
            let mut escaped = false;
            let close = rest[1..].find(|c| {
                let end = c == '\'' && !escaped;
                escaped = c == '\\' && !escaped;
                end
            });
            close.expect("the string ends") + 2
        } else if word(first) {
            let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
            // 1e-1
            let exponent = first.is_ascii_digit() && !rest.starts_with("0x") && rest[..end].ends_with('e');
            let sign = exponent && rest[end..].starts_with(['-', '+']);
            if sign {
                end + 1 + rest[end + 1..].find(|c| !word(c)).unwrap_or(rest.len() - end - 1)
            } else {
                end
            }
        } else {
            ["<=>", "<>", "<=", ">="]
                .iter()
                .find(|op| rest.starts_with(**op))
                .map_or(1, |op| op.len())
        };
        tokens.push(rest[..end].to_owned());
        rest = rest[end..].trim_start();
    }
    tokens
}

impl<'a, 'b> ExpressionParser<'a, 'b> {
    pub fn parse(cx: &'a mut ResolveContext<'b>, text: &str) -> Made {
        let mut p = ExpressionParser {
            cx,
            tokens: tokens(text),
            at: 0,
        };
        let item = p.expr()?;
        assert_eq!(p.at, p.tokens.len(), "{text} is read to its end");
        Ok(item)
    }

    fn peek(&self, word: &str) -> bool {
        self.tokens.get(self.at).is_some_and(|t| t.eq_ignore_ascii_case(word))
    }

    fn take(&mut self, word: &str) -> bool {
        let found = self.peek(word);
        self.at += found as usize;
        found
    }

    fn expect(&mut self, word: &str) {
        assert!(self.take(word), "{word} at {} of {:?}", self.at, self.tokens);
    }

    fn func(&mut self, imp: impl FuncImpl + 'static, args: &[ItemId]) -> ItemId {
        self.cx.items.add(Item::func(Box::new(imp), args.iter().copied()))
    }

    fn cond(&mut self, is_and: bool, a: ItemId, b: ItemId) -> ItemId {
        let list = [a, b].map(|id| self.cx.items.make_condition(id)).to_vec();
        self.cx.items.new_cond(is_and, list)
    }

    fn expr(&mut self) -> Made {
        let mut left = self.xor()?;
        while self.take("OR") {
            let right = self.xor()?;
            left = self.cond(false, left, right);
        }
        Ok(left)
    }

    fn xor(&mut self) -> Made {
        let mut left = self.and()?;
        while self.take("XOR") {
            let right = self.and()?;
            let args = [left, right].map(|id| self.cx.items.make_condition(id));
            left = self.func(ItemFuncXor, &args);
        }
        Ok(left)
    }

    fn and(&mut self) -> Made {
        let mut left = self.not()?;
        while self.take("AND") {
            let right = self.not()?;
            left = self.cond(true, left, right);
        }
        Ok(left)
    }

    fn not(&mut self) -> Made {
        if self.take("NOT") {
            let item = self.not()?;
            return Ok(self.cx.items.truth_test(item, BoolTest::Negated));
        }
        let left = self.bool_pri()?;
        if !self.take("IS") {
            return Ok(left);
        }
        let not = self.take("NOT");
        if self.take("NULL") {
            return Ok(self.func(ItemFuncIsnull::new(not), &[left]));
        }
        let of_true = self.take("TRUE");
        if !of_true {
            self.expect("FALSE");
        }
        let test = match (of_true, not) {
            (true, false) => BoolTest::IsTrue,
            (true, true) => BoolTest::NotTrue,
            (false, false) => BoolTest::IsFalse,
            (false, true) => BoolTest::NotFalse,
        };
        Ok(self.cx.items.truth_test(left, test))
    }

    fn bool_pri(&mut self) -> Made {
        let mut left = self.predicate()?;
        const OPS: [(&str, Functype); 7] = [
            ("=", Functype::Eq),
            ("<=>", Functype::Equal),
            ("<>", Functype::Ne),
            ("<", Functype::Lt),
            ("<=", Functype::Le),
            (">=", Functype::Ge),
            (">", Functype::Gt),
        ];
        while let Some(&(_, op)) = OPS.iter().find(|(name, _)| self.peek(name)) {
            self.at += 1;
            let right = self.predicate()?;
            left = self.cx.items.new_comparison(self.cx.thd, op, left, right)?;
        }
        Ok(left)
    }

    fn predicate(&mut self) -> Made {
        let left = self.sum()?;
        let not = self.take("NOT");
        if self.take("IN") {
            self.expect("(");
            let mut args = self.list()?;
            args.insert(0, left);
            // `Item_func_in` of one value is a comparison (`PTI_handle_sql2003_note184_exception`).
            if args.len() == 2 {
                let op = if not { Functype::Ne } else { Functype::Eq };
                return Ok(self.func(ItemFuncComparison::new(op), &args));
            }
            return Ok(self.func(ItemFuncIn::new(not), &args));
        }
        if self.take("BETWEEN") {
            let low = self.sum()?;
            self.expect("AND");
            let high = self.predicate()?;
            return Ok(self.func(ItemFuncBetween::new(not), &[left, low, high]));
        }
        if self.take("LIKE") {
            let mut args = vec![left, self.sum()?];
            if self.take("ESCAPE") {
                args.push(self.sum()?);
            }
            let like = self.func(ItemFuncLike::default(), &args);
            return Ok(if not {
                self.cx.items.truth_test(like, BoolTest::Negated)
            } else {
                like
            });
        }
        assert!(!not, "NOT without a predicate");
        Ok(left)
    }

    fn sum(&mut self) -> Made {
        let mut left = self.simple()?;
        loop {
            left = if self.take("+") {
                let right = self.simple()?;
                self.func(ItemFuncPlus, &[left, right])
            } else if self.take("-") {
                let right = self.simple()?;
                self.func(ItemFuncMinus, &[left, right])
            } else {
                return Ok(left);
            };
        }
    }

    /// To the closing parenthesis.
    fn list(&mut self) -> Result<Vec<ItemId>, Reported> {
        let mut list = Vec::new();
        while !self.take(")") {
            list.push(self.expr()?);
            if !self.take(",") {
                self.expect(")");
                break;
            }
        }
        Ok(list)
    }

    fn case(&mut self) -> Made {
        let first = if self.peek("WHEN") { None } else { Some(self.expr()?) };
        let mut cases = Vec::new();
        while self.take("WHEN") {
            let when = self.expr()?;
            self.expect("THEN");
            cases.push((when, self.expr()?));
        }
        let otherwise = if self.take("ELSE") { Some(self.expr()?) } else { None };
        self.expect("END");
        Ok(self.cx.items.add(ItemFuncCase::item(&cases, first, otherwise)))
    }

    fn simple(&mut self) -> Made {
        let token = self.tokens[self.at].clone();
        self.at += 1;
        if token == "-" {
            // A literal of the tests: the function itself is not ported yet.
            let digits = self.tokens[self.at].clone();
            self.at += 1;
            let mut item = Item::int(
                -digits.parse::<i64>().expect("a small number"),
                false,
                digits.len() as u32 + 1,
            );
            item.base.item_name.set(format!("-{digits}").as_bytes());
            return Ok(self.cx.items.add(item));
        }
        if token == "(" {
            let list = self.list()?;
            if let [one] = list[..] {
                return Ok(one);
            }
            return Ok(self.cx.items.add(Item {
                base: ItemBase::default(),
                kind: ItemKind::Row(list),
            }));
        }
        let upper = token.to_uppercase();
        if ["DATE", "TIME", "TIMESTAMP"].contains(&&*upper) {
            let data_type = match &*upper {
                "DATE" => FieldType::Date,
                "TIME" => FieldType::Time,
                _ => FieldType::Datetime,
            };
            let text = self.tokens[self.at].trim_matches('\'').as_bytes().to_vec();
            self.at += 1;
            let text = SqlString::from_vec(text, my_charset_utf8mb4_0900_ai_ci);
            let item = create_temporal_literal(self.cx.thd, &text, data_type)?;
            return Ok(self.cx.items.add(item));
        }
        if upper == "CASE" {
            return self.case();
        }
        if !self.take("(") {
            return Ok(self.cx.items.add(literal(&token)));
        }
        let args = self.list()?;
        Ok(match &*upper {
            "IF" => self.func(ItemFuncIf, &args),
            "COALESCE" => self.func(ItemFuncCoalesce("coalesce"), &args),
            "INTERVAL" => self.func(ItemFuncInterval::default(), &args),
            _ => {
                let mut at = self.at - 1;
                // `PTI_udf_expr`: an argument of a function called by name is named after its text.
                for &arg in args.iter().rev() {
                    let start = self.tokens[..at]
                        .iter()
                        .rposition(|t| t == "," || t == "(")
                        .unwrap_or(0)
                        + 1;
                    if self.cx.base(arg).item_name.name.is_none() {
                        let name = self.tokens[start.min(at)..at].concat();
                        self.cx.items[arg].base.item_name.set(name.as_bytes());
                    }
                    at = start.saturating_sub(1);
                }
                let builder = find_native_function_builder(token.as_bytes()).expect("the function is known");
                return create_native(self.cx, builder, token.as_bytes(), &args, false);
            }
        })
    }
}

/// The literal as the grammar makes it.
pub fn literal(text: &str) -> Item {
    if text.starts_with(|c: char| c.is_ascii_lowercase()) && !text.starts_with("b'") {
        return Item::field(ItemIdent {
            field_name: text.as_bytes().into(),
            ..Default::default()
        });
    }
    let quoted = |s: &str| s.trim_matches('\'').replace("\\\\", "\\").into_bytes();
    if text == "NULL" {
        Item::null()
    } else if text == "TRUE" {
        Item::bool(true)
    } else if let Some(digits) = text.strip_prefix("0x") {
        Item::hex(digits.as_bytes())
    } else if let Some(digits) = text.strip_prefix('b') {
        Item::bin(&quoted(digits))
    } else if text.starts_with('\'') {
        Item::string(quoted(text), my_charset_utf8mb4_0900_ai_ci, Derivation::Coercible)
    } else if text.contains('e') {
        Item::float_literal(text.as_bytes()).unwrap()
    } else if text.contains('.') || text.len() > 20 {
        Item::decimal_literal(text.as_bytes())
    } else {
        Item::int_literal(text.as_bytes(), text.parse::<i64>().is_err())
    }
}

/// Value, error, warnings, type, length, decimals and flags: a line of a file made by `tools/expression_cases.py` without the expression.
fn evaluate(thd: &mut Thd, expression: &str, tables: &mut OpenTables) -> [String; 7] {
    let mut items = Items::default();
    let mut cx = ResolveContext {
        thd,
        items: &mut items,
        tables,
        names: &mut NoNames,
        view_context_analysis: false,
    };
    let mut value = SqlString::default();
    let result = ExpressionParser::parse(&mut cx, expression).and_then(|mut id| {
        cx.fix_fields(&mut id)?;
        Ok((id, cx.eval().val_str(id, &mut value)?))
    });
    let da = thd.da();
    let of = |severity| {
        let conditions = da.conditions.iter().filter(|c| c.severity == severity);
        let texts = conditions.map(|c| format!("{} {}", c.mysql_errno, String::from_utf8_lossy(&c.message_text)));
        texts.collect::<Vec<_>>().join("|")
    };
    let (error, warnings) = (of(session::Severity::Error), of(session::Severity::Warning));
    da.reset_status();
    da.reset_conditions();
    let Ok((id, some)) = result else {
        return ["".into(), error, warnings, "".into(), "".into(), "".into(), "".into()];
    };
    let field = items.make_field(id);
    let type_name = match field.field_type {
        FieldType::Varchar => "VAR_STRING".into(),
        t => format!("{t:?}").to_uppercase(),
    };
    let value = some.map_or("NULL".into(), |()| {
        String::from_utf8_lossy(value.as_bytes())
            .replace('\0', "")
            .trim_end()
            .to_owned()
    });
    let mut flags = Vec::new();
    for (flag, name) in [
        (NOT_NULL_FLAG, "NOT_NULL"),
        (UNSIGNED_FLAG, "UNSIGNED"),
        (BINARY_FLAG, "BINARY"),
    ] {
        if field.flags & flag != 0 {
            flags.push(name);
        }
    }
    // `Protocol::send_field_metadata`: as long as it can be in the character set of the client.
    let cs = items.charset_for_protocol(id);
    let length = if cs == my_charset_bin {
        field.length
    } else {
        field.length / cs.mbmaxlen * 4
    };
    let (length, decimals) = (length.to_string(), field.decimals.to_string());
    [value, error, warnings, type_name, length, decimals, flags.join(" ")]
}

/// Evaluates every expression of the file and compares with what MySQL said.
pub fn check_file(cases: &str) {
    check_file_with(cases, &mut OpenTables::default(), |_, _, _| {});
}

/// The same for expressions of the columns of a table: `load` puts the row of that number, which stands behind the expression, in its place.
pub fn check_file_with(cases: &str, tables: &mut OpenTables, load: impl Fn(&mut Thd, &mut OpenTables, usize)) {
    let mut thd = Thd::new(1);
    // As `tools/expression_cases.py` sets them.
    thd.variables.time_zone = Some(b"+00:00"[..].into());
    thd.user_time = 1_600_000_000_000_000;
    thd.set_time();
    let mut wrong = Vec::new();
    for line in cases.lines() {
        let mut f: Vec<&str> = line.split('\t').collect();
        f.resize(8, "");
        // The client adds NUM by the type, and prints nothing for no flag at all.
        let flags = f[7]
            .split(' ')
            .filter(|w| ["NOT_NULL", "UNSIGNED", "BINARY"].contains(w));
        let flags = flags.collect::<Vec<_>>().join(" ");
        let expected = [f[1], f[2], f[3], f[4], f[5], f[6], &flags];
        let expression = match f[0].split_once(" @") {
            Some((expression, row)) => {
                load(&mut thd, tables, row.parse().expect("the number of a row"));
                expression
            }
            None => f[0],
        };
        let got = evaluate(&mut thd, expression, tables);
        if got != expected {
            wrong.push(format!("{}\n  MySQL {expected:?}\n  ours  {got:?}", f[0]));
        }
    }
    let first = wrong
        .iter()
        .take(std::env::var("SHOW").map_or(25, |n| n.parse().expect("a number")))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wrong.is_empty(),
        "{} of {} differ:\n{first}",
        wrong.len(),
        cases.lines().count()
    );
}

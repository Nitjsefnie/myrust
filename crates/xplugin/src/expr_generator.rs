// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/expr_generator.cc, plugin/x/src/json_utils.cc.

//! Expressions of the CRUD messages as SQL.

use crate::messages::*;
use crate::mysql_function_names::*;
use crate::query_string_builder::{QueryStringBuilder, gcvt};
use crate::xpl_error::*;
use mysys::dtoa::GcvtArg;

/// `Octets_content_type`
pub const CT_PLAIN: u32 = 0;
const CT_GEOMETRY: u32 = 1;
pub const CT_JSON: u32 = 2;
const CT_XML: u32 = 3;

/// `Placeholder_info`: the number of an argument of a prepared statement, and whether it has to be JSON
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placeholder {
    pub id: u32,
    pub is_json: bool,
}

/// `Expression_generator`
pub struct Generator<'a> {
    pub qb: &'a mut QueryStringBuilder,
    pub args: &'a [Scalar],
    default_schema: &'a [u8],
    is_relational: bool,
    /// Those of a statement that is prepared
    pub placeholders: Option<&'a mut Vec<Placeholder>>,
}

fn bad(error: u32, message: &str) -> ErrorCode {
    ErrorCode::new(error, message)
}

pub fn document_model_is_table(model: Option<DataModel>) -> bool {
    model == Some(DataModel::Table)
}

/// `quote_json_if_needed`
fn quote_json_if_needed(name: &[u8]) -> Vec<u8> {
    let is_word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
    if name.iter().all(is_word) && !name.first().is_some_and(u8::is_ascii_digit) {
        return name.to_vec();
    }
    let mut out = vec![b'"'];
    for &c in name {
        let escape = match c {
            b'"' | b'\\' | b'/' => c,
            0x08 => b'b',
            0x0C => b'f',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            _ => {
                out.push(c);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', escape]);
    }
    out.push(b'"');
    out
}

const INTERVAL_UNITS: &str = "DAY DAY_HOUR DAY_MICROSECOND DAY_MINUTE DAY_SECOND HOUR HOUR_MICROSECOND HOUR_MINUTE HOUR_SECOND \
                              MICROSECOND MINUTE MINUTE_MICROSECOND MINUTE_SECOND MONTH QUARTER SECOND SECOND_MICROSECOND WEEK YEAR \
                              YEAR_MONTH";

/// `Cast_type_validator`: a name, and lengths where it may have them
fn is_cast_type(name: &str) -> bool {
    let (word, lengths) = match name.split_once('(') {
        Some((word, rest)) => match rest.strip_suffix(')') {
            Some(lengths) => (word, Some(lengths)),
            None => return false,
        },
        None => (name, None),
    };
    let word = word.to_ascii_uppercase();
    let most = match word.as_str() {
        "BINARY" | "CHAR" => 1,
        "DECIMAL" => 2,
        "DATE" | "DATETIME" | "TIME" | "JSON" | "SIGNED" | "SIGNED INTEGER" | "UNSIGNED" | "UNSIGNED INTEGER" => 0,
        _ => return false,
    };
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
    lengths.is_none_or(|lengths| lengths.split(',').count() <= most && lengths.split(',').all(is_number))
}

fn plain_octets(arg: &Expr) -> Option<&[u8]> {
    let octets = arg.literal.as_ref().filter(|_| arg.type_ == ExprType::Literal)?;
    let octets = octets
        .v_octets
        .as_ref()
        .filter(|_| octets.type_ == ScalarType::VOctets)?;
    (octets.content_type.unwrap_or(CT_PLAIN) == CT_PLAIN).then_some(&octets.value)
}

fn is_id_docpath(arg: &Expr) -> bool {
    let path = arg.identifier.as_ref().map(|i| &i.document_path[..]);
    arg.type_ == ExprType::Ident
        && matches!(path, Some([item]) if item.type_ == DocumentPathItemType::Member && item.value.as_deref() == Some(b"_id"))
}

/// `is_cast_to_json`
fn is_cast_to_json(arg: &Operator) -> bool {
    let target = arg.param.get(1).and_then(plain_octets);
    arg.name.eq_ignore_ascii_case(b"CAST") && target.is_some_and(|name| name.eq_ignore_ascii_case(b"JSON"))
}

impl<'a> Generator<'a> {
    pub fn new(
        qb: &'a mut QueryStringBuilder,
        args: &'a [Scalar],
        collection: &'a Collection,
        is_relational: bool,
    ) -> Generator<'a> {
        Generator {
            qb,
            args,
            default_schema: collection.schema.as_deref().unwrap_or_default(),
            is_relational,
            placeholders: None,
        }
    }

    pub fn put(&mut self, text: impl AsRef<[u8]>) -> &mut Self {
        self.qb.put(text);
        self
    }

    /// `put_list`
    pub fn list<T>(&mut self, items: &[T], mut item: impl FnMut(&mut Self, &T) -> Result) -> Result {
        for (i, one) in items.iter().enumerate() {
            if i > 0 {
                self.put(",");
            }
            item(self, one)?;
        }
        Ok(())
    }

    pub fn expr(&mut self, arg: &Expr) -> Result {
        let (identifier, literal, call, operator) = (
            ColumnIdentifier::default(),
            Scalar::default(),
            FunctionCall::default(),
            Operator::default(),
        );
        match arg.type_ {
            ExprType::Ident => self.column(arg.identifier.as_ref().unwrap_or(&identifier)),
            ExprType::Literal => self.scalar(arg.literal.as_ref().unwrap_or(&literal)),
            ExprType::Variable => {
                let text = "Mysqlx::Expr::Expr::VARIABLE is not supported yet";
                Err(bad(ER_X_EXPR_BAD_TYPE_VALUE, text))
            }
            ExprType::FuncCall => self.function_call(arg.function_call.as_ref().unwrap_or(&call)),
            ExprType::Operator => self.operator(arg.operator.as_ref().unwrap_or(&operator)),
            ExprType::Placeholder => match self.argument(arg)? {
                Some(value) => self.scalar(value),
                None => self.parameter(arg, false, "?"),
            },
            ExprType::Object => {
                self.put("JSON_OBJECT(");
                let fields = arg.object.as_ref().map_or(&[][..], |object| &object.fld);
                self.list(fields, |gen_, field| {
                    if field.key.is_empty() {
                        return Err(bad(ER_X_EXPR_BAD_VALUE, "Invalid key for Mysqlx::Expr::Object"));
                    }
                    gen_.qb.quote_string(&field.key).put(",");
                    gen_.expr(&field.value)
                })?;
                self.put(")");
                Ok(())
            }
            ExprType::Array => {
                self.put("JSON_ARRAY(");
                let values = arg.array.as_ref().map_or(&[][..], |array| &array.value);
                self.list(values, |gen_, value| gen_.expr(value))?;
                self.put(")");
                Ok(())
            }
        }
    }

    /// The argument that a placeholder stands for; `None`: one that comes when the prepared statement runs.
    pub fn argument(&self, arg: &Expr) -> Result<Option<&'a Scalar>> {
        let found = self.args.get(arg.position.unwrap_or_default() as usize);
        match found.is_none() && self.placeholders.is_none() {
            true => Err(bad(ER_X_EXPR_BAD_VALUE, "Invalid value of placeholder")),
            false => Ok(found),
        }
    }

    fn parameter(&mut self, arg: &Expr, is_json: bool, text: &str) -> Result {
        let id = arg.position.unwrap_or_default() - self.args.len() as u32;
        if let Some(placeholders) = &mut self.placeholders {
            placeholders.push(Placeholder { id, is_json });
        }
        self.put(text);
        Ok(())
    }

    /// `quote_identifier_if_needed`
    fn name(&mut self, name: &[u8]) {
        let is_word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
        match name.first().is_some_and(u8::is_ascii_alphabetic) && name.iter().all(is_word) {
            true => self.qb.put(name),
            false => self.qb.quote_identifier(name),
        };
    }

    fn function_call(&mut self, arg: &FunctionCall) -> Result {
        let name = &arg.name;
        match name.schema_name.as_deref().filter(|schema| !schema.is_empty()) {
            Some(schema) => {
                self.qb.quote_identifier(schema).put(".");
            }
            None if !self.default_schema.is_empty() && !is_native_mysql_function(&name.name) => {
                self.name(self.default_schema);
                self.put(".");
            }
            None => {}
        }
        self.name(&name.name);
        self.put("(");
        let takes_json = is_native_mysql_json_function(&name.name);
        self.list(&arg.param, |gen_, param| match takes_json {
            true => gen_.expr(param),
            false => gen_.unquoted(param),
        })?;
        self.put(")");
        Ok(())
    }

    pub fn column(&mut self, arg: &ColumnIdentifier) -> Result {
        let missing = |text| Err(bad(ER_X_EXPR_MISSING_ARG, text));
        let schema = arg.schema_name.as_deref().filter(|name| !name.is_empty());
        if schema.is_some() && arg.table_name.is_none() {
            return missing("Table name is required if schema name is specified in ColumnIdentifier.");
        }
        let has_docpath = !arg.document_path.is_empty();
        if arg.table_name.is_some() && arg.name.is_none() && (self.is_relational || !has_docpath) {
            return missing("Column name is required if table name is specified in ColumnIdentifier.");
        }
        if !has_docpath && arg.name.is_none() && arg.table_name.is_none() && arg.schema_name.is_none() {
            if self.is_relational {
                return missing("Column name is required in ColumnIdentifier.");
            }
            self.put("JSON_EXTRACT(doc,'$')");
            return Ok(());
        }
        if has_docpath {
            self.put("JSON_EXTRACT(");
        }
        for name in [schema, arg.table_name.as_deref()].into_iter().flatten() {
            self.qb.quote_identifier(name).put(".");
        }
        if let Some(name) = &arg.name {
            self.qb.quote_identifier(name);
        }
        if has_docpath {
            self.put(if arg.name.is_none() { "doc," } else { "," });
            self.document_path(&arg.document_path)?;
            self.put(")");
        }
        Ok(())
    }

    pub fn document_path(&mut self, path: &[DocumentPathItem]) -> Result {
        use DocumentPathItemType::*;
        let mut text = b"$".to_vec();
        let value = |item: &DocumentPathItem| item.value.clone().unwrap_or_default();
        if let [item] = path
            && item.type_ == Member
            && value(item).is_empty()
        {
            self.qb.quote_string(&text);
            return Ok(());
        }
        for item in path {
            match item.type_ {
                Member if value(item).is_empty() => {
                    let text = "Invalid empty value for Mysqlx::Expr::DocumentPathItem::MEMBER";
                    return Err(bad(ER_X_EXPR_BAD_VALUE, text));
                }
                Member => {
                    text.push(b'.');
                    text.extend(quote_json_if_needed(&value(item)));
                }
                MemberAsterisk => text.extend_from_slice(b".*"),
                ArrayIndex => text.extend(format!("[{}]", item.index.unwrap_or_default()).into_bytes()),
                ArrayIndexAsterisk => text.extend_from_slice(b"[*]"),
                DoubleAsterisk => text.extend_from_slice(b"**"),
            }
        }
        self.qb.quote_string(&text);
        Ok(())
    }

    pub fn scalar(&mut self, arg: &Scalar) -> Result {
        match arg.type_ {
            ScalarType::VUint => self.put(arg.v_unsigned_int.unwrap_or_default().to_string()),
            ScalarType::VSint => self.put(arg.v_signed_int.unwrap_or_default().to_string()),
            ScalarType::VNull => self.put("NULL"),
            ScalarType::VDouble => self.put(gcvt(arg.v_double.unwrap_or_default(), GcvtArg::Double)),
            ScalarType::VFloat => self.put(gcvt(arg.v_float.unwrap_or_default().into(), GcvtArg::Float)),
            ScalarType::VBool => self.put(if arg.v_bool.unwrap_or_default() {
                "TRUE"
            } else {
                "FALSE"
            }),
            ScalarType::VString => {
                let value = arg.v_string.as_ref().map_or(&[][..], |s| &s.value);
                self.qb.quote_string(value);
                self
            }
            ScalarType::VOctets => {
                let (value, content_type) = arg
                    .v_octets
                    .as_ref()
                    .map_or((&[][..], CT_PLAIN), |o| (&o.value, o.content_type.unwrap_or_default()));
                let (before, after) = match content_type {
                    CT_PLAIN | CT_XML => ("", ""),
                    CT_GEOMETRY => ("ST_GEOMETRYFROMWKB(", ")"),
                    CT_JSON => ("CAST(", " AS JSON)"),
                    _ => {
                        let text = format!("Invalid content type for Mysqlx::Datatypes::Scalar::Octets {content_type}");
                        return Err(bad(ER_X_EXPR_BAD_TYPE_VALUE, &text));
                    }
                };
                self.qb.put(before).quote_string(value).put(after);
                self
            }
        };
        Ok(())
    }

    /// `generate_unquote_param`
    fn unquoted(&mut self, arg: &Expr) -> Result {
        let is_path = arg.identifier.as_ref().is_some_and(|i| !i.document_path.is_empty());
        if arg.type_ != ExprType::Ident || !is_path {
            return self.expr(arg);
        }
        self.put("JSON_UNQUOTE(").expr(arg)?;
        self.put(")");
        Ok(())
    }

    /// `generate_json_literal_param`
    fn json_literal(&mut self, arg: &Scalar) -> Result {
        let is_json = arg.v_octets.as_ref().is_some_and(|o| o.content_type == Some(CT_JSON));
        let (before, after) = match arg.type_ {
            ScalarType::VOctets if is_json => ("", ""),
            ScalarType::VString | ScalarType::VOctets => ("JSON_QUOTE(", ")"),
            ScalarType::VNull => {
                self.put("CAST('null' AS JSON)");
                return Ok(());
            }
            _ => ("CAST(", " AS JSON)"),
        };
        self.put(before).scalar(arg)?;
        self.put(after);
        Ok(())
    }

    /// `generate_json_only_param`
    fn json_only(&mut self, arg: &Expr, name: &str) -> Result {
        let wrong = |what: &str| {
            let text = format!("{name} expression requires {what} that produce a JSON value.");
            Err(bad(ER_X_EXPR_BAD_VALUE, &text))
        };
        match arg.type_ {
            ExprType::Literal => self.json_literal(&arg.literal.clone().unwrap_or_default()),
            ExprType::FuncCall
                if !arg
                    .function_call
                    .as_ref()
                    .is_some_and(|call| does_return_json_mysql_function(&call.name.name)) =>
            {
                wrong("function")
            }
            ExprType::Operator if !arg.operator.as_ref().is_some_and(is_cast_to_json) => wrong("operator"),
            ExprType::Placeholder => match self.argument(arg)? {
                Some(value) => self.json_literal(value),
                None => self.parameter(arg, true, "CAST(? AS JSON)"),
            },
            _ => self.expr(arg),
        }
    }

    fn operator(&mut self, arg: &Operator) -> Result {
        let binary = match &arg.name[..] {
            b"!=" => " != ",
            b"%" => " % ",
            b"&" => " & ",
            b"&&" => " AND ",
            b"+" => " + ",
            b"-" => " - ",
            b"/" => " / ",
            b"<" => " < ",
            b"<<" => " << ",
            b"<=" => " <= ",
            b"==" => " = ",
            b">" => " > ",
            b">=" => " >= ",
            b">>" => " >> ",
            b"^" => " ^ ",
            b"div" => " DIV ",
            b"is" => " IS ",
            b"is_not" => " IS NOT ",
            b"xor" => " XOR ",
            b"|" => " | ",
            b"||" => " OR ",
            b"*" => return self.asterisk(arg),
            b"!" => return self.unary(arg, "!"),
            b"not" => return self.unary(arg, "NOT "),
            b"sign_minus" => return self.unary(arg, "-"),
            b"sign_plus" => return self.unary(arg, "+"),
            b"~" => return self.unary(arg, "~"),
            b"between" => return self.between(arg, " BETWEEN "),
            b"not_between" => return self.between(arg, " NOT BETWEEN "),
            b"cast" => return self.cast(arg),
            b"cont_in" => return self.cont_in(arg, ""),
            b"not_cont_in" => return self.cont_in(arg, "NOT "),
            b"date_add" => return self.date(arg, "DATE_ADD"),
            b"date_sub" => return self.date(arg, "DATE_SUB"),
            b"default" if arg.param.is_empty() => {
                self.put("DEFAULT");
                return Ok(());
            }
            b"default" => {
                let text = "Nullary operator require no operands in expression";
                return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
            }
            b"in" => return self.in_(arg, ""),
            b"not_in" => return self.in_(arg, "NOT "),
            b"like" => return self.like(arg, " LIKE "),
            b"not_like" => return self.like(arg, " NOT LIKE "),
            b"overlaps" => return self.overlaps(arg, ""),
            b"not_overlaps" => return self.overlaps(arg, "NOT "),
            b"regexp" => return self.two(arg, " REGEXP ", |_| true),
            b"not_regexp" => return self.two(arg, " NOT REGEXP ", |_| true),
            other => {
                let text = [b"Invalid operator ", other].concat();
                return Err(ErrorCode::new(ER_X_EXPR_BAD_OPERATOR, text));
            }
        };
        let is_compare = matches!(&arg.name[..], b"==" | b"!=" | b"<" | b"<=" | b">" | b">=");
        self.two(arg, binary, |param| is_compare && is_id_docpath(param))
    }

    /// `binary_operator`, `binary_expression`
    fn two(&mut self, arg: &Operator, text: &str, is_unquoted: impl Fn(&Expr) -> bool) -> Result {
        let [left, right] = &arg.param[..] else {
            let text = "Binary operations require exactly two operands in expression.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        for (before, param) in [("(", left), (text, right)] {
            self.put(before);
            match is_unquoted(param) {
                true => self.unquoted(param)?,
                false => self.expr(param)?,
            }
        }
        self.put(")");
        Ok(())
    }

    fn unary(&mut self, arg: &Operator, text: &str) -> Result {
        let [param] = &arg.param[..] else {
            let text = "Unary operations require exactly one operand in expression.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        self.put("(").put(text).expr(param)?;
        self.put(")");
        Ok(())
    }

    fn asterisk(&mut self, arg: &Operator) -> Result {
        match arg.param.len() {
            0 => {
                self.put("*");
                Ok(())
            }
            2 => self.two(arg, " * ", |_| true),
            _ => {
                let text = "Asterisk operator require zero or two operands in expression";
                Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text))
            }
        }
    }

    fn in_(&mut self, arg: &Operator, not: &str) -> Result {
        match &arg.param[..] {
            [] | [_] => Err(bad(
                ER_X_EXPR_BAD_NUM_ARGS,
                "IN expression requires at least two parameters.",
            )),
            [value, list] if list.type_ == ExprType::Array => {
                self.put(not).put("JSON_CONTAINS(").expr(list)?;
                self.put(",");
                match value.type_ {
                    ExprType::Literal => self.json_literal(&value.literal.clone().unwrap_or_default())?,
                    _ => self.expr(value)?,
                }
                self.put(")");
                Ok(())
            }
            [value, list @ ..] => {
                self.put("(").unquoted(value)?;
                self.put(" ").put(not).put("IN (");
                self.list(list, |gen_, param| gen_.unquoted(param))?;
                self.put("))");
                Ok(())
            }
        }
    }

    fn cont_in(&mut self, arg: &Operator, not: &str) -> Result {
        let [value, list] = &arg.param[..] else {
            let text = "CONT_IN expression requires two parameters.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        self.put(not).put("JSON_CONTAINS(").json_only(list, "CONT_IN")?;
        self.put(",").json_only(value, "CONT_IN")?;
        self.put(")");
        Ok(())
    }

    fn overlaps(&mut self, arg: &Operator, not: &str) -> Result {
        let [left, right] = &arg.param[..] else {
            let text = "OVERLAPS expression requires two parameters.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        self.put(not).put("JSON_OVERLAPS(").json_only(left, "OVERLAPS")?;
        self.put(",").json_only(right, "OVERLAPS")?;
        self.put(")");
        Ok(())
    }

    fn like(&mut self, arg: &Operator, text: &str) -> Result {
        let (value, pattern, escape) = match &arg.param[..] {
            [value, pattern] => (value, pattern, None),
            [value, pattern, escape] => (value, pattern, Some(escape)),
            _ => {
                let text = "LIKE expression requires exactly two or three parameters.";
                return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
            }
        };
        self.put("(").unquoted(value)?;
        self.put(text).unquoted(pattern)?;
        if let Some(escape) = escape {
            self.put(" ESCAPE ").unquoted(escape)?;
        }
        self.put(")");
        Ok(())
    }

    fn between(&mut self, arg: &Operator, text: &str) -> Result {
        let [value, low, high] = &arg.param[..] else {
            let text = "BETWEEN expression requires exactly three parameters.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        self.put("(").unquoted(value)?;
        self.put(text).unquoted(low)?;
        self.put(" AND ").unquoted(high)?;
        self.put(")");
        Ok(())
    }

    fn date(&mut self, arg: &Operator, function: &str) -> Result {
        let [value, interval, unit] = &arg.param[..] else {
            let text = "DATE expression requires exactly three parameters.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        self.put(function).put("(").unquoted(value)?;
        self.put(", INTERVAL ").unquoted(interval)?;
        let is_unit = |name: &&[u8]| {
            INTERVAL_UNITS
                .split(' ')
                .any(|u| u.as_bytes().eq_ignore_ascii_case(name))
        };
        let unit = plain_octets(unit).filter(is_unit);
        let unit = unit.ok_or_else(|| bad(ER_X_EXPR_BAD_VALUE, "DATE interval unit invalid."))?;
        self.put(" ").put(unit).put(")");
        Ok(())
    }

    fn cast(&mut self, arg: &Operator) -> Result {
        let [value, target] = &arg.param[..] else {
            let text = "CAST expression requires exactly two parameters.";
            return Err(bad(ER_X_EXPR_BAD_NUM_ARGS, text));
        };
        let target = plain_octets(target).filter(|name| is_cast_type(&lossy(name)));
        let target = target.ok_or_else(|| bad(ER_X_EXPR_BAD_VALUE, "CAST type invalid."))?;
        self.put("CAST(");
        let is_parameter = value.type_ == ExprType::Placeholder && self.argument(value)?.is_none();
        match is_parameter && target == b"JSON" {
            true => self.parameter(value, true, "?")?,
            false => self.unquoted(value)?,
        }
        self.put(" AS ").put(target).put(")");
        Ok(())
    }
}

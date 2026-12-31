// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_json_func.h, sql/item_json_func.cc (Item_func_json_value).

//! `JSON_VALUE(document, path RETURNING type … ON EMPTY … ON ERROR)`.

use crate::item_func::real_to_string;
use crate::item_json_func::seek;
use crate::*;
use handler::{FieldType, ensure_utf8mb4, json_coerced, json_error, json_to_string, json_too_deep};
use json::{CoerceError, Coerced, JsonDom, JsonError, JsonPath, JsonType, JsonWrapper};
use mysys::my_decimal::my_decimal_intg;
use mysys::my_time::*;
use mysys::sql_time::actual_decimals;
use session::Reported;
use session::sql_time::*;
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_utf8mb4_bin};

/// `Cast_target`, of which a geometry can be no value of JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonCast {
    SignedInt,
    UnsignedInt,
    Date,
    Time(u8),
    Datetime(u8),
    Year,
    Char(u32, Option<&'static CharsetInfo>),
    Decimal(u32, u8),
    Json,
    Float,
    Double,
    Geometry(&'static str),
}

/// `Json_on_response_type`; the value of `DEFAULT` is an argument of the function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonResponse {
    Error,
    NullValue,
    Default,
    Implicit,
}

/// `Item_func_json_value`: its arguments are the document, the path, and the values of `DEFAULT … ON EMPTY` and `DEFAULT … ON ERROR`.
#[derive(Clone)]
pub struct ItemFuncJsonValue {
    target: JsonCast,
    on_empty: JsonResponse,
    on_error: JsonResponse,
    path: JsonPath,
    default_empty: Option<CachedValue>,
    default_error: Option<CachedValue>,
}

/// What stands in the document.
enum Extracted<'b> {
    Null,
    Default,
    DefaultOnError,
    Value(JsonWrapper<'b>),
}

impl ItemFuncJsonValue {
    pub fn new(target: JsonCast, on_empty: JsonResponse, on_error: JsonResponse) -> ItemFuncJsonValue {
        ItemFuncJsonValue {
            target,
            on_empty,
            on_error,
            path: JsonPath::default(),
            default_empty: None,
            default_error: None,
        }
    }

    /// `extract_json_value`
    fn extract<'b>(
        &self,
        cx: &mut EvalContext,
        args: &[ItemId],
        buf: &'b mut SqlString,
    ) -> Result<Extracted<'b>, Reported> {
        let name = self.func_name();
        let on_error = match self.on_error {
            JsonResponse::Default => Extracted::DefaultOnError,
            _ => Extracted::Null,
        };
        let mut doc = if cx.items[args[0]].base.data_type == FieldType::Json {
            match cx.val_json(args[0], buf)? {
                Some(doc) => doc,
                None => return Ok(Extracted::Null),
            }
        } else {
            let mut text = Buf::new();
            if cx.val_str(args[0], &mut text)?.is_none() {
                return Ok(Extracted::Null);
            }
            let mut converted = Vec::new();
            let utf8 = ensure_utf8mb4(cx.thd, text.as_bytes(), text.charset(), &mut converted, true)?;
            match json::parse(utf8.unwrap_or_default()) {
                Ok(dom) => dom.into(),
                // `Ignore_json_syntax_handler`: only what is wrong with the text is overlooked.
                Err(e) if self.on_error == JsonResponse::Error => return Err(cx.json_parse_error(&e, 0, name)),
                // `Ignore_json_syntax_handler`: a warning, but what is nested too deeply is an error.
                Err(e) => {
                    json_too_deep(cx.thd, &e);
                    let args = [
                        1.into(),
                        name.into(),
                        e.message.into(),
                        (e.offset as u32).into(),
                        "".into(),
                    ];
                    let code = errors::ER_INVALID_JSON_TEXT_IN_PARAM;
                    cx.thd.push_warning(session::Severity::Warning, code, &args);
                    cx.thd.check_error()?;
                    return Ok(on_error);
                }
            }
        };
        let hits = seek(cx, &mut doc, &self.path, true, false)?;
        match (&hits[..], self.on_empty, self.on_error) {
            ([hit], ..) if hit.json_type() == JsonType::Null => return Ok(Extracted::Null),
            ([_], ..) => {}
            ([], JsonResponse::Default, _) => return Ok(Extracted::Default),
            ([], JsonResponse::Error, _) => {
                return Err(cx.thd.my_error(errors::ER_MISSING_JSON_VALUE, &[name.into()]));
            }
            ([], ..) => return Ok(Extracted::Null),
            (_, _, JsonResponse::Error) => {
                return Err(cx.thd.my_error(errors::ER_MULTIPLE_JSON_VALUES, &[name.into()]));
            }
            _ => return Ok(on_error),
        }
        let hit = hits[0].to_dom();
        drop(hits);
        let hit = hit.ok_or_else(|| json_error(cx.thd, JsonError::InvalidBinary))?;
        Ok(Extracted::Value(hit.into()))
    }

    /// The value in the type of the function, by `convert`; what it returns none for is an error of the type `type_name`.
    fn value<T>(
        &self,
        cx: &mut EvalContext,
        args: &[ItemId],
        type_name: &'static str,
        convert: impl FnOnce(&mut EvalContext, &JsonWrapper) -> Val<T>,
        default: impl Fn(&CachedValue) -> T,
    ) -> Val<T> {
        let mut buf = Buf::new();
        let kept = |value: &Option<CachedValue>| default(value.as_ref().expect("resolving made it"));
        match self.extract(cx, args, &mut buf)? {
            Extracted::Null => return Ok(None),
            Extracted::Default => return Ok(Some(kept(&self.default_empty))),
            Extracted::DefaultOnError => return Ok(Some(kept(&self.default_error))),
            Extracted::Value(value) => {
                if let Some(v) = convert(cx, &value)? {
                    return Ok(Some(v));
                }
            }
        }
        // `handle_json_value_conversion_error`
        match self.on_error {
            JsonResponse::Error => {
                let args = [type_name.into(), self.func_name().into()];
                Err(cx.thd.my_error(errors::ER_DATA_OUT_OF_RANGE, &args))
            }
            JsonResponse::Default => Ok(Some(kept(&self.default_error))),
            _ => Ok(None),
        }
    }

    /// `create_json_value_default`: the literal behind `DEFAULT` in the type of the function; one that does not fit is an error.
    fn create_default(&self, cx: &mut ResolveContext, me: &ItemBase, item: ItemId) -> Result<CachedValue, Reported> {
        let saved = (cx.thd.variables.sql_mode, cx.thd.strict_error_handler);
        cx.thd.variables.sql_mode |=
            session::MODE_STRICT_ALL_TABLES | session::MODE_NO_ZERO_DATE | session::MODE_NO_ZERO_IN_DATE;
        cx.thd.variables.sql_mode &= !session::MODE_INVALID_DATES;
        cx.thd.strict_error_handler = true;
        let value = self.default_value(cx, me, item);
        (cx.thd.variables.sql_mode, cx.thd.strict_error_handler) = saved;
        value
    }

    fn default_value(&self, cx: &mut ResolveContext, me: &ItemBase, item: ItemId) -> Result<CachedValue, Reported> {
        let name = self.func_name();
        let mut eval = cx.eval();
        let out_of_range = |eval: &mut EvalContext, what: &'static str| {
            eval.thd
                .my_error(errors::ER_DATA_OUT_OF_RANGE, &[what.into(), name.into()])
        };
        let wrong = |eval: &mut EvalContext| {
            // The conversion has reported it.
            match eval.thd.check_error() {
                Err(e) => e,
                Ok(()) => eval.thd.my_error(errors::ER_INVALID_DEFAULT, &[name.into()]),
            }
        };
        let mut text = SqlString::default();
        Ok(match self.target {
            JsonCast::SignedInt | JsonCast::UnsignedInt | JsonCast::Year => {
                eval.val_str(item, &mut text)?;
                let read = text.charset().strtoll10(text.as_bytes());
                let unsigned = self.target == JsonCast::UnsignedInt;
                let is_year = self.target == JsonCast::Year;
                if read.end != text.len() {
                    let what = match (is_year, unsigned) {
                        (true, _) => "YEAR",
                        (_, true) => "INTEGER UNSIGNED",
                        _ => "INTEGER SIGNED",
                    };
                    let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
                    let args = [what.into(), shown.as_bytes().into()];
                    return Err(eval.thd.my_error(errors::ER_TRUNCATED_WRONG_VALUE, &args));
                }
                let v = read.value;
                if is_year && (read.error != 0 || !(v == 0 || (1901..=2155).contains(&v))) {
                    return Err(out_of_range(&mut eval, "YEAR"));
                }
                let bad_sign = if unsigned {
                    read.error == -1
                } else {
                    read.error == 0 && v < 0
                };
                if !is_year && (read.error > 0 || bad_sign) {
                    let what = if unsigned { "UNSIGNED DEFAULT" } else { "SIGNED DEFAULT" };
                    return Err(out_of_range(&mut eval, what));
                }
                CachedValue::Int(v)
            }
            JsonCast::Date => match eval.val_date(item, TIME_ONLY_VALID_DATES)? {
                Some(date) => CachedValue::Date(date),
                None => return Err(wrong(&mut eval)),
            },
            JsonCast::Time(_) => match eval.val_time(item)? {
                Some(t) if t.actual_decimals() > me.decimals.into() => {
                    return Err(out_of_range(&mut eval, "TIME DEFAULT"));
                }
                Some(t) => CachedValue::Time(t),
                None => return Err(wrong(&mut eval)),
            },
            JsonCast::Datetime(_) => match eval.val_datetime(item, TIME_ONLY_VALID_DATES | TIME_DATETIME_ONLY)? {
                Some(dt) if actual_decimals(&dt) > me.decimals.into() => {
                    return Err(out_of_range(&mut eval, "TIME DEFAULT"));
                }
                Some(dt) => CachedValue::Datetime(dt),
                None => return Err(wrong(&mut eval)),
            },
            JsonCast::Char(..) => {
                eval.val_str(item, &mut text)?;
                let cs = me.collation.collation;
                let mut converted = SqlString::default();
                let errors = converted.copy_converted(text.as_bytes(), text.charset(), cs);
                if text.numchars() > me.max_char_length() as usize || errors > 0 {
                    return Err(out_of_range(&mut eval, "CHAR DEFAULT"));
                }
                CachedValue::String(converted)
            }
            JsonCast::Decimal(..) => match eval.val_decimal(item)? {
                Some(d) if !within_range(me, &d) || d.frac > me.decimals.into() => {
                    return Err(out_of_range(&mut eval, "DECIMAL DEFAULT"));
                }
                Some(d) => CachedValue::Decimal(d),
                None => return Err(wrong(&mut eval)),
            },
            JsonCast::Json => {
                eval.val_str(item, &mut text)?;
                let mut converted = Vec::new();
                let utf8 = ensure_utf8mb4(eval.thd, text.as_bytes(), text.charset(), &mut converted, true)?;
                match json::parse(utf8.unwrap_or_default()) {
                    Ok(dom) => CachedValue::Json(Arc::new(dom)),
                    Err(e) => {
                        let _ = eval.json_parse_error(&e, 0, name);
                        return Err(eval.thd.my_error(errors::ER_INVALID_DEFAULT, &[name.into()]));
                    }
                }
            }
            JsonCast::Float | JsonCast::Double => {
                let v = eval.val_real(item)?.unwrap_or(0.0);
                eval.thd.check_error()?;
                if self.target == JsonCast::Double {
                    CachedValue::Real(v)
                } else if v.abs() > f32::MAX.into() {
                    return Err(out_of_range(&mut eval, "FLOAT DEFAULT"));
                } else {
                    CachedValue::Real((v as f32).into())
                }
            }
            JsonCast::Geometry(_) => unreachable!("that is an error before"),
        })
    }
}

/// A value without the warnings of the conversion, which `ON ERROR` stands for.
fn quiet<T>(cx: &mut EvalContext, coerced: Coerced<T>) -> Option<T> {
    match coerced.error {
        Some(CoerceError { .. }) => None,
        None => json_coerced(cx.thd, coerced, b""),
    }
}

/// `decimal_within_range`
fn within_range(me: &ItemBase, d: &MyDecimal) -> bool {
    my_decimal_intg(d) <= (me.decimal_precision() - u32::from(me.decimals)) as i32
}

impl FuncImpl for ItemFuncJsonValue {
    fn func_name(&self) -> &'static str {
        "json_value"
    }
    fn functype(&self) -> Functype {
        Functype::JsonValue
    }
    fn base(&self) -> Base {
        match self.target {
            JsonCast::SignedInt | JsonCast::UnsignedInt | JsonCast::Year => Base::Int,
            JsonCast::Date => Base::Date,
            JsonCast::Time(_) => Base::Time,
            JsonCast::Datetime(_) => Base::Datetime,
            JsonCast::Char(..) | JsonCast::Geometry(_) => Base::Str,
            JsonCast::Decimal(..) => Base::Decimal,
            JsonCast::Json => Base::Json,
            JsonCast::Float | JsonCast::Double => Base::Real,
        }
    }
    /// `set_data_type_from_cast_type`
    fn init(&mut self, me: &mut ItemBase) {
        match self.target {
            JsonCast::SignedInt => me.set_data_type_longlong(),
            JsonCast::UnsignedInt => {
                me.set_data_type_longlong();
                me.unsigned_flag = true;
            }
            JsonCast::Date => me.set_data_type_date(),
            JsonCast::Year => me.set_data_type_year(),
            JsonCast::Time(decimals) => me.set_data_type_time(decimals),
            JsonCast::Datetime(decimals) => me.set_data_type_datetime(decimals),
            JsonCast::Decimal(length, decimals) => {
                me.set_data_type_decimal(length.min(DECIMAL_MAX_PRECISION), decimals);
            }
            JsonCast::Char(length, cs) => {
                let cs = cs.unwrap_or(strings::my_charset_utf8mb4_0900_bin);
                me.collation = DTCollation::new(cs, Derivation::Coercible);
                me.set_data_type_string_32(length);
            }
            JsonCast::Json => me.set_data_type_json(),
            JsonCast::Double => me.set_data_type_double(),
            JsonCast::Float => me.set_data_type_float(),
            JsonCast::Geometry(_) => {}
        }
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        cx.check_convertible_to_json(args[0], 1, self.func_name())?;
        let mut path = SqlString::default();
        cx.eval().val_str(args[1], &mut path)?;
        self.path = cx.eval().parse_path(&path, false)?;
        if self.on_empty == JsonResponse::Default && self.default_empty.is_none() {
            self.default_empty = Some(self.create_default(cx, me, args[2])?);
        }
        if self.on_error == JsonResponse::Default && self.default_error.is_none() {
            self.default_error = Some(self.create_default(cx, me, args[3])?);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let is_year = self.target == JsonCast::Year;
        let type_name = match self.target {
            JsonCast::Year => "YEAR",
            JsonCast::UnsignedInt => "UNSIGNED",
            _ => "SIGNED",
        };
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let (coerced, unsigned) = value.get().coerce_int();
            let value = quiet(cx, coerced);
            Ok(value.filter(|&v| match is_year {
                true => v == 0 || (1901..=2155).contains(&v),
                false => me.unsigned_flag == unsigned || v >= 0,
            }))
        };
        self.value(cx, args, type_name, convert, |v| match v {
            CachedValue::Int(v) => *v,
            _ => unreachable!("it was made so"),
        })
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let is_float = self.target == JsonCast::Float;
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let v = quiet(cx, value.get().coerce_real());
            Ok(v.map(|v| if is_float { (v as f32).into() } else { v }))
        };
        let type_name = if is_float { "FLOAT" } else { "DOUBLE" };
        self.value(cx, args, type_name, convert, |v| match v {
            CachedValue::Real(v) => *v,
            _ => unreachable!("it was made so"),
        })
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let v = quiet(cx, value.get().coerce_decimal());
            Ok(v.filter(|d| within_range(me, d)))
        };
        self.value(cx, args, "DECIMAL", convert, |v| match v {
            CachedValue::Decimal(v) => *v,
            _ => unreachable!("it was made so"),
        })
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DateVal> {
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let flags = datetime_conversion_flags(cx.thd);
            Ok(quiet(cx, value.get().coerce_date(flags)))
        };
        self.value(cx, args, "DATE", convert, |v| match v {
            CachedValue::Date(v) => *v,
            // Of a YEAR.
            CachedValue::Int(v) => DateVal::new(*v as u32, 0, 0),
            _ => unreachable!("it was made so"),
        })
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| Ok(quiet(cx, value.get().coerce_time()));
        self.value(cx, args, "TIME", convert, |v| match v {
            CachedValue::Time(v) => *v,
            _ => unreachable!("it was made so"),
        })
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let flags = TIME_DATETIME_ONLY | datetime_conversion_flags(cx.thd);
            Ok(quiet(cx, value.get().coerce_datetime(flags)))
        };
        self.value(cx, args, "DATETIME", convert, |v| match v {
            CachedValue::Datetime(v) => *v,
            _ => unreachable!("it was made so"),
        })
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let convert = |cx: &mut EvalContext, value: &JsonWrapper| {
            let mut text = SqlString::default();
            if json_to_string(cx.thd, value.get(), false, b"json_value", &mut text)?.is_none() {
                return Ok(Some(None));
            }
            if cs.csname != my_charset_utf8mb4_bin.csname {
                let mut converted = SqlString::default();
                if converted.copy_converted(text.as_bytes(), text.charset(), cs) > 0 {
                    return Ok(None);
                }
                text = converted;
            }
            text.set_charset(cs);
            Ok((text.numchars() <= me.max_char_length() as usize).then_some(Some(text)))
        };
        let value = self.value(cx, args, "STRING", convert, |v| match v {
            CachedValue::String(v) => Some(v.clone()),
            _ => unreachable!("it was made so"),
        })?;
        Ok(value.flatten().map(|v| *out = v))
    }
    /// Dates and times are numbers without a fraction here.
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        match self.base() {
            Base::Date | Base::Time | Base::Datetime => Ok(self.val_int(cx, me, args)?.map(|v| v as f64)),
            _ => func_val_real(self, cx, me, args),
        }
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        match self.base() {
            Base::Real => Ok(self
                .real_op(cx, me, args)?
                .map(|v| real_to_string(v, me.data_type, out))),
            _ => func_val_str(self, cx, me, args, out),
        }
    }
    /// A YEAR is read as the date that the document has, not as a number.
    fn val_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        if self.target == JsonCast::Year {
            return self.date_op(cx, me, args, flags);
        }
        func_val_date(self, cx, me, args, flags)
    }
    fn val_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        if self.target == JsonCast::Year {
            return Ok(self.date_op(cx, me, args, flags)?.map(DateVal::to_datetime));
        }
        func_val_datetime(self, cx, me, args, flags)
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _me: &ItemBase,
        args: &[ItemId],
        _buf: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        let convert = |_: &mut EvalContext, value: &JsonWrapper| Ok(value.get().to_dom().map(Arc::new));
        let value = self.value(cx, args, "JSON", convert, |v| match v {
            CachedValue::Json(v) => v.clone(),
            _ => unreachable!("it was made so"),
        });
        let dom: Option<Arc<JsonDom>> = value?;
        Ok(dom.map(JsonWrapper::Shared))
    }
    fn print(&self, p: &mut Printer, me: &ItemBase, args: &[ItemId]) {
        p.text("json_value(");
        p.item(args[0]);
        p.text(", ");
        p.item(args[1]);
        p.text(" returning ");
        self.target.print(p, me);
        for (response, arg, end) in [
            (self.on_empty, args[2], " on empty"),
            (self.on_error, args[3], " on error"),
        ] {
            match response {
                JsonResponse::Implicit => continue,
                JsonResponse::Error => p.text(" error"),
                JsonResponse::NullValue => p.text(" null"),
                JsonResponse::Default => {
                    p.text(" default ");
                    p.item(arg);
                }
            }
            p.text(end);
        }
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let same = |a, b| {
            let null = |r| matches!(r, JsonResponse::Implicit | JsonResponse::NullValue);
            a == b || null(a) && null(b)
        };
        other.as_any().downcast_ref::<ItemFuncJsonValue>().is_some_and(|o| {
            o.target == self.target && same(o.on_empty, self.on_empty) && same(o.on_error, self.on_error)
        })
    }
    func_boilerplate!();
}

impl JsonCast {
    /// `print_cast_type`
    pub fn print(self, p: &mut Printer, me: &ItemBase) {
        let decimals = me.decimals;
        let fraction = if decimals > 0 {
            format!("({decimals})")
        } else {
            String::new()
        };
        p.text(&match self {
            JsonCast::SignedInt => "signed".into(),
            JsonCast::UnsignedInt => "unsigned".into(),
            JsonCast::Date => "date".into(),
            JsonCast::Year => "year".into(),
            JsonCast::Time(_) => format!("time{fraction}"),
            JsonCast::Datetime(_) => format!("datetime{fraction}"),
            JsonCast::Decimal(precision, _) => format!("decimal({}, {decimals})", precision.min(DECIMAL_MAX_PRECISION)),
            JsonCast::Char(..) => {
                let cs = me.collation.collation;
                if std::ptr::eq(cs, my_charset_bin) {
                    format!("binary({})", me.max_length)
                } else if std::ptr::eq(cs, strings::my_charset_utf8mb4_0900_bin) {
                    format!("char({})", me.max_char_length())
                } else {
                    format!("char({}) character set {}", me.max_char_length(), cs.csname)
                }
            }
            JsonCast::Json => "json".into(),
            JsonCast::Float => "float".into(),
            JsonCast::Double => "double".into(),
            JsonCast::Geometry(name) => name.to_ascii_lowercase(),
        });
    }
}

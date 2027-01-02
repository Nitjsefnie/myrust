// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc, sql/item.h, sql/item_func.cc, sql/item_cmpfunc.cc, sql/sql_show.cc (append_identifier).

//! Items written back as the text of a query: for EXPLAIN, views, generated columns and messages.

use crate::*;
use session::Thd;
use strings::{my_charset_bin, my_charset_utf8mb3_general_ci};

// `enum_query_type`
pub const QT_ORDINARY: u32 = 0;
pub const QT_TO_SYSTEM_CHARSET: u32 = 1 << 0;
pub const QT_WITHOUT_INTRODUCERS: u32 = 1 << 1;
pub const QT_FORCE_INTRODUCERS: u32 = 1 << 2;
pub const QT_SHOW_SELECT_NUMBER: u32 = 1 << 3;
pub const QT_NO_DEFAULT_DB: u32 = 1 << 4;
pub const QT_DERIVED_TABLE_ONLY_ALIAS: u32 = 1 << 5;
pub const QT_TO_ARGUMENT_CHARSET: u32 = 1 << 6;
pub const QT_NO_DB: u32 = 1 << 7;
pub const QT_NO_TABLE: u32 = 1 << 8;
pub const QT_NORMALIZED_FORMAT: u32 = 1 << 9;
pub const QT_NO_DATA_EXPANSION: u32 = 1 << 10;
pub const QT_IGNORE_QB_NAME: u32 = 1 << 11;
pub const QT_ONLY_QB_NAME: u32 = 1 << 12;
pub const QT_SUBSELECT_AS_ONLY_SELECT_NUMBER: u32 = 1 << 13;
pub const QT_HIDE_ROLLUP_FUNCTIONS: u32 = 1 << 14;

/// Writes items as text. A function that is not printed as `name(a,b)` gets one in `FuncImpl::print`.
pub struct Printer<'a> {
    pub items: &'a Items,
    pub out: &'a mut Vec<u8>,
    /// `QT_…`
    pub query_type: u32,
    /// What names are quoted with, and whether those are left alone that need no quotes (`sql_quote_show_create`).
    pub quote: u8,
    pub quote_only_if_needed: bool,
    /// The current database, which `QT_NO_DEFAULT_DB` leaves out.
    pub default_db: Option<&'a [u8]>,
    /// For the parts that belong to higher crates: subqueries.
    pub services: Option<&'a dyn ExprServices>,
}

/// What `String::print` has put a backslash before.
fn unescaped(text: &[u8]) -> Vec<u8> {
    let mut bytes = text.iter();
    let mut out = Vec::with_capacity(text.len());
    while let Some(&c) = bytes.next() {
        out.push(match c {
            b'\\' => match bytes.next() {
                Some(b'0') => 0,
                Some(b'n') => b'\n',
                Some(b'r') => b'\r',
                Some(b'Z') => 0x1a,
                Some(&other) => other,
                None => c,
            },
            _ => c,
        });
    }
    out
}

impl<'a> Printer<'a> {
    pub fn new(items: &'a Items, thd: &'a Thd, out: &'a mut Vec<u8>, query_type: u32) -> Printer<'a> {
        let ansi = thd.variables.sql_mode & session::MODE_ANSI_QUOTES != 0;
        Printer {
            items,
            out,
            query_type,
            quote: if ansi { b'"' } else { b'`' },
            quote_only_if_needed: thd.variables.option_bits & session::query_options::OPTION_QUOTE_SHOW_CREATE == 0,
            default_db: thd.db().map(|db| &**db),
            services: None,
        }
    }

    pub fn has(&self, flag: u32) -> bool {
        self.query_type & flag != 0
    }

    pub fn text(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
    }

    pub fn bytes(&mut self, text: &[u8]) {
        self.out.extend_from_slice(text);
    }

    /// `print_args`: with commas between them.
    pub fn args(&mut self, args: &[ItemId]) {
        for (i, &arg) in args.iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            self.item(arg);
        }
    }

    /// The part of `print_item_w_name` behind the item
    pub fn item_name(&mut self, item: ItemId) {
        let items = self.items;
        if let Some(name) = &items[item].base.item_name.name
            && !self.has(QT_NORMALIZED_FORMAT)
        {
            self.text(" AS ");
            self.identifier(name);
        }
    }

    /// `append_identifier`
    pub fn identifier(&mut self, name: &[u8]) {
        // `require_quotes`
        let plain = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';
        if self.quote_only_if_needed
            && !name.is_empty()
            && name[0] != b'$'
            && !parser::is_keyword(name)
            && name.iter().all(|&c| plain(c))
            && !name.iter().all(u8::is_ascii_digit)
        {
            self.out.extend_from_slice(name);
            return;
        }
        let quote = self.quote;
        self.out.push(quote);
        for &c in name {
            if c == quote {
                self.out.push(quote);
            }
            self.out.push(c);
        }
        self.out.push(quote);
    }

    /// The expression of a generated column, whose text has all names in backticks.
    pub fn generator(&mut self, mut text: &[u8]) {
        while let Some(at) = text.iter().position(|c| matches!(c, b'`' | b'\'')) {
            let quote = text[at];
            self.bytes(&text[..at]);
            text = &text[at + 1..];
            let (mut inside, mut end) = (Vec::new(), 0);
            while end < text.len() && (text[end] != quote || text.get(end + 1) == Some(&quote)) {
                // The second of two stands for both in a name; a literal stays as it is.
                let escaped = text[end] == quote || quote == b'\'' && text[end] == b'\\';
                if escaped && quote == b'\'' {
                    inside.push(text[end]);
                }
                end += usize::from(escaped);
                inside.extend(text.get(end));
                end += 1;
            }
            text = text.get(end + 1..).unwrap_or_default();
            if quote == b'`' {
                self.identifier(&inside);
                continue;
            }
            self.out.push(quote);
            if self.has(QT_TO_SYSTEM_CHARSET) {
                // As `string` writes a literal with an introducer.
                let text = session::sql_time::ErrConvString::from_bytes(&unescaped(&inside), my_charset_bin);
                self.bytes(text.as_bytes());
            } else {
                self.bytes(&inside);
            }
            self.out.push(quote);
        }
        self.bytes(text);
    }

    /// `Item_ident::print`
    fn ident(&mut self, ident: &ItemIdent, item_name: &ItemName) {
        let field = ident.orig_field_name.as_deref().unwrap_or(&ident.field_name);
        let (Some(table), false) = (&ident.table_name, field.is_empty()) else {
            let unnamed = item_name.name.as_deref().unwrap_or(b"tmp_field");
            return self.identifier(if field.is_empty() { unnamed } else { field });
        };
        let db = ident.db_name.as_deref().unwrap_or_default();
        if !self.has(QT_NO_DB)
            && !db.is_empty()
            && !ident.alias_name_used
            && !(self.has(QT_NO_DEFAULT_DB) && self.default_db == Some(db))
        {
            self.identifier(db);
            self.out.push(b'.');
        }
        if !self.has(QT_NO_TABLE) && !table.is_empty() {
            self.identifier(table);
            self.out.push(b'.');
        }
        self.identifier(field);
    }

    /// `Item::print`
    pub fn item(&mut self, id: ItemId) {
        let items = self.items;
        let Item { base, kind } = &items[id];
        let normalized = self.has(QT_NORMALIZED_FORMAT);
        match kind {
            ItemKind::Field(f) => {
                if let Some(field) = items.field_of(id).filter(|f| f.is_field_for_functional_index()) {
                    let gcol = field.gcol_info.as_ref().expect("such a column is generated");
                    return self.generator(&gcol.expr);
                }
                let constant = !self.has(QT_NO_DATA_EXPANSION)
                    && self
                        .services
                        .is_some_and(|services| services.print_const_field(self, f));
                if !constant {
                    self.ident(&f.ident, &base.item_name);
                }
            }
            ItemKind::Func(f) => f.imp.print(self, base, &f.args),
            ItemKind::Cond(c) => {
                self.out.push(b'(');
                for (i, &arg) in c.list.iter().enumerate() {
                    if i > 0 {
                        self.text(if c.is_and { " and " } else { " or " });
                    }
                    self.item(arg);
                }
                self.out.push(b')');
            }
            ItemKind::Sum(s) => s.imp.print(self, s),
            ItemKind::Ref(r) => self.reference(r, base),
            ItemKind::Literal(_) | ItemKind::HexBin(_) if normalized => self.out.push(b'?'),
            ItemKind::Literal(l) => self.literal(l, base),
            ItemKind::HexBin(s) if s.is_empty() => self.text("X''"),
            ItemKind::HexBin(s) => {
                self.text("0x");
                s.as_bytes()
                    .iter()
                    .for_each(|b| self.out.extend(format!("{b:02x}").bytes()));
            }
            ItemKind::Null => self.text(if normalized { "?" } else { "NULL" }),
            ItemKind::Subselect(s) => match self.services {
                Some(services) => services.print_subquery(self, id, s),
                None => self.text("(subquery)"),
            },
            ItemKind::Row(list) => {
                self.out.push(b'(');
                self.args(list);
                self.out.push(b')');
            }
            ItemKind::Cache(c) => {
                self.text("<cache>(");
                self.item(c.example);
                self.out.push(b')');
            }
            ItemKind::Param(p) => self.param(p, base),
            ItemKind::DefaultValue(None) => self.text("default"),
            ItemKind::DefaultValue(Some(arg)) => {
                self.text("default(");
                self.item(*arg);
                self.out.push(b')');
            }
            ItemKind::InsertValue(arg) => {
                self.text("values(");
                self.item(*arg);
                self.out.push(b')');
            }
            ItemKind::SpLocal { name, offset } => {
                self.out.extend_from_slice(name);
                self.text(&format!("@{offset}"));
            }
            ItemKind::CaseExpr { id } => self.text(&format!("case_expr@{id}")),
            ItemKind::TriggerField { new_row, name, .. } => {
                self.text(if *new_row { "NEW." } else { "OLD." });
                self.out.extend_from_slice(name);
            }
            ItemKind::NameConst { name, value } => {
                self.text("NAME_CONST(");
                self.args(&[*name, *value]);
                self.out.push(b')');
            }
            // `Item::print`: the name.
            ItemKind::TypeHolder(..) | ItemKind::ValuesColumn(_) => {
                let name = base.item_name.name.as_deref().unwrap_or(b"");
                self.out.extend_from_slice(name);
            }
            ItemKind::Asterisk { db, table, .. } => {
                for name in [db, table].into_iter().flatten() {
                    self.identifier(name);
                    self.out.push(b'.');
                }
                self.out.push(b'*');
            }
        }
    }

    /// `Item_ref::print`
    fn reference(&mut self, r: &ItemRef, base: &ItemBase) {
        let Some(slot) = r.target else {
            return self.ident(&r.ident, &base.item_name);
        };
        let id = self.items.slot(slot);
        let target = &self.items[id];
        if matches!(r.kind, RefKind::NullHelper(_)) {
            self.text("<ref_null_helper>(");
            self.item(id);
            self.out.push(b')');
        } else if r.ident.alias_of_expr
            && !matches!(target.kind, ItemKind::Cache(_))
            && !matches!(r.kind, RefKind::View { .. } | RefKind::Aggregate)
            && r.ident.table_name.is_none()
            && base.item_name.name.is_some()
        {
            let real = self.items.real_item(id);
            let name = self.items[real].base.item_name.name.as_deref().unwrap_or_default();
            self.identifier(name);
        } else {
            self.item(id);
        }
    }

    /// `Item_param::print`, `query_val_str`
    fn param(&mut self, p: &ItemParam, base: &ItemBase) {
        let value = p.value.borrow();
        match &*value {
            Some(v) if !self.has(QT_NORMALIZED_FORMAT | QT_NO_DATA_EXPANSION) => match v {
                CachedValue::Int(v) if p.unsigned_actual.get() => self.text(&(*v as u64).to_string()),
                CachedValue::Int(v) => self.text(&v.to_string()),
                v => {
                    let base = ItemBase {
                        decimals: if matches!(v, CachedValue::Real(_)) {
                            DECIMAL_NOT_SPECIFIED
                        } else {
                            DATETIME_MAX_DECIMALS
                        },
                        ..base.clone()
                    };
                    self.value(v, &base);
                }
            },
            _ => self.out.push(b'?'),
        }
    }

    /// A value as a literal: dates and times in quotes.
    fn value(&mut self, v: &CachedValue, base: &ItemBase) {
        let mut buf = [0; mysys::my_time::MAX_DATE_STRING_REP_LENGTH];
        let len = match v {
            CachedValue::Null => return self.text("NULL"),
            CachedValue::Int(v) if base.unsigned_flag => return self.text(&(*v as u64).to_string()),
            CachedValue::Int(v) => return self.text(&v.to_string()),
            CachedValue::Decimal(v) => {
                let mut s = SqlString::default();
                strings::my_decimal2string(&mut (), mysys::decimal::E_DEC_FATAL_ERROR, v, 0, 0, &mut s);
                return self.out.extend_from_slice(s.as_bytes());
            }
            CachedValue::Real(v) => {
                let mut s = SqlString::default();
                s.set_real(*v, base.decimals as u32, my_charset_bin);
                return self.out.extend_from_slice(s.as_bytes());
            }
            CachedValue::String(s) => {
                self.out.push(b'\'');
                s.print(self.out);
                return self.out.push(b'\'');
            }
            CachedValue::Json(v) => {
                let mut text = Vec::new();
                let _ = json::JsonRef::Dom(v).to_string(&mut text, true, usize::MAX);
                return self.out.extend_from_slice(&text);
            }
            CachedValue::Date(d) => d.to_string(&mut buf),
            CachedValue::Time(t) => t.to_string(&mut buf, base.decimals as u32),
            CachedValue::Datetime(dt) => mysys::my_time::my_datetime_to_str(dt, &mut buf, base.decimals as u32),
        };
        self.out.push(b'\'');
        self.out.extend_from_slice(&buf[..len]);
        self.out.push(b'\'');
    }

    fn literal(&mut self, l: &Literal, base: &ItemBase) {
        match &l.value {
            CachedValue::Int(v) if l.typed => self.text(if *v != 0 { "true" } else { "false" }),
            CachedValue::Real(_) | CachedValue::String(_) if l.presentation.is_some() => {
                self.out
                    .extend_from_slice(l.presentation.as_deref().unwrap_or_default());
            }
            CachedValue::String(s) => self.string(s, l.cs_specified, base),
            CachedValue::Date(_) | CachedValue::Time(_) | CachedValue::Datetime(_) if l.typed => {
                self.text(match &l.value {
                    CachedValue::Date(_) => "DATE",
                    CachedValue::Time(_) => "TIME",
                    _ => "TIMESTAMP",
                });
                self.value(&l.value, base);
            }
            v => self.value(v, base),
        }
    }

    /// `Item_string::print`
    fn string(&mut self, s: &SqlString, cs_specified: bool, base: &ItemBase) {
        let introducer = self.has(QT_FORCE_INTRODUCERS) || !self.has(QT_WITHOUT_INTRODUCERS) && cs_specified;
        if introducer {
            self.out.push(b'_');
            self.text(base.collation.collation.csname);
        }
        self.out.push(b'\'');
        // Where the text is wanted in another character set it is the one of the system, which `out` is in.
        if self.has(QT_TO_SYSTEM_CHARSET) && introducer {
            let text = session::sql_time::ErrConvString::from_bytes(s.as_bytes(), my_charset_bin);
            self.out.extend_from_slice(text.as_bytes());
        } else if introducer {
            s.print(self.out);
        } else {
            self.escaped(s);
        }
        self.out.push(b'\'');
    }

    /// `String::print`, in the character set that is asked for.
    pub fn escaped(&mut self, s: &SqlString) {
        if self.has(QT_TO_SYSTEM_CHARSET | QT_TO_ARGUMENT_CHARSET) {
            let mut converted = SqlString::default();
            converted.copy_converted(s.as_bytes(), s.charset(), my_charset_utf8mb3_general_ci);
            converted.print(self.out);
        } else {
            s.print(self.out);
        }
    }
}

impl Items {
    /// `ItemToString`: the text of an item, for a message or a trace.
    pub fn to_text(&self, thd: &Thd, id: ItemId, query_type: u32) -> Vec<u8> {
        let mut out = Vec::new();
        Printer::new(self, thd, &mut out, query_type).item(id);
        out
    }
}

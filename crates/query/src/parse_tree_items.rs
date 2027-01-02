// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_items.cc, and every `do_itemize()` of sql/item*.cc.

//! `itemize()`: makes the items of an expression from its parse tree, and counts in the query block what the resolver has to make room for.

use crate::Resolver;
use crate::parse_tree_nodes::{ParseContext, check_column_name};
use crate::sql_lex::*;
use errors::*;
use gis::GeometryType;
use handler::FieldType;
use item::item_cmpfunc::*;
use item::item_create::*;
use item::item_func::*;
use item::item_func_var::*;
use item::item_json_func::*;
use item::item_json_value::*;
use item::item_regexp_func::*;
use item::item_rollup::ItemFuncGrouping;
use item::item_strfunc::*;
use item::item_timefunc::*;
use item::item_udf_func::{ItemFuncUdfStr, find_udf};
use item::*;
use parser::{
    CastTarget, CompCreator, Expr, FuncClass, FuncDecClass, GrammarSelector, JsonConstructorNullClause, JsonOnResponse,
    LexString, PartialTree, PtExpr, PtExprKind, PtSubquery, PtiTextLiteral, Statement, SumClass, TextLiteralClass,
};
use session::set_var::{SystemVariableRef, VarType};
use session::{Reported, STACK_MIN_SIZE, Sqlcom};
use strings::{CharsetInfo, SqlString, my_charset_utf8mb3_general_ci as system_charset_info};

impl Lex {
    /// `set_stmt_unsafe`, `safe_to_cache_query` and `set_uncacheable` of the functions called by name.
    fn note_function(&mut self, block: QueryBlockId, name: &str) {
        const NOTHING: u8 = 0;
        let (is_unsafe, cause) = match name {
            "rand" | "random_bytes" | "uuid" => (true, UNCACHEABLE_RAND),
            "aes_encrypt" | "aes_decrypt" | "get_lock" | "release_lock" | "release_all_locks" | "is_free_lock"
            | "is_used_lock" | "sleep" | "load_file" => (true, UNCACHEABLE_SIDEEFFECT),
            "last_insert_id" | "benchmark" => (false, UNCACHEABLE_SIDEEFFECT),
            "row_count"
            | "found_rows"
            | "version"
            | "version_with_update"
            | "user"
            | "uuid_short"
            | "icu_version"
            | "source_pos_wait"
            | "wait_for_executed_gtid_set" => (true, NOTHING),
            _ => (false, NOTHING),
        };
        if is_unsafe {
            self.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_SYSTEM_FUNCTION;
        }
        if cause != NOTHING {
            self.set_uncacheable(block, cause);
        }
    }
}

fn comparison(op: CompCreator) -> Functype {
    match op {
        CompCreator::Eq => Functype::Eq,
        CompCreator::Equal => Functype::Equal,
        CompCreator::Ge => Functype::Ge,
        CompCreator::Gt => Functype::Gt,
        CompCreator::Le => Functype::Le,
        CompCreator::Lt => Functype::Lt,
        CompCreator::Ne => Functype::Ne,
    }
}

fn bool_test(test: parser::BoolTest) -> BoolTest {
    match test {
        parser::BoolTest::IsTrue => BoolTest::IsTrue,
        parser::BoolTest::IsFalse => BoolTest::IsFalse,
        parser::BoolTest::NotTrue => BoolTest::NotTrue,
        parser::BoolTest::NotFalse => BoolTest::NotFalse,
        parser::BoolTest::Negated => BoolTest::Negated,
    }
}

/// `Cast_type`, for the functions that make a value of JSON one of another type.
fn json_cast(target: CastTarget, cs: Option<&'static CharsetInfo>, length: u32, precision: u32) -> JsonCast {
    match target {
        CastTarget::SignedInt => JsonCast::SignedInt,
        CastTarget::UnsignedInt => JsonCast::UnsignedInt,
        CastTarget::Date => JsonCast::Date,
        CastTarget::Time => JsonCast::Time(precision as u8),
        CastTarget::Datetime => JsonCast::Datetime(precision as u8),
        CastTarget::Year => JsonCast::Year,
        CastTarget::Char => JsonCast::Char(length, cs),
        CastTarget::Decimal => JsonCast::Decimal(length, precision as u8),
        CastTarget::Json => JsonCast::Json,
        CastTarget::Float => JsonCast::Float,
        CastTarget::Double => JsonCast::Double,
        CastTarget::Point => JsonCast::Geometry("POINT"),
        CastTarget::Linestring => JsonCast::Geometry("LINESTRING"),
        CastTarget::Polygon => JsonCast::Geometry("POLYGON"),
        CastTarget::Multipoint => JsonCast::Geometry("MULTIPOINT"),
        CastTarget::Multilinestring => JsonCast::Geometry("MULTILINESTRING"),
        CastTarget::Multipolygon => JsonCast::Geometry("MULTIPOLYGON"),
        CastTarget::Geometrycollection => JsonCast::Geometry("GEOMETRYCOLLECTION"),
    }
}

fn geometry_cast(to: GeometryType) -> Box<dyn FuncImpl> {
    Box::new(item::item_geofunc_cast::ItemTypecastGeometry(to))
}

/// The constructor of a class that takes expressions only. `None`: `item` does not have it yet.
fn new_func(class: FuncClass) -> Option<Box<dyn FuncImpl>> {
    Some(match class {
        FuncClass::ItemFuncGrouping => Box::new(ItemFuncGrouping::default()),
        FuncClass::ItemFuncXor => Box::new(ItemFuncXor),
        FuncClass::ItemFuncPoint => Box::new(item::item_geofunc::ItemFuncPoint),
        FuncClass::ItemTypecastPoint => geometry_cast(GeometryType::Point),
        FuncClass::ItemTypecastLinestring => geometry_cast(GeometryType::Linestring),
        FuncClass::ItemTypecastPolygon => geometry_cast(GeometryType::Polygon),
        FuncClass::ItemTypecastMultipoint => geometry_cast(GeometryType::Multipoint),
        FuncClass::ItemTypecastMultilinestring => geometry_cast(GeometryType::Multilinestring),
        FuncClass::ItemTypecastMultipolygon => geometry_cast(GeometryType::Multipolygon),
        FuncClass::ItemTypecastGeometrycollection => geometry_cast(GeometryType::Geometrycollection),
        FuncClass::ItemFuncNot => Box::new(ItemFuncNot),
        FuncClass::ItemFuncIsnull => Box::new(ItemFuncIsnull::new(false)),
        FuncClass::ItemFuncIsnotnull => Box::new(ItemFuncIsnull::new(true)),
        FuncClass::ItemFuncEq => Box::new(ItemFuncComparison::new(Functype::Eq)),
        FuncClass::ItemFuncLike => Box::<ItemFuncLike>::default(),
        FuncClass::ItemFuncPlus => Box::new(ItemFuncPlus),
        FuncClass::ItemFuncMinus => Box::new(ItemFuncMinus),
        FuncClass::ItemFuncMul => Box::new(ItemFuncMul),
        FuncClass::ItemFuncDiv => Box::<ItemFuncDiv>::default(),
        FuncClass::ItemFuncMod => Box::new(ItemFuncMod),
        FuncClass::ItemFuncDivInt => Box::<ItemFuncDivInt>::default(),
        FuncClass::ItemFuncNeg => Box::new(ItemFuncNeg),
        FuncClass::ItemFuncBitOr => Box::new(ItemFuncBit::new(BitOp::Or)),
        FuncClass::ItemFuncBitAnd => Box::new(ItemFuncBit::new(BitOp::And)),
        FuncClass::ItemFuncBitXor => Box::new(ItemFuncBit::new(BitOp::Xor)),
        FuncClass::ItemFuncBitNeg => Box::new(ItemFuncBit::new(BitOp::Neg)),
        FuncClass::ItemFuncShiftLeft => Box::new(ItemFuncBit::new(BitOp::ShiftLeft)),
        FuncClass::ItemFuncShiftRight => Box::new(ItemFuncBit::new(BitOp::ShiftRight)),
        FuncClass::ItemFuncDayofmonth => Box::new(ItemFuncDayofmonth),
        FuncClass::ItemFuncHour => Box::new(ItemFuncHour),
        FuncClass::ItemFuncMinute => Box::new(ItemFuncMinute),
        FuncClass::ItemFuncSecond => Box::new(ItemFuncSecond),
        FuncClass::ItemFuncMicrosecond => Box::new(ItemFuncMicrosecond),
        FuncClass::ItemFuncMonth => Box::new(ItemFuncMonth),
        FuncClass::ItemFuncQuarter => Box::new(ItemFuncQuarter),
        FuncClass::ItemFuncYear => Box::new(ItemFuncYear),
        FuncClass::ItemFuncWeek => Box::new(ItemFuncWeek { with_year: false }),
        FuncClass::ItemFuncCurdateLocal => Box::new(ItemFuncCurdate { utc: false }),
        FuncClass::ItemFuncCurdateUtc => Box::new(ItemFuncCurdate { utc: true }),
        FuncClass::ItemTypecastDate => Box::new(ItemTypecastDate { explicit: true }),
        FuncClass::ItemTypecastTime => Box::new(ItemTypecastTime { decimals: None }),
        FuncClass::ItemTypecastDatetime => Box::new(ItemTypecastDatetime {
            decimals: None,
            explicit: true,
        }),
        FuncClass::ItemTypecastYear => Box::new(ItemTypecastYear),
        FuncClass::ItemFuncRegexpLike => Box::new(ItemFuncRegexp::new(RegexpKind::Like)),
        FuncClass::ItemFuncConcat => Box::new(ItemFuncConcat),
        FuncClass::ItemFuncInsert => Box::new(ItemFuncInsert),
        FuncClass::ItemFuncLeft => Box::new(ItemFuncLeftRight { right: false }),
        FuncClass::ItemFuncRight => Box::new(ItemFuncLeftRight { right: true }),
        FuncClass::ItemFuncSubstr => Box::new(ItemFuncSubstr),
        FuncClass::ItemFuncCharset => Box::new(ItemFuncCharset { collation: false }),
        FuncClass::ItemFuncCollation => Box::new(ItemFuncCharset { collation: true }),
        FuncClass::ItemFuncDatabase => Box::new(ItemFuncDatabase),
        FuncClass::ItemFuncUser => Box::<ItemFuncUser>::default(),
        FuncClass::ItemFuncFormat => Box::<ItemFuncFormat>::default(),
        FuncClass::ItemFuncRepeat => Box::new(ItemFuncRepeat),
        FuncClass::ItemFuncReplace => Box::new(ItemFuncReplace),
        FuncClass::ItemFuncReverse => Box::new(ItemFuncReverse),
        FuncClass::ItemFuncSoundex => Box::new(ItemFuncSoundex),
        FuncClass::ItemFuncLocate => Box::new(ItemFuncLocate { is_instr: false }),
        FuncClass::ItemFuncAscii => Box::new(ItemFuncAscii),
        FuncClass::ItemFuncRowCount => Box::new(ItemFuncRowCount),
        FuncClass::ItemFuncLog => Box::new(ItemFuncLog),
        FuncClass::ItemTypecastSigned => Box::new(ItemTypecastInt::signed()),
        FuncClass::ItemTypecastUnsigned => Box::new(ItemTypecastInt::unsigned()),
        FuncClass::ItemFuncInterval => Box::<ItemFuncInterval>::default(),
        FuncClass::ItemFuncCoalesce => Box::new(ItemFuncCoalesce("coalesce")),
        FuncClass::ItemFuncIf => Box::new(ItemFuncIf),
        FuncClass::ItemTypecastJson => Box::new(ItemJsonFunc::new(JsonKind::Cast)),
        FuncClass::ItemFuncJsonExtract => Box::new(ItemJsonFunc::new(JsonKind::Extract)),
        FuncClass::ItemFuncJsonUnquote => Box::new(ItemFuncJsonStr(JsonStrKind::Unquote)),
        FuncClass::ItemFuncMemberOf => Box::new(ItemFuncJsonInt::new(JsonIntKind::MemberOf)),
        _ => return None,
    })
}

/// The aggregate of a class. `None`: `item` does not have it yet.
fn new_sum(class: SumClass, distinct: bool) -> Option<Box<dyn SumImpl>> {
    Some(match class {
        SumClass::Count | SumClass::CountSym => Box::new(ItemSumCount::new(distinct)),
        SumClass::Sum => Box::new(ItemSumSum::sum(distinct)),
        SumClass::Avg => Box::new(ItemSumSum::avg(distinct)),
        SumClass::Min => Box::new(ItemSumHybrid::new(true)),
        SumClass::Max => Box::new(ItemSumHybrid::new(false)),
        SumClass::And => Box::new(ItemSumBit::new(BitOp::And)),
        SumClass::Or => Box::new(ItemSumBit::new(BitOp::Or)),
        SumClass::Xor => Box::new(ItemSumBit::new(BitOp::Xor)),
        SumClass::Std => Box::new(ItemSumVariance::new(true, false)),
        SumClass::StdSamp => Box::new(ItemSumVariance::new(true, true)),
        SumClass::Variance => Box::new(ItemSumVariance::new(false, false)),
        SumClass::VarianceSamp => Box::new(ItemSumVariance::new(false, true)),
        SumClass::JsonArray(_) => Box::new(ItemSumJson::new(false)),
        SumClass::JsonObject => Box::new(ItemSumJson::new(true)),
        SumClass::Collect => Box::new(ItemSumCollect::new(distinct)),
    })
}

impl Resolver<'_> {
    /// `PTI_context`: the condition of WHERE, HAVING or QUALIFY.
    pub fn itemize_clause(
        &mut self,
        pc: &mut ParseContext,
        expr: Option<Expr>,
        place: ParsingContext,
    ) -> Result<Option<ItemId>, Reported> {
        let Some(expr) = expr else { return Ok(None) };
        self.lex[pc.select].parsing_place = place;
        let item = self.itemize(pc, expr)?;
        let item = self.items.make_condition(item);
        self.lex[pc.select].parsing_place = ParsingContext::None;
        self.items.apply_is_true(item);
        Ok(Some(item))
    }

    pub fn itemize_all(
        &mut self,
        pc: &mut ParseContext,
        list: impl IntoIterator<Item = Expr>,
    ) -> Result<Vec<ItemId>, Reported> {
        list.into_iter().map(|expr| self.itemize(pc, expr)).collect()
    }

    /// The items of all `?` in the order of the text, which the parser makes: a common table expression is taken apart later than what
    /// stands behind it, or never.
    pub(crate) fn make_params(&mut self) -> Result<(), Reported> {
        for index in self.lex.param_list.len()..self.lex.param_positions.len() {
            let mut item = Item::param(self.lex.param_positions[index]);
            if let Some(value) = self.lex.param_values.get(index) {
                item.bind_param(&value.value, value.unsigned);
                if let Some(derived) = &value.derived {
                    item.base = (**derived).clone();
                    if let ItemKind::Param(param) = &item.kind {
                        param.convert_value(self.thd, &item.base)?;
                    }
                }
            }
            let item = self.items.add(item);
            self.lex.param_list.push(item);
        }
        Ok(())
    }

    /// `Item::itemize`
    pub fn itemize(&mut self, pc: &mut ParseContext, expr: Expr) -> Result<ItemId, Reported> {
        use ParsingContext::*;
        self.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        let PtExpr { pos, kind } = expr.into_inner();
        if matches!(
            self.lex[pc.select].parsing_place,
            SelectList | Having | Qualify | OrderBy
        ) {
            self.lex[pc.select].select_n_having_items += 1;
        }
        let item = match kind {
            // Names.
            PtExprKind::SimpleIdentIdent { ident } => {
                let b = &self.lex[pc.select];
                let is_ref = b.parsing_place == Having && b.in_sum_expr == 0
                    || b.parsing_place == Qualify && b.in_window_expr == 0;
                return Ok(self.new_name(pc, [Option::None; 2], &ident, is_ref));
            }
            PtExprKind::SpLocal { .. } if !self.lex.parsing_options.allows_variable => {
                return Err(self.thd.my_error(ER_VIEW_SELECT_VARIABLE, &[]));
            }
            PtExprKind::SpLocal { name, offset } => {
                self.lex.sp_variable_uses.push(SpVariableUse {
                    start: pos.raw.start,
                    end: pos.raw.end,
                    offset,
                    name: name.as_bytes().into(),
                    is_limit: false,
                });
                Item {
                    base: ItemBase {
                        used_tables: INNER_TABLE_BIT,
                        nullable: true,
                        ..Default::default()
                    },
                    kind: ItemKind::SpLocal {
                        name: name.as_bytes().into(),
                        offset,
                    },
                }
            }
            PtExprKind::SystemString { str } => Item::string(
                str.to_vec(),
                strings::my_charset_utf8mb3_general_ci,
                Derivation::Coercible,
            ),
            PtExprKind::TriggerField { new_row, name } => {
                SpFrame::check_trigger_field(self.thd, new_row, &name)?;
                let mut base = ItemBase {
                    used_tables: INNER_TABLE_BIT,
                    ..Default::default()
                };
                base.item_name.set(&name);
                Item {
                    base,
                    kind: ItemKind::TriggerField {
                        new_row,
                        name: name.as_bytes().into(),
                        field_index: 0,
                    },
                }
            }
            PtExprKind::SimpleIdentNospvarIdent { ident } => {
                let is_ref = self.is_having_name(pc);
                return Ok(self.new_name(pc, [Option::None; 2], &ident, is_ref));
            }
            PtExprKind::SimpleIdentQ { db, table, field } => {
                if self.lex[pc.select].no_table_names_allowed {
                    let args = [table.as_bytes().into(), self.lex.where_.into()];
                    return Err(self.thd.my_error(ER_TABLENAME_NOT_ALLOWED_HERE, &args));
                }
                let is_ref = self.is_having_name(pc);
                return Ok(self.new_name(pc, [db.as_ref(), Some(&table)], &field, is_ref));
            }
            PtExprKind::Asterisk {
                opt_schema_name,
                opt_table_name,
            } => {
                self.lex[pc.select].with_wild += 1;
                Item {
                    base: ItemBase::default(),
                    kind: ItemKind::Asterisk {
                        context: self.current_context().0,
                        db: opt_schema_name.as_deref().map(Into::into),
                        table: opt_table_name.as_deref().map(Into::into),
                    },
                }
            }

            // Literals.
            PtExprKind::Null => Item::null(),
            PtExprKind::Int { num } => Item::int_literal(&num, false),
            PtExprKind::Uint { num } => Item::int_literal(&num, true),
            PtExprKind::Decimal { num } => Item::decimal_literal(&num),
            PtExprKind::Float { num } => match Item::float_literal(&num) {
                Some(item) => item,
                Option::None => {
                    let args = ["double".into(), num.as_bytes().into()];
                    return Err(self.thd.my_error(ER_ILLEGAL_VALUE_FOR_TYPE, &args));
                }
            },
            PtExprKind::HexString { digits } => Item::hex(&digits),
            PtExprKind::BinString { digits } => Item::bin(&digits),
            PtExprKind::LiteralUnderscoreCharsetHexNum { charset, literal }
            | PtExprKind::LiteralUnderscoreCharsetBinNum { charset, literal } => {
                let mut value = SqlString::default();
                value.copy_aligned(&literal, charset);
                self.check_literal(&mut value, true)?;
                let mut item = Item::string(value.into_vec(), charset, Derivation::Coercible);
                item.base.item_name = ItemName::default();
                set_cs_specified(&mut item);
                item
            }
            PtExprKind::NegLiteral { literal } => {
                let id = self.itemize(pc, literal)?;
                let Item { base, kind } = &self.items[id];
                let (base, kind) = match kind {
                    ItemKind::Literal(l) => (base.clone(), ItemKind::Literal(l.clone())),
                    _ => return Err(self.not_supported("a sign before this")),
                };
                Item { base, kind }.negated_literal()
            }
            PtExprKind::TextLiteral(literal) => self.text_literal(*literal)?,
            PtExprKind::String { str } => {
                Item::string(str.to_vec(), self.collation_connection(), Derivation::Coercible)
            }
            PtExprKind::TemporalLiteral { literal, field_type } => {
                let data_type = match field_type {
                    mysys::TimestampType::Date => FieldType::Date,
                    mysys::TimestampType::Time => FieldType::Time,
                    _ => FieldType::Datetime,
                };
                let text = SqlString::from_bytes(&literal, self.client_charset());
                create_temporal_literal(self.thd, &text, data_type)?
            }
            PtExprKind::OdbcDate { ident, expr } => {
                let id = self.itemize(pc, expr)?;
                return self.odbc_date(&ident, id);
            }
            PtExprKind::Param { index } => {
                self.variables_allowed()?;
                // A common table expression that is parsed again has the parameters of the first time.
                let index = (index + self.lex.first_param) as usize;
                return match self.lex.param_list.get(index) {
                    Some(&param) => Ok(param),
                    _ => Err(self.not_supported("a parameter here")),
                };
            }
            PtExprKind::LimitOptionParamMarker { param_marker } => {
                let param = self.itemize(pc, param_marker)?;
                return self.check_limit_param(param);
            }

            // Variables.
            PtExprKind::UserVariable { name } => {
                self.variables_allowed()?;
                self.lex.set_uncacheable(pc.select, UNCACHEABLE_RAND);
                Item::func(Box::new(ItemFuncGetUserVar::new(&name)), [])
            }
            PtExprKind::VariableAuxSetVar { name, expr } => {
                let args = self.itemize_args(pc, [expr], "set_user_var")?;
                self.variables_allowed()?;
                self.lex.set_uncacheable(pc.select, UNCACHEABLE_RAND);
                let set = ItemFuncSetUserVar::new(&name);
                self.lex.set_var_list.push(set.name.clone());
                Item::func(Box::new(set), args)
            }
            PtExprKind::GetSystemVariable {
                scope,
                opt_prefix,
                name,
                ..
            } => {
                self.variables_allowed()?;
                return self.system_variable(pc, scope, opt_prefix.as_ref(), &name);
            }

            // Conditions.
            PtExprKind::TruthTransform { expr, truth_test } => {
                let id = self.itemize(pc, expr)?;
                return Ok(self.items.truth_test(id, bool_test(truth_test)));
            }
            PtExprKind::CompOp {
                left,
                boolfunc2creator,
                right,
            } => {
                let left = self.itemize(pc, left)?;
                let right = self.itemize(pc, right)?;
                return self
                    .items
                    .new_comparison(self.thd, comparison(boolfunc2creator), left, right);
            }
            PtExprKind::CompOpAll {
                left,
                comp_op,
                is_all,
                subselect,
            } => {
                let left = self.itemize(pc, left)?;
                let query = self.contextualize_subquery(pc, *subselect)?;
                self.test_limit(query)?;
                let is_in = matches!((comp_op, is_all), (CompCreator::Eq, false) | (CompCreator::Ne, true));
                let id = self.new_subselect(
                    query,
                    match is_in {
                        true => SubselectKind::In { left },
                        false => SubselectKind::AllAny {
                            left,
                            op: comparison(comp_op),
                            all: is_all,
                        },
                    },
                );
                return Ok(if is_in && is_all {
                    self.items.truth_test(id, BoolTest::Negated)
                } else {
                    id
                });
            }
            PtExprKind::InSubselect { left, subquery } => {
                let left = self.itemize(pc, left)?;
                let query = self.contextualize_subquery(pc, *subquery)?;
                self.test_limit(query)?;
                return Ok(self.new_subselect(query, SubselectKind::In { left }));
            }
            PtExprKind::HandleSql2003Note184Exception {
                left,
                is_negation,
                right,
            } => {
                let left = self.itemize(pc, left)?;
                let right = self.itemize(pc, right)?;
                if let ItemKind::Subselect(s) = &self.items[right].kind
                    && s.kind == SubselectKind::SingleRow
                {
                    // `a IN ((SELECT ...))` is `a IN (SELECT ...)`.
                    let query = s.query;
                    self.test_limit(query)?;
                    let id = self.new_subselect(query, SubselectKind::In { left });
                    return Ok(match is_negation {
                        true => self.items.truth_test(id, BoolTest::Negated),
                        false => id,
                    });
                }
                let op = if is_negation { Functype::Ne } else { Functype::Eq };
                Item::func(Box::new(ItemFuncComparison::new(op)), [left, right])
            }
            PtExprKind::FuncIn { list, is_negation } => {
                let list = self.itemize_args(pc, list, "in")?;
                Item::func(Box::new(ItemFuncIn::new(is_negation)), list)
            }
            PtExprKind::FuncBetween { args, is_negation } => {
                let args = self.itemize_args(pc, args, "between")?;
                Item::func(Box::new(ItemFuncBetween::new(is_negation)), args)
            }
            PtExprKind::FuncCase {
                when_list,
                first_expr,
                else_expr,
            } => {
                let list = self.itemize_args(pc, when_list, "case")?;
                let first = first_expr.map(|e| self.itemize(pc, e)).transpose()?;
                let otherwise = else_expr.map(|e| self.itemize(pc, e)).transpose()?;
                let cases: Vec<_> = list
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[when, then]| (when, then))
                    .collect();
                ItemFuncCase::item(&cases, first, otherwise)
            }

            // Subqueries.
            PtExprKind::SinglerowSubselect { subselect } => {
                let query = self.contextualize_subquery(pc, *subselect)?;
                self.lex[pc.select].n_scalar_subqueries += 1;
                return Ok(self.new_subselect(query, SubselectKind::SingleRow));
            }
            PtExprKind::ExistsSubselect { subselect } => {
                let query = self.contextualize_subquery(pc, *subselect)?;
                return Ok(self.new_subselect(query, SubselectKind::Exists));
            }

            // Functions.
            PtExprKind::Func { class, args } => return self.itemize_func(pc, class, args),
            PtExprKind::DefaultValue { expr } => {
                if let Some(PtExprKind::SpLocal { name, .. }) = expr.as_ref().map(|e| &e.kind) {
                    return Err(self.thd.my_error(ER_WRONG_COLUMN_NAME, &[name.as_bytes().into()]));
                }
                Item {
                    kind: ItemKind::DefaultValue(expr.map(|e| self.itemize(pc, e)).transpose()?),
                    base: ItemBase::default(),
                }
            }
            PtExprKind::InsertValue { expr } => Item {
                kind: ItemKind::InsertValue(self.itemize(pc, expr)?),
                base: ItemBase::default(),
            },
            PtExprKind::FuncRoundTruncate { args } => {
                let args = self.itemize_args(pc, args, "truncate")?;
                Item::func(Box::new(ItemFuncRound { truncate: true }), args)
            }
            PtExprKind::FuncDec { class, args, dec } => {
                let decimals = dec;
                let imp: Box<dyn FuncImpl> = match class {
                    FuncDecClass::PtiFunctionCallNonkeywordSysdate if !self.thd.variables.sysdate_is_now => {
                        self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_SYSTEM_FUNCTION;
                        Box::new(ItemFuncSysdate { decimals })
                    }
                    FuncDecClass::ItemFuncNowLocal
                    | FuncDecClass::PtiFunctionCallNonkeywordNow
                    | FuncDecClass::PtiFunctionCallNonkeywordSysdate => Box::new(ItemFuncNow { utc: false, decimals }),
                    FuncDecClass::ItemFuncNowUtc => Box::new(ItemFuncNow { utc: true, decimals }),
                    FuncDecClass::ItemFuncCurtimeLocal => Box::new(ItemFuncCurtime { utc: false, decimals }),
                    FuncDecClass::ItemFuncCurtimeUtc => Box::new(ItemFuncCurtime { utc: true, decimals }),
                    FuncDecClass::ItemTypecastTime => Box::new(ItemTypecastTime {
                        decimals: Some(decimals),
                    }),
                    FuncDecClass::ItemTypecastDatetime => Box::new(ItemTypecastDatetime {
                        decimals: Some(decimals),
                        explicit: true,
                    }),
                };
                self.lex.safe_to_cache_query = false;
                let args = self.itemize_args(pc, args, imp.func_name())?;
                Item::func(imp, args)
            }
            PtExprKind::FuncAddInterval {
                a,
                b,
                int_type: interval_type,
                subtract,
            } => {
                let args = self.itemize_args(pc, [a, b], "date_add_interval")?;
                let imp = ItemFuncAddInterval {
                    interval_type,
                    subtract,
                };
                Item::func(Box::new(imp), args)
            }
            PtExprKind::FuncAddTime { args } => {
                let args = self.itemize_args(pc, args, "add_time")?;
                let imp = ItemFuncAddTime {
                    datetime: true,
                    subtract: false,
                };
                Item::func(Box::new(imp), args)
            }
            PtExprKind::FuncTimestampDiff { a, b, int_type } => {
                let args = self.itemize_args(pc, [a, b], "timestampdiff")?;
                Item::func(Box::new(ItemFuncTimestampDiff(int_type)), args)
            }
            PtExprKind::Extract { int_type, expr } => {
                let args = self.itemize_args(pc, [expr], "extract")?;
                Item::func(Box::new(ItemExtract(int_type)), args)
            }
            PtExprKind::FuncGetFormat { date_type, expr } => {
                let args = self.itemize_args(pc, [expr], "get_format")?;
                Item::func(Box::new(ItemFuncGetFormat(date_type)), args)
            }
            PtExprKind::FuncAtTimeZone {
                datetime,
                specifier,
                is_interval,
            } => {
                let args = self.itemize_args(pc, [datetime], "time_zone")?;
                let specifier = specifier.as_bytes().into();
                Item::func(Box::new(ItemFuncAtTimeZone { specifier, is_interval }), args)
            }
            PtExprKind::FuncTrim { args, mode } => {
                let mode = match mode {
                    parser::TrimMode::BothDefault => TrimMode::BothDefault,
                    parser::TrimMode::Both => TrimMode::Both,
                    parser::TrimMode::Leading => TrimMode::Leading,
                    parser::TrimMode::Trailing => TrimMode::Trailing,
                };
                let args = self.itemize_args(pc, args, "trim")?;
                Item::func(Box::new(ItemFuncTrim(mode)), args)
            }
            PtExprKind::FuncChar { list, charset } => {
                let args = self.itemize_args(pc, list, "char")?;
                Item::func(Box::new(ItemFuncChar(charset)), args)
            }
            PtExprKind::FuncConvCharset { expr, charset } => {
                let args = self.itemize_args(pc, [expr], "convert")?;
                Item::func(Box::new(ItemCharsetConversion::convert(charset)), args)
            }
            PtExprKind::TypecastChar { a, length, charset } => {
                let args = self.itemize_args(pc, [a], "cast_as_char")?;
                Item::func(Box::new(ItemCharsetConversion::cast(charset, length)), args)
            }
            PtExprKind::FuncJsonValue(value) => {
                let parser::ItemFuncJsonValue {
                    arg,
                    path,
                    cast_type,
                    length,
                    precision,
                    on_empty,
                    on_error,
                } = *value;
                let mut args = self.itemize_args(pc, [arg, path], "json_value")?;
                let mut responses = [JsonResponse::Implicit; 2];
                for (place, response) in responses.iter_mut().zip([on_empty, on_error]) {
                    *place = match response {
                        JsonOnResponse::Error => JsonResponse::Error,
                        JsonOnResponse::NullValue => JsonResponse::NullValue,
                        JsonOnResponse::Implicit => JsonResponse::Implicit,
                        JsonOnResponse::Default(_) => JsonResponse::Default,
                    };
                    let value = match response {
                        JsonOnResponse::Default(expr) => self.itemize_args(pc, [expr], "json_value")?[0],
                        _ => self.items.add(Item::null()),
                    };
                    args.push(value);
                }
                let target = json_cast(cast_type.target, cast_type.charset, length as u32, precision);
                if let JsonCast::Geometry(name) = target {
                    let args = ["JSON".into(), name.into()];
                    return Err(self.thd.my_error(ER_INVALID_CAST_TO_GEOMETRY, &args));
                }
                let [on_empty, on_error] = responses;
                Item::func(Box::new(ItemFuncJsonValue::new(target, on_empty, on_error)), args)
            }
            PtExprKind::FuncSetCollation { expr, collation } => {
                let args = self.itemize_args(pc, [expr], "collate")?;
                let name = collation.as_bytes().into();
                Item::func(Box::new(ItemFuncSetCollation { name }), args)
            }
            PtExprKind::FuncWeightString {
                expr,
                result_length,
                num_codepoints,
                flags,
                as_binary,
            } => {
                let mut arg = self.itemize_args(pc, [expr], "weight_string")?[0];
                if as_binary {
                    let cast = ItemCharsetConversion::cast(strings::my_charset_bin, num_codepoints.into());
                    arg = self.items.add(Item::func(Box::new(cast), [arg]));
                }
                let imp = ItemFuncWeightString {
                    result_length,
                    num_codepoints,
                    flags,
                    as_binary,
                };
                Item::func(Box::new(imp), [arg])
            }
            PtExprKind::TypecastDecimal { a, length, dec } => {
                let dec = dec as u8;
                let args = self.itemize_args(pc, [a], "cast_as_decimal")?;
                Item::func(Box::new(ItemTypecastDecimal { length, dec }), args)
            }
            PtExprKind::TypecastReal { a, as_double } => {
                let args = self.itemize_args(pc, [a], "cast_as_real")?;
                Item::func(Box::new(ItemTypecastReal { as_double }), args)
            }
            PtExprKind::FunctionCallGenericIdentSys {
                ident,
                opt_udf_expr_list,
            } => {
                self.sp_check_name(&ident)?;
                let Some(builder) = find_native_function_builder(&ident) else {
                    if let Some(udf) = find_udf(&ident) {
                        let args = self.itemize_all(pc, opt_udf_expr_list)?;
                        self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_UDF;
                        self.lex.safe_to_cache_query = false;
                        return Ok(self.items.add(Item::func(Box::new(ItemFuncUdfStr(udf)), args)));
                    }
                    let Some(db) = self.thd.db().cloned() else {
                        return Err(self.thd.my_error(ER_NO_DB_ERROR, &[]));
                    };
                    return self.stored_function(pc, &db, &ident, false, opt_udf_expr_list);
                };
                let count = opt_udf_expr_list.len();
                check_native(self.thd, builder, &ident, count, self.lex.parsing_system_view)?;
                let args = self.itemize_args(pc, opt_udf_expr_list, builder.name)?;
                self.lex.note_function(pc.select, builder.name);
                return create_native(&mut self.items_context(), builder, &ident, &args);
            }
            PtExprKind::FunctionCallGeneric2d {
                db,
                func,
                opt_expr_list,
            } => {
                let db = self.check_and_convert_db_name(&db)?;
                self.sp_check_name(&func)?;
                return self.stored_function(pc, &db, &func, true, opt_expr_list);
            }
            PtExprKind::UdfExpr {
                expr,
                select_alias,
                expr_loc,
            } => {
                let id = self.itemize(pc, expr)?;
                let name = &mut self.items[id].base.item_name;
                if let Some(alias) = select_alias {
                    name.copy(self.thd, &alias, system_charset_info, false);
                } else if !matches!(self.items[id].kind, ItemKind::Field(_) | ItemKind::Ref(_)) {
                    self.name_after_text(id, expr_loc);
                }
                return Ok(id);
            }
            PtExprKind::ExprWithAlias { expr, expr_loc, alias } => {
                let id = self.itemize(pc, expr)?;
                if let Some(alias) = alias {
                    if self.lex.sql_command == Sqlcom::CreateView && check_column_name(&alias) {
                        return Err(self.thd.my_error(ER_WRONG_COLUMN_NAME, &[alias.as_bytes().into()]));
                    }
                    let name = &mut self.items[id].base.item_name;
                    name.copy(self.thd, &alias, system_charset_info, false);
                } else if self.items[id].base.item_name.name.is_none() {
                    self.name_after_text(id, expr_loc);
                }
                return Ok(id);
            }

            // Aggregates.
            PtExprKind::Sum {
                class,
                distinct,
                args,
                window,
            } => {
                // MIN and MAX leave DISTINCT out.
                let keeps = matches!(
                    class,
                    SumClass::Count | SumClass::Sum | SumClass::Avg | SumClass::Collect
                );
                let distinct = distinct && keeps;
                if class == SumClass::JsonArray(JsonConstructorNullClause::AbsentOnNull) {
                    return Err(self.not_supported("JSON constructor null clause ABSENT ON NULL in JSON_ARRAYAGG"));
                }
                let Some(imp) = new_sum(class, distinct) else {
                    return Err(self.not_supported(&format!("{class:?}")));
                };
                let (mut args, window) = self.itemize_sum_args(pc, args, window)?;
                if class == SumClass::CountSym {
                    args.push(self.items.add(Item::int(0, false, 1)));
                }
                Item::sum(imp, args, distinct, window)
            }
            PtExprKind::FuncGroupConcat(concat) => {
                if concat.window.is_some() {
                    return Err(self.not_supported("group_concat as window function"));
                }
                let mut args = concat.select_list;
                let fields = args.len();
                let mut directions = Vec::new();
                for order in concat.opt_order_list.into_iter().flat_map(|list| list.value) {
                    directions.push(order.direction == parser::EnumOrder::Desc);
                    args.push(order.item);
                }
                let separator = SqlString::from_bytes(&concat.separator.str, concat.separator.charset);
                let (args, window) = self.itemize_sum_args(pc, args, Option::None)?;
                let imp = ItemFuncGroupConcat::new(fields, &directions, concat.distinct, separator);
                Item::sum(Box::new(imp), args, concat.distinct, window)
            }
            PtExprKind::FuncSpatialCollection { list, coll_type, .. } => {
                let args = self.itemize_args(pc, list, "geometry")?;
                let t = GeometryType::from_number(coll_type as u32).expect("the grammar names a type");
                Item::func(Box::new(item::item_geofunc::ItemFuncSpatialCollection(t)), args)
            }
            PtExprKind::WindowFunc {
                class,
                args,
                null_treatment,
                window,
            } => {
                use item::item_window::{ItemWindowFunction, NullTreatment, WindowFunctionKind as Kind};
                use parser::WindowFuncClass as Class;
                let kind = match class {
                    Class::RowNumber => Kind::RowNumber,
                    Class::Rank { dense: false } => Kind::Rank,
                    Class::Rank { dense: true } => Kind::DenseRank,
                    Class::CumeDist => Kind::CumeDist,
                    Class::PercentRank => Kind::PercentRank,
                    Class::Ntile => Kind::Ntile,
                    Class::LeadLag { is_lead } => Kind::LeadLag { is_lead },
                    Class::FirstLastValue { is_first } => Kind::FirstLastValue { is_first },
                    Class::NthValue { from_last } => Kind::NthValue { from_last },
                };
                let null_treatment = match null_treatment {
                    parser::NullTreatment::None => NullTreatment::None,
                    parser::NullTreatment::RespectNulls => NullTreatment::Respect,
                    parser::NullTreatment::IgnoreNulls => NullTreatment::Ignore,
                };
                let (args, window) = self.itemize_sum_args(pc, args, Some(window))?;
                Item::sum(
                    Box::new(ItemWindowFunction { kind, null_treatment }),
                    args,
                    false,
                    window,
                )
            }
            PtExprKind::FuncMatch { a, against, flags } => {
                let mut args = self.itemize_args(pc, a, "match")?;
                args.push(self.itemize(pc, against)?);
                self.lex.using_match = true;
                let block = &mut self.lex[pc.select];
                let in_where_only = matches!(block.parsing_place, Where | On);
                let imp = ItemFuncMatch::new(flags.into(), in_where_only);
                let item = self.items.add(Item::func(Box::new(imp), args));
                block.ftfunc_list.push(item);
                return Ok(item);
            }
            // Each needs a class that `item` does not have yet.
            other => {
                let text = format!("{other:?}");
                let name = text.split(['(', ' ', '{']).next().unwrap_or_default();
                return Err(self.not_supported(name));
            }
        };
        Ok(self.items.add(item))
    }

    /// `Item_param::set_from_user_var` of a parameter whose type is pinned to that of LIMIT.
    fn check_limit_param(&mut self, param: ItemId) -> Result<ItemId, Reported> {
        let ItemKind::Param(p) = &self.items[param].kind else {
            unreachable!("just made");
        };
        let place = self.lex.param_list.iter().position(|&id| id == param);
        let given = place.and_then(|i| self.lex.param_values.get(i));
        let value = given.map(|given| given.value.clone());
        match value {
            None | Some(CachedValue::Null) => Ok(param),
            Some(CachedValue::Int(v)) if v >= 0 || p.unsigned_actual.get() => {
                p.unsigned_actual.set(true);
                Ok(param)
            }
            Some(CachedValue::Int(_)) => {
                let args = ["unsigned integer".into(), "EXECUTE".into()];
                Err(self.thd.my_error(ER_DATA_OUT_OF_RANGE, &args))
            }
            Some(_) => Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["EXECUTE".into()])),
        }
    }

    /// `Create_sp_func::create`
    fn stored_function(
        &mut self,
        pc: &mut ParseContext,
        db: &[u8],
        name: &[u8],
        is_explicit: bool,
        args: parser::Args,
    ) -> Result<ItemId, Reported> {
        let name_text = String::from_utf8_lossy(name).into_owned();
        let args = self.itemize_args(pc, args, &name_text)?;
        self.lex[pc.select].n_stored_func_calls += 1;
        self.lex.safe_to_cache_query = false;
        self.lex.set_uncacheable(pc.select, UNCACHEABLE_SIDEEFFECT);
        self.lex.add_sroutine(RoutineType::Function, db, name);
        let view = self.lex.parsing_view.map(|view| {
            let top = &self.lex[self.lex.top_table(view)];
            (top.db[..].into(), top.table_name[..].into())
        });
        let function =
            item_func_sp::ItemFuncSp::new(db, name, is_explicit, view, self.lex.current_context().map(|c| c.0));
        Ok(self.items.add(Item::func(Box::new(function), args)))
    }

    /// `get_system_variable`, `PTI_get_system_variable`
    fn system_variable(
        &mut self,
        pc: &ParseContext,
        scope: parser::VarType,
        prefix: Option<&LexString>,
        name: &LexString,
    ) -> Result<ItemId, Reported> {
        if prefix.is_none()
            && [&b"warning_count"[..], b"error_count"]
                .iter()
                .any(|n| n.eq_ignore_ascii_case(name))
        {
            self.lex.keep_diagnostics = true;
        }
        let scope = match scope {
            parser::VarType::Default => VarType::Default,
            parser::VarType::Session => VarType::Session,
            _ => VarType::Global,
        };
        let var = match prefix {
            Some(prefix) => SystemVariableRef::new(self.thd, scope, &[prefix.as_bytes(), b".", name].concat()),
            None => SystemVariableRef::new(self.thd, scope, name),
        }?;
        if var.global || !var.var.is_written_to_binlog() {
            self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_SYSTEM_VARIABLE;
        }
        self.lex.set_uncacheable(pc.select, UNCACHEABLE_SIDEEFFECT);
        Ok(self.items.add(Item::func(Box::new(ItemFuncGetSystemVar::new(var)), [])))
    }

    /// `Item_func::do_itemize`: the arguments, which must have no names of their own.
    fn itemize_args(
        &mut self,
        pc: &mut ParseContext,
        args: impl IntoIterator<Item = Expr>,
        func_name: &str,
    ) -> Result<Vec<ItemId>, Reported> {
        let mut out = Vec::new();
        for arg in args {
            let id = self.itemize(pc, arg)?;
            if !self.items[id].base.item_name.is_autogenerated {
                let args = [func_name.into()];
                return Err(self.thd.my_error(ER_WRONG_PARAMETERS_TO_NATIVE_FCT, &args));
            }
            out.push(id);
        }
        Ok(out)
    }

    fn itemize_func(
        &mut self,
        pc: &mut ParseContext,
        class: FuncClass,
        args: parser::Args,
    ) -> Result<ItemId, Reported> {
        match class {
            FuncClass::ItemCondAnd | FuncClass::ItemCondOr => {
                let mut list = self.itemize_all(pc, args)?;
                for id in &mut list {
                    *id = self.items.make_condition(*id);
                }
                return Ok(self.items.new_cond(class == FuncClass::ItemCondAnd, list));
            }
            FuncClass::ItemRow => {
                let row = self.itemize_all(pc, args)?;
                let base = ItemBase::default();
                return Ok(self.items.add(Item {
                    base,
                    kind: ItemKind::Row(row),
                }));
            }
            FuncClass::ItemFuncTrue | FuncClass::ItemFuncFalse => {
                return Ok(self.items.add(Item::bool(class == FuncClass::ItemFuncTrue)));
            }
            _ => {}
        }
        let imp = match class {
            FuncClass::ItemFuncCurrentUser => Some(Box::new(ItemFuncUser {
                current: true,
                context: self.lex.current_context().map(|c| c.0),
                definer: None,
            }) as Box<dyn FuncImpl>),
            _ => new_func(class),
        };
        let Some(imp) = imp else {
            return Err(self.not_supported(class.cpp_name()));
        };
        let mut args = self.itemize_args(pc, args, imp.func_name())?;
        if class == FuncClass::ItemFuncWeek && args.len() == 1 {
            let format = self.thd.variables.default_week_format as i64;
            args.push(self.items.add(Item::int(format, false, 1)));
        }
        if class == FuncClass::ItemFuncXor {
            for id in &mut args {
                *id = self.items.make_condition(*id);
            }
        }
        self.lex.note_function(pc.select, imp.func_name());
        Ok(self.items.add(Item::func(imp, args)))
    }

    /// `Item_sum::do_itemize`: the arguments of an aggregate, or with a window of a window function.
    fn itemize_sum_args(
        &mut self,
        pc: &mut ParseContext,
        args: impl IntoIterator<Item = Expr>,
        window: Option<Box<parser::PtWindow>>,
    ) -> Result<(Vec<ItemId>, Option<u32>), Reported> {
        let select = pc.select;
        self.lex[select].n_sum_items += 1;
        let Some(window) = window else {
            self.lex[select].with_sum_func = true;
            self.lex[select].in_sum_expr += 1;
            let args = self.itemize_all(pc, args)?;
            self.lex[select].in_sum_expr -= 1;
            return Ok((args, None));
        };
        self.lex[select].in_window_expr += 1;
        let window = self.contextualize_window(pc, *window)?;
        if !self.lex.windows[window as usize].is_reference {
            self.lex[select].windows.push(window);
            let position = self.lex[select].windows.len() as u32;
            self.lex.windows[window as usize].definition_position = Some(position);
        }
        let args = self.itemize_all(pc, args)?;
        self.lex[select].in_window_expr -= 1;
        Ok((args, Some(window)))
    }

    /// `Item_field(...)`, or in HAVING `Item_ref(...)`, by its name.
    fn new_name(
        &mut self,
        pc: &ParseContext,
        [db, table]: [Option<&LexString>; 2],
        field: &LexString,
        is_ref: bool,
    ) -> ItemId {
        let ident = ItemIdent {
            db_name: db.map(|n| n.as_bytes().into()),
            table_name: table.map(|n| n.as_bytes().into()),
            field_name: field.as_bytes().into(),
            context: self.current_context().0,
            ..Default::default()
        };
        if is_ref {
            let mut base = ItemBase::default();
            base.item_name.set(field);
            return self.items.add(Item {
                base,
                kind: ItemKind::Ref(ItemRef {
                    target: None,
                    kind: RefKind::Direct,
                    ident,
                    in_sum_func: None,
                }),
            });
        }
        let block = &mut self.lex[pc.select];
        if !matches!(block.parsing_place, ParsingContext::Having | ParsingContext::Qualify) {
            block.select_n_where_fields += 1;
        }
        self.items.add(Item::field(ident))
    }

    fn is_having_name(&self, pc: &ParseContext) -> bool {
        let block = &self.lex[pc.select];
        block.parsing_place == ParsingContext::Having && block.in_sum_expr == 0
    }

    fn current_context(&self) -> ContextId {
        self.lex.current_context().expect("a query is being taken apart")
    }

    /// A column without an alias is called as it is written.
    fn name_after_text(&mut self, id: ItemId, at: parser::SymbolLocation) {
        let cs = self.client_charset();
        let text = &self.lex.text[at.range()];
        self.items[id].base.item_name.copy(self.thd, text, cs, true);
    }

    fn client_charset(&self) -> &'static CharsetInfo {
        let cs = self.thd.variables.character_set_client;
        cs.get().expect("a session has a character set")
    }

    fn collation_connection(&self) -> &'static CharsetInfo {
        let cs = self.thd.variables.collation_connection;
        cs.get().expect("a session has a collation")
    }

    fn variables_allowed(&mut self) -> Result<(), Reported> {
        if self.lex.parsing_options.allows_variable {
            return Ok(());
        }
        Err(self.thd.my_error(ER_VIEW_SELECT_VARIABLE, &[]))
    }

    /// `sp_check_name`
    fn sp_check_name(&mut self, name: &LexString) -> Result<(), Reported> {
        const NAME_CHAR_LEN: usize = 64;
        let error = if name.is_empty() || name.last() == Some(&b' ') {
            ER_SP_WRONG_NAME
        } else if system_charset_info.numchars(name) > NAME_CHAR_LEN {
            ER_TOO_LONG_IDENT
        } else {
            return Ok(());
        };
        Err(self.thd.my_error(error, &[name.as_bytes().into()]))
    }

    /// Bytes that are no text of their character set; said once, when the statement is prepared.
    fn check_literal(&mut self, value: &mut SqlString, is_error: bool) -> Result<(), Reported> {
        if !self.thd.is_resolved_again {
            let cx = &mut self.items_context();
            cx.eval().check_well_formed_result(value, is_error, false)?;
        }
        Ok(())
    }

    /// `PTI_text_literal_text_string` and the other string literals.
    fn text_literal(&mut self, node: PtiTextLiteral) -> Result<Item, Reported> {
        let connection = self.collation_connection();
        let (value, charset, is_ascii) = match node.class {
            TextLiteralClass::TextString => {
                let client = self.client_charset();
                let is_ascii = node.is_7bit && client.is_ascii_based();
                let value = if strings::my_charset_same(client, connection) || is_ascii && connection.is_ascii_based() {
                    node.literal.to_vec()
                } else {
                    let mut value = SqlString::default();
                    let lost = value.copy_converted(&node.literal, client, connection);
                    if lost != 0 && !self.thd.is_resolved_again {
                        item::warn_conversion(self.thd, &node.literal, client, connection);
                    }
                    value.into_vec()
                };
                (value, connection, is_ascii)
            }
            TextLiteralClass::NcharString => (node.literal.to_vec(), system_charset_info, node.is_7bit),
            TextLiteralClass::UnderscoreCharset(cs) => (node.literal.to_vec(), cs, node.is_7bit),
        };
        if !(node.is_7bit && charset.is_ascii_based()) {
            self.check_literal(&mut SqlString::from_bytes(&value, charset), false)?;
        }
        // The name is that of the first of several strings.
        let name = (!node.tail.is_empty()).then(|| {
            Item::string(value.clone(), charset, Derivation::Coercible)
                .base
                .item_name
        });
        let mut value = value;
        let mut repertoire = if is_ascii {
            strings::MY_REPERTOIRE_ASCII
        } else {
            strings::MY_REPERTOIRE_UNICODE30
        } as u8;
        for next in &node.tail {
            value.extend_from_slice(&next.literal);
            if is_ascii {
                repertoire |= strings::my_string_repertoire(connection, &next.literal) as u8;
            }
        }
        let mut item = Item::string(value, charset, Derivation::Coercible);
        if let Some(name) = name {
            item.base.item_name = name;
        }
        item.base.collation.repertoire = repertoire;
        if matches!(node.class, TextLiteralClass::UnderscoreCharset(_)) {
            set_cs_specified(&mut item);
        }
        Ok(item)
    }

    /// `PTI_odbc_date`: `{d '2000-01-01'}`. What is no such text stays what it is.
    fn odbc_date(&mut self, ident: &LexString, id: ItemId) -> Result<ItemId, Reported> {
        const MAX_DATE_STRING_REP_LENGTH: usize = 30;
        let data_type = match ident.as_bytes() {
            b"d" => FieldType::Date,
            b"t" => FieldType::Time,
            b"ts" => FieldType::Datetime,
            _ => return Ok(id),
        };
        let item = &self.items[id];
        if let ItemKind::Literal(Literal {
            value: CachedValue::String(text),
            ..
        }) = &item.kind
            && item.base.collation.repertoire as u32 == strings::MY_REPERTOIRE_ASCII
            && text.len() < MAX_DATE_STRING_REP_LENGTH * 4
        {
            let text = SqlString::from_bytes(text.as_bytes(), system_charset_info);
            let literal = create_temporal_literal(self.thd, &text, data_type)?;
            return Ok(self.items.add(literal));
        }
        Ok(id)
    }

    /// `Item_subselect::Item_subselect`, `bind`
    pub(crate) fn new_subselect(&mut self, query: QueryExpressionId, kind: SubselectKind) -> ItemId {
        let b = &self.lex[self.lex[query].query_blocks[0]];
        let is_asterisk = |f: &ItemId| matches!(self.items[*f].kind, ItemKind::Asterisk { .. });
        let is_one_value = self.lex.is_simple(query)
            && !b.has_tables()
            && b.where_cond.is_none()
            && matches!(&b.fields[..], [one] if !is_asterisk(one));
        let mut base = ItemBase {
            nullable: kind != SubselectKind::Exists,
            ..Default::default()
        };
        if kind != SubselectKind::SingleRow {
            base.set_data_type_bool();
        }
        let id = self.items.add(Item {
            base,
            kind: ItemKind::Subselect(ItemSubselect {
                is_one_value,
                ..ItemSubselect::new(query, kind)
            }),
        });
        self.lex[query].item = Some(id);
        id
    }

    /// `Item_in_subselect::test_limit`
    fn test_limit(&mut self, query: QueryExpressionId) -> Result<(), Reported> {
        let mut blocks = Vec::new();
        let term = self.lex[query].query_term.expect("the query expression is complete");
        self.lex
            .query_terms(term, &mut |t| blocks.push(self.lex[t].query_block));
        if blocks.into_iter().any(|b| self.lex[b].has_limit()) {
            return Err(self.not_supported("LIMIT & IN/ALL/ANY/SOME subquery"));
        }
        Ok(())
    }

    /// `reparse_common_table_expr`: the query of another reference, and the text it stands in.
    pub(crate) fn reparse_common_table_expr(
        &mut self,
        text: &[u8],
        first_param: Option<u32>,
        program: Option<&parser::SpNames>,
    ) -> Result<(PtSubquery, SourceText), Reported> {
        let (count, bytes) = &mut self.lex.cte_reparses;
        // `add_common_table_expr_reparse_cost`
        if *count >= 1024 || *bytes + text.len() > 64 << 20 {
            return Err(self.thd.my_error(ER_CTE_EXPANSION_LIMIT_EXCEEDED, &[]));
        }
        (*count, *bytes) = (*count + 1, *bytes + text.len());
        let options = parser::ParserOptions {
            selector: GrammarSelector::CommonTableExpr,
            prepare: first_param.is_some(),
            program,
            ..crate::parser_options(self.thd)?
        };
        let parsed = crate::parse_sql::parse_again(self.thd, text, &options)?;
        let source = SourceText {
            text: text.into(),
            param_positions: parsed.param_list,
            first_param: first_param.unwrap_or(0),
        };
        match parsed.statement {
            Statement::Partial(PartialTree::CommonTableExpr(node)) => Ok((node, source)),
            _ => unreachable!("the selector asks for a subquery"),
        }
    }
}

fn set_cs_specified(item: &mut Item) {
    if let ItemKind::Literal(literal) = &mut item.kind {
        literal.cs_specified = true;
    }
}

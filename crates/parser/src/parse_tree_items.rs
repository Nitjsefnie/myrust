// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_items.h and the items that sql/sql_yacc.yy makes itself.

//! Expressions. MySQL's grammar calls the constructor of an `Item_*` or `PTI_*` class; here the class is the variant of
//! `PtExprKind` (or `FuncClass`) and its fields are the constructor's arguments, in their order, so that `itemize()` is a
//! `match` with one constructor call in each arm. `pos` is `Item::m_pos`, the first argument of every constructor.

use crate::lex_string::LexString;
use crate::parse_location::{Pos, SymbolLocation};
use crate::parse_tree_node_base::Node;
use crate::parse_tree_nodes::{PtOrderList, PtSubquery};
use crate::parse_tree_window::PtWindow;
use mysys::TimestampType;
use mysys::my_time::IntervalType;
use smallvec::SmallVec;
use strings::CharsetInfo;

/// `Item *`
pub type Expr = Node<PtExpr>;
/// `PT_item_list *`, and the arguments of a function.
pub type Args = SmallVec<Expr, 2>;

#[derive(Clone, Debug)]
pub struct PtExpr {
    pub pos: Pos,
    pub kind: PtExprKind,
}

macro_rules! func_classes {
    ($($(#[$doc:meta])* $name:ident $cpp:literal)*) => {
        /// A class whose constructor takes expressions and nothing else.
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum FuncClass { $($(#[$doc])* $name,)* }

        impl FuncClass {
            /// The name of the class in MySQL.
            pub fn cpp_name(self) -> &'static str {
                match self { $(FuncClass::$name => $cpp,)* }
            }
        }
    };
}
func_classes! {
    /// `AND`, two arguments or more: `flatten_associative_operator` has made one of nested ones.
    ItemCondAnd "Item_cond_and"
    /// `OR`, as `ItemCondAnd`.
    ItemCondOr "Item_cond_or"
    ItemFuncXor "Item_func_xor"
    ItemFuncNot "Item_func_not"
    ItemFuncIsnull "Item_func_isnull"
    ItemFuncIsnotnull "Item_func_isnotnull"
    ItemFuncEq "Item_func_eq"
    ItemFuncMemberOf "Item_func_member_of"
    ItemFuncSoundex "Item_func_soundex"
    /// Two arguments, or three with `ESCAPE`.
    ItemFuncLike "Item_func_like"
    ItemFuncRegexpLike "Item_func_regexp_like"
    ItemFuncBitOr "Item_func_bit_or"
    ItemFuncBitAnd "Item_func_bit_and"
    ItemFuncBitXor "Item_func_bit_xor"
    ItemFuncBitNeg "Item_func_bit_neg"
    ItemFuncShiftLeft "Item_func_shift_left"
    ItemFuncShiftRight "Item_func_shift_right"
    ItemFuncPlus "Item_func_plus"
    ItemFuncMinus "Item_func_minus"
    ItemFuncMul "Item_func_mul"
    ItemFuncDiv "Item_func_div"
    ItemFuncMod "Item_func_mod"
    ItemFuncDivInt "Item_func_div_int"
    ItemFuncNeg "Item_func_neg"
    ItemFuncConcat "Item_func_concat"
    /// `(a, b, ...)`, two arguments or more.
    ItemRow "Item_row"
    ItemFuncFalse "Item_func_false"
    ItemFuncTrue "Item_func_true"
    ItemFuncCurrentUser "Item_func_current_user"
    ItemFuncUser "Item_func_user"
    ItemFuncDayofmonth "Item_func_dayofmonth"
    ItemFuncHour "Item_func_hour"
    ItemFuncMinute "Item_func_minute"
    ItemFuncSecond "Item_func_second"
    ItemFuncMicrosecond "Item_func_microsecond"
    ItemFuncMonth "Item_func_month"
    ItemFuncQuarter "Item_func_quarter"
    ItemFuncYear "Item_func_year"
    /// With one argument the second one is `nullptr`.
    ItemFuncWeek "Item_func_week"
    ItemFuncInsert "Item_func_insert"
    /// `INTERVAL(a, b, ...)`, two arguments or more.
    ItemFuncInterval "Item_func_interval"
    ItemFuncLeft "Item_func_left"
    ItemFuncRight "Item_func_right"
    ItemFuncCurdateLocal "Item_func_curdate_local"
    ItemFuncCurdateUtc "Item_func_curdate_utc"
    /// One argument or two.
    ItemFuncLog "Item_func_log"
    /// The arguments are those of the constructor: the string, then what is looked for.
    ItemFuncLocate "Item_func_locate"
    /// Two arguments or three.
    ItemFuncSubstr "Item_func_substr"
    ItemFuncAscii "Item_func_ascii"
    ItemFuncCharset "Item_func_charset"
    ItemFuncCoalesce "Item_func_coalesce"
    ItemFuncCollation "Item_func_collation"
    ItemFuncDatabase "Item_func_database"
    ItemFuncIf "Item_func_if"
    /// Two arguments or three.
    ItemFuncFormat "Item_func_format"
    ItemFuncRepeat "Item_func_repeat"
    ItemFuncReplace "Item_func_replace"
    ItemFuncReverse "Item_func_reverse"
    ItemFuncRowCount "Item_func_row_count"
    ItemFuncPoint "Item_func_point"
    ItemFuncGrouping "Item_func_grouping"
    ItemFuncJsonExtract "Item_func_json_extract"
    ItemFuncJsonUnquote "Item_func_json_unquote"
    ItemTypecastSigned "Item_typecast_signed"
    ItemTypecastUnsigned "Item_typecast_unsigned"
    ItemTypecastDate "Item_typecast_date"
    /// `TIME(a)`: the constructor without a precision.
    ItemTypecastTime "Item_typecast_time"
    /// `TIMESTAMP(a)`: the constructor without a precision.
    ItemTypecastDatetime "Item_typecast_datetime"
    ItemTypecastYear "Item_typecast_year"
    ItemTypecastJson "Item_typecast_json"
    ItemTypecastPoint "Item_typecast_point"
    ItemTypecastLinestring "Item_typecast_linestring"
    ItemTypecastPolygon "Item_typecast_polygon"
    ItemTypecastMultipoint "Item_typecast_multipoint"
    ItemTypecastMultilinestring "Item_typecast_multilinestring"
    ItemTypecastMultipolygon "Item_typecast_multipolygon"
    ItemTypecastGeometrycollection "Item_typecast_geometrycollection"
}

/// Classes that take a number of decimals of a second.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FuncDecClass {
    /// `Item_func_now_local(dec)`, in `DEFAULT NOW()` and `ON UPDATE NOW()`.
    ItemFuncNowLocal,
    /// `PTI_function_call_nonkeyword_now(dec)`, an `Item_func_now_local` in an expression.
    PtiFunctionCallNonkeywordNow,
    /// `PTI_function_call_nonkeyword_sysdate(dec)`: `Item_func_sysdate_local`, or `now` with `sysdate_is_now`.
    PtiFunctionCallNonkeywordSysdate,
    ItemFuncCurtimeLocal,
    ItemFuncCurtimeUtc,
    ItemFuncNowUtc,
    /// `Item_typecast_time(a, dec)`, of `CAST`.
    ItemTypecastTime,
    /// `Item_typecast_datetime(a, dec)`, of `CAST`.
    ItemTypecastDatetime,
}

/// `Item::Bool_test`, as far as the grammar uses it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BoolTest {
    IsTrue,
    IsFalse,
    NotTrue,
    NotFalse,
    Negated,
}

/// `chooser_compare_func_creator`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompCreator {
    Eq,
    /// `<=>`
    Equal,
    Ge,
    Gt,
    Le,
    Lt,
    Ne,
}

/// `enum_var_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VarType {
    #[default]
    Default,
    Session,
    Global,
    Persist,
    PersistOnly,
}

/// `Item_func_trim::TRIM_MODE`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrimMode {
    BothDefault,
    Both,
    Leading,
    Trailing,
}

/// `Geometry::wkbType`, as far as the grammar uses it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum WkbType {
    Point = 1,
    Linestring = 2,
    Polygon = 3,
    Multipoint = 4,
    Multilinestring = 5,
    Multipolygon = 6,
    Geometrycollection = 7,
}

/// Flags of `Item_func_match`, `FT_NL` being none.
pub const FT_BOOL: u8 = 1;
pub const FT_EXPAND: u8 = 4;

/// The class of an aggregate, with what else than expressions its constructor takes. All take the window last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SumClass {
    /// `Item_sum_avg(arg, distinct, window)`
    Avg,
    And,
    Or,
    Xor,
    /// `Item_sum_count(arg, window)`, or with `distinct` `Item_sum_count(list, window)`.
    Count,
    /// `PTI_count_sym(window)`: `COUNT(*)`, no argument.
    CountSym,
    Min,
    Max,
    /// `Item_sum_std(arg, 0, window)`
    Std,
    /// `Item_sum_std(arg, 1, window)`
    StdSamp,
    Variance,
    VarianceSamp,
    Sum,
    Collect,
    /// `Item_sum_json_array(arg, null clause, window, ...)`
    JsonArray(JsonConstructorNullClause),
    /// Two arguments.
    JsonObject,
}

/// `Json_constructor_null_clause`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JsonConstructorNullClause {
    NullOnNull,
    AbsentOnNull,
}

/// `enum_null_treatment`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NullTreatment {
    None,
    RespectNulls,
    IgnoreNulls,
}

/// The class of a function that has a window only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowFuncClass {
    RowNumber,
    /// `Item_rank(dense, window)`
    Rank {
        dense: bool,
    },
    CumeDist,
    PercentRank,
    /// One argument.
    Ntile,
    /// `Item_lead_lag(lead, list, null treatment, window)`, one to three arguments.
    LeadLag {
        is_lead: bool,
    },
    /// `Item_first_last_value(first, arg, null treatment, window)`
    FirstLastValue {
        is_first: bool,
    },
    /// `Item_nth_value(list, from_last, null treatment, window)`, two arguments.
    NthValue {
        from_last: bool,
    },
}

/// `Cast_target`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum CastTarget {
    SignedInt,
    UnsignedInt,
    Date,
    Time,
    Datetime,
    Year,
    Char,
    Decimal,
    Json,
    Float,
    Double,
    Point,
    Linestring,
    Polygon,
    Multipoint,
    Multilinestring,
    Multipolygon,
    Geometrycollection,
}

/// `Cast_type`
#[derive(Clone, Debug)]
pub struct CastType {
    pub target: CastTarget,
    pub charset: Option<&'static CharsetInfo>,
    pub length: Option<LexString>,
    pub dec: Option<LexString>,
}

impl CastType {
    pub(crate) fn new(target: CastTarget) -> CastType {
        CastType {
            target,
            charset: None,
            length: None,
            dec: None,
        }
    }

    pub(crate) fn char(charset: Option<&'static CharsetInfo>, length: Option<LexString>) -> Box<CastType> {
        Box::new(CastType {
            target: CastTarget::Char,
            charset,
            length,
            dec: None,
        })
    }
}

/// `Json_on_response`: what `JSON_VALUE` and `JSON_TABLE` give when there is nothing, or no good value.
#[derive(Clone, Debug, Default)]
pub enum JsonOnResponse {
    Error,
    NullValue,
    Default(Expr),
    #[default]
    Implicit,
}

/// How the text of a string literal is to be read.
#[derive(Clone, Copy, Debug)]
pub enum TextLiteralClass {
    /// `PTI_text_literal_text_string`: in `character_set_client`.
    TextString,
    /// `PTI_text_literal_nchar_string`: the bytes are taken as `utf8mb3`.
    NcharString,
    /// `PTI_text_literal_underscore_charset`: the bytes are of this character set.
    UnderscoreCharset(&'static CharsetInfo),
}

/// `PTI_text_literal`. `'a' 'b'` is `PTI_text_literal_concat`: a head and a `tail`.
#[derive(Clone, Debug)]
pub struct PtiTextLiteral {
    pub class: TextLiteralClass,
    pub is_7bit: bool,
    pub literal: LexString,
    /// The strings behind the first one, each already converted to `collation_connection`.
    pub tail: Vec<TextLiteralTail>,
}

#[derive(Clone, Debug)]
pub struct TextLiteralTail {
    pub is_7bit: bool,
    pub literal: LexString,
}

impl PtiTextLiteral {
    /// `text_string_is_7bit()` is the same as looking at the text, whose escapes make no other bytes.
    pub(crate) fn new(class: TextLiteralClass, literal: LexString) -> PtiTextLiteral {
        PtiTextLiteral {
            class,
            is_7bit: literal.is_ascii(),
            literal,
            tail: Vec::new(),
        }
    }
}

// `jdv::Duality_view_tags`: what a JSON duality view may do with a table.
pub const DVT_INSERT: u32 = 1;
pub const DVT_UPDATE: u32 = 2;
pub const DVT_DELETE: u32 = 4;
pub const DVT_NOINSERT: u32 = 8;
pub const DVT_NOUPDATE: u32 = 16;
pub const DVT_NODELETE: u32 = 32;

/// `PT_jdv_name_value`
#[derive(Clone, Debug)]
pub struct PtJdvNameValue {
    pub pos: Pos,
    pub name: LexString,
    pub value: Expr,
    pub column_tags: u32,
}

/// `Item_func_json_value`; the constructor makes `Item_null` of a response without a default.
#[derive(Clone, Debug)]
pub struct ItemFuncJsonValue {
    pub arg: Expr,
    pub path: Expr,
    pub cast_type: CastType,
    pub length: i64,
    pub precision: u32,
    pub on_empty: JsonOnResponse,
    pub on_error: JsonOnResponse,
}

/// `Item_func_group_concat`
#[derive(Clone, Debug)]
pub struct ItemFuncGroupConcat {
    pub distinct: bool,
    pub select_list: Args,
    pub opt_order_list: Option<PtOrderList>,
    pub separator: PtString,
    pub window: Option<Box<PtWindow>>,
}

/// `String *` of `text_string`: bytes with their character set.
#[derive(Clone, Debug)]
pub struct PtString {
    pub str: LexString,
    pub charset: &'static CharsetInfo,
}

impl PtString {
    pub(crate) fn boxed(str: LexString, charset: &'static CharsetInfo) -> Box<PtString> {
        Box::new(PtString { str, charset })
    }
}

#[derive(Clone, Debug)]
pub enum PtExprKind {
    // Names.
    /// `Item_splocal`: a variable of the stored program around it, by its offset. The parser knows which names are one.
    SpLocal {
        name: LexString,
        offset: u32,
    },
    /// `Item_trigger_field`: `NEW.x`, `OLD.x`
    TriggerField {
        new_row: bool,
        name: LexString,
    },
    /// `PTI_simple_ident_ident`: a column.
    SimpleIdentIdent {
        ident: LexString,
    },
    /// `PTI_simple_ident_nospvar_ident`: a column.
    SimpleIdentNospvarIdent {
        ident: LexString,
    },
    /// `PTI_simple_ident_q_2d` without `db`, `PTI_simple_ident_q_3d` with it.
    SimpleIdentQ {
        db: Option<LexString>,
        table: LexString,
        field: LexString,
    },
    /// `Item_asterisk(schema, table)`
    Asterisk {
        opt_schema_name: Option<LexString>,
        opt_table_name: Option<LexString>,
    },

    // Literals. A number keeps its text: its length counts for the column's width, and it is the column's name.
    /// `Item_null()`
    Null,
    /// `Item_int(text)`, below 2^63.
    Int {
        num: LexString,
    },
    /// `Item_uint(text)`
    Uint {
        num: LexString,
    },
    /// `Item_decimal(text)`
    Decimal {
        num: LexString,
    },
    /// `Item_float(text)`
    Float {
        num: LexString,
    },
    /// `literal->neg()` after `max_length++`, where only a signed literal can stand.
    NegLiteral {
        literal: Expr,
    },
    /// `Item_hex_string(digits)`
    HexString {
        digits: LexString,
    },
    /// `Item_bin_string(digits)`
    BinString {
        digits: LexString,
    },
    /// `PTI_literal_underscore_charset_hex_num(cs, bytes)`; the bytes of the digits.
    LiteralUnderscoreCharsetHexNum {
        charset: &'static CharsetInfo,
        literal: LexString,
    },
    /// `PTI_literal_underscore_charset_bin_num(cs, bytes)`; the bytes of the digits.
    LiteralUnderscoreCharsetBinNum {
        charset: &'static CharsetInfo,
        literal: LexString,
    },
    TextLiteral(Box<PtiTextLiteral>),
    /// `Item_string(text, collation_connection)`
    String {
        str: LexString,
    },
    /// `Item_string(text, system_charset_info)`: a word that is the value of a variable, `SET x = ON`.
    SystemString {
        str: LexString,
    },
    /// `PTI_temporal_literal(text, type, character_set_client)`
    TemporalLiteral {
        literal: LexString,
        field_type: TimestampType,
    },
    /// `Item_param(pos_in_query)`: the parameter with this number, from 0, in `Parsed::param_list`.
    Param {
        index: u32,
    },

    // Variables.
    /// `PTI_user_variable(name)`: `@a`
    UserVariable {
        name: LexString,
    },
    /// `Item_user_var_as_out_param(name)`: `@a` in the list of `LOAD DATA`.
    UserVarAsOutParam {
        name: LexString,
    },
    /// `PTI_variable_aux_set_var(name, value)`: `@a := value`
    VariableAuxSetVar {
        name: LexString,
        expr: Expr,
    },
    /// `PTI_get_system_variable(scope, name_pos, opt_prefix, name)`: `@@global.prefix.name`
    GetSystemVariable {
        scope: VarType,
        name_pos: Pos,
        opt_prefix: Option<LexString>,
        name: LexString,
    },
    /// `PTI_limit_option_param_marker(param)`
    LimitOptionParamMarker {
        param_marker: Expr,
    },

    // Conditions.
    /// `PTI_truth_transform(expr, truth_test)`
    TruthTransform {
        expr: Expr,
        truth_test: BoolTest,
    },
    /// `PTI_comp_op(left, boolfunc2creator, right)`
    CompOp {
        left: Expr,
        boolfunc2creator: CompCreator,
        right: Expr,
    },
    /// `PTI_comp_op_all(left, comp_op, is_all, subselect)`
    CompOpAll {
        left: Expr,
        comp_op: CompCreator,
        is_all: bool,
        subselect: Box<PtSubquery>,
    },
    /// `Item_in_subselect(left, subquery)`
    InSubselect {
        left: Expr,
        subquery: Box<PtSubquery>,
    },
    /// `PTI_handle_sql2003_note184_exception(left, is_negation, right)`: `a IN (b)`
    HandleSql2003Note184Exception {
        left: Expr,
        is_negation: bool,
        right: Expr,
    },
    /// `Item_func_in(list, is_negation)`: the first of the list is what is looked for.
    FuncIn {
        list: Args,
        is_negation: bool,
    },
    /// `Item_func_between(a, b, c, is_negation)`
    FuncBetween {
        args: Args,
        is_negation: bool,
    },
    /// `Item_func_case(when_list, first_expr, else_expr)`: `when_list` has conditions and values by turns.
    FuncCase {
        when_list: Args,
        first_expr: Option<Expr>,
        else_expr: Option<Expr>,
    },
    /// `Item_func_match(columns, against, flags)`
    FuncMatch {
        a: Args,
        against: Expr,
        flags: u8,
    },

    // Subqueries.
    /// `PTI_singlerow_subselect(subselect)`
    SinglerowSubselect {
        subselect: Box<PtSubquery>,
    },
    /// `PTI_exists_subselect(subselect)`
    ExistsSubselect {
        subselect: Box<PtSubquery>,
    },

    // Functions.
    Func {
        class: FuncClass,
        args: Args,
    },
    FuncDec {
        class: FuncDecClass,
        args: Args,
        dec: u8,
    },
    /// `Item_func_add_interval(a, b, int_type, subtract)`
    FuncAddInterval {
        a: Expr,
        b: Expr,
        int_type: IntervalType,
        subtract: bool,
    },
    /// `Item_func_add_time(a, b, 1, 0)`: `TIMESTAMP(a, b)`
    FuncAddTime {
        args: Args,
    },
    /// `Item_func_timestamp_diff(a, b, int_type)`
    FuncTimestampDiff {
        a: Expr,
        b: Expr,
        int_type: IntervalType,
    },
    /// `Item_extract(int_type, expr)`
    Extract {
        int_type: IntervalType,
        expr: Expr,
    },
    /// `Item_func_get_format(type, expr)`
    FuncGetFormat {
        date_type: TimestampType,
        expr: Expr,
    },
    /// `Item_func_at_time_zone(datetime, specifier, is_interval)`
    FuncAtTimeZone {
        datetime: Expr,
        specifier: LexString,
        is_interval: bool,
    },
    /// `Item_func_round(a, b, true)`: `TRUNCATE(a, b)`
    FuncRoundTruncate {
        args: Args,
    },
    /// `Item_func_trim(string, remove, mode)`, or without `remove`.
    FuncTrim {
        args: Args,
        mode: TrimMode,
    },
    /// `Item_func_char(list, charset)`, or without a character set.
    FuncChar {
        list: Args,
        charset: Option<&'static CharsetInfo>,
    },
    /// `Item_func_conv_charset(expr, charset)`
    FuncConvCharset {
        expr: Expr,
        charset: &'static CharsetInfo,
    },
    /// `Item_func_set_collation(expr, collation)`: a name that may be none of a collation.
    FuncSetCollation {
        expr: Expr,
        collation: LexString,
    },
    /// `Item_func_weight_string(expr, result_length, num_codepoints, flags, as_binary)`
    FuncWeightString {
        expr: Expr,
        result_length: u32,
        num_codepoints: u32,
        flags: u32,
        as_binary: bool,
    },
    /// `Item_func_spatial_collection(list, coll_type, item_type)`
    FuncSpatialCollection {
        list: Args,
        coll_type: WkbType,
        item_type: WkbType,
    },
    /// `PTI_odbc_date(ident, expr)`: `{d '2000-01-01'}`
    OdbcDate {
        ident: LexString,
        expr: Expr,
    },
    /// `Item_default_value(expr)`: `DEFAULT(a)`, or `DEFAULT` alone.
    DefaultValue {
        expr: Option<Expr>,
    },
    /// `Item_insert_value(expr)`: `VALUES(a)`
    InsertValue {
        expr: Expr,
    },
    /// `Item_typecast_decimal(a, length, dec)`
    TypecastDecimal {
        a: Expr,
        length: u32,
        dec: u32,
    },
    /// `Item_typecast_char(a, length, charset)`; the length is -1 where none is given.
    TypecastChar {
        a: Expr,
        length: i64,
        charset: &'static CharsetInfo,
    },
    /// `Item_typecast_real(a, as_double)`
    TypecastReal {
        a: Expr,
        as_double: bool,
    },
    /// `Item_func_array_cast(a, cast_type, length, dec, charset)`
    FuncArrayCast {
        a: Expr,
        cast_type: CastTarget,
        length: i64,
        dec: u32,
        charset: Option<&'static CharsetInfo>,
    },
    FuncJsonValue(Box<ItemFuncJsonValue>),
    /// `Item_func_json_duality_object(table_tags, name_value_list)`
    FuncJsonDualityObject {
        table_tags: u32,
        name_value_list: Vec<PtJdvNameValue>,
    },
    /// `PTI_function_call_generic_ident_sys(ident, opt_udf_expr_list)`: a function known by its name only: a native one, a
    /// loadable one, or a stored one. The arguments are `UdfExpr`.
    FunctionCallGenericIdentSys {
        ident: LexString,
        opt_udf_expr_list: Args,
    },
    /// `PTI_function_call_generic_2d(db, func, opt_expr_list)`
    FunctionCallGeneric2d {
        db: LexString,
        func: LexString,
        opt_expr_list: Args,
    },
    /// `PTI_udf_expr(expr, select_alias, expr_loc)`
    UdfExpr {
        expr: Expr,
        select_alias: Option<LexString>,
        expr_loc: SymbolLocation,
    },

    // Aggregates and windows. MySQL wraps every argument of the grammar's `in_sum_expr` (all but those of
    // `COUNT(DISTINCT ...)`, `GROUP_CONCAT` and window functions) into a `PTI_in_sum_expr`, which counts
    // `Query_block::in_sum_expr` up while it is itemized; here the variant says so itself.
    /// `Item_sum_*(args, ..., window)`
    Sum {
        class: SumClass,
        distinct: bool,
        args: Args,
        window: Option<Box<PtWindow>>,
    },
    FuncGroupConcat(Box<ItemFuncGroupConcat>),
    WindowFunc {
        class: WindowFuncClass,
        args: Args,
        null_treatment: NullTreatment,
        window: Box<PtWindow>,
    },

    /// `PTI_expr_with_alias(expr, expr_loc, alias)`: an element of the select list. The text at `expr_loc`, offsets in the text
    /// without comments (`Parsed::cpp`), names a column without an alias.
    ExprWithAlias {
        expr: Expr,
        expr_loc: SymbolLocation,
        alias: Option<LexString>,
    },
}

impl PtExpr {
    /// `Item_int::narrow`
    pub fn as_int(&self) -> Option<&LexString> {
        match &self.kind {
            PtExprKind::Int { num } | PtExprKind::Uint { num } => Some(num),
            _ => None,
        }
    }

    /// The parts of this node: every expression right below it, in the order of the text, but not what subqueries,
    /// windows and orderings hold.
    pub fn for_each_child<'a>(&'a self, mut f: impl FnMut(&'a Expr)) {
        use PtExprKind::*;
        match &self.kind {
            SpLocal { .. }
            | TriggerField { .. }
            | SimpleIdentIdent { .. }
            | SimpleIdentNospvarIdent { .. }
            | SimpleIdentQ { .. }
            | Asterisk { .. }
            | Null
            | Int { .. }
            | Uint { .. }
            | Decimal { .. }
            | Float { .. }
            | HexString { .. }
            | BinString { .. }
            | LiteralUnderscoreCharsetHexNum { .. }
            | LiteralUnderscoreCharsetBinNum { .. }
            | TextLiteral(_)
            | String { .. }
            | SystemString { .. }
            | TemporalLiteral { .. }
            | Param { .. }
            | UserVariable { .. }
            | UserVarAsOutParam { .. }
            | GetSystemVariable { .. }
            | SinglerowSubselect { .. }
            | ExistsSubselect { .. } => {}
            NegLiteral { literal: expr }
            | VariableAuxSetVar { expr, .. }
            | LimitOptionParamMarker { param_marker: expr }
            | TruthTransform { expr, .. }
            | CompOpAll { left: expr, .. }
            | InSubselect { left: expr, .. }
            | Extract { expr, .. }
            | FuncGetFormat { expr, .. }
            | FuncAtTimeZone { datetime: expr, .. }
            | FuncConvCharset { expr, .. }
            | FuncSetCollation { expr, .. }
            | FuncWeightString { expr, .. }
            | OdbcDate { expr, .. }
            | InsertValue { expr }
            | TypecastDecimal { a: expr, .. }
            | TypecastChar { a: expr, .. }
            | TypecastReal { a: expr, .. }
            | FuncArrayCast { a: expr, .. }
            | UdfExpr { expr, .. }
            | ExprWithAlias { expr, .. } => f(expr),
            CompOp { left: a, right: b, .. }
            | HandleSql2003Note184Exception { left: a, right: b, .. }
            | FuncAddInterval { a, b, .. }
            | FuncTimestampDiff { a, b, .. } => {
                f(a);
                f(b);
            }
            FuncIn { list: args, .. }
            | FuncBetween { args, .. }
            | Func { args, .. }
            | FuncDec { args, .. }
            | FuncAddTime { args }
            | FuncRoundTruncate { args }
            | FuncTrim { args, .. }
            | FuncChar { list: args, .. }
            | FuncSpatialCollection { list: args, .. }
            | FunctionCallGenericIdentSys {
                opt_udf_expr_list: args,
                ..
            }
            | FunctionCallGeneric2d {
                opt_expr_list: args, ..
            }
            | Sum { args, .. }
            | WindowFunc { args, .. } => args.iter().for_each(f),
            FuncCase {
                when_list,
                first_expr,
                else_expr,
            } => first_expr.iter().chain(when_list).chain(else_expr).for_each(f),
            FuncMatch { a, against, .. } => a.iter().chain([against]).for_each(f),
            DefaultValue { expr } => expr.iter().for_each(f),
            FuncJsonValue(value) => {
                f(&value.arg);
                f(&value.path);
                for response in [&value.on_empty, &value.on_error] {
                    if let JsonOnResponse::Default(expr) = response {
                        f(expr);
                    }
                }
            }
            FuncJsonDualityObject { name_value_list, .. } => name_value_list.iter().for_each(|pair| f(&pair.value)),
            FuncGroupConcat(concat) => concat.select_list.iter().for_each(f),
        }
    }
}

// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: the functions that the actions of sql/sql_yacc.yy call, from there and from sql/parse_tree_helpers.cc,
// sql/sql_parse.cc, sql/item_create.cc, sql/sql_class.cc and sql/table.cc.

//! What the actions of the grammar do more than once.

use crate::error::{ErrorArg, Message, Reported};
use crate::json_syntax_check::{JsonError, check_json_syntax};
use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::Pos;
use crate::parse_tree_accounts::*;
use crate::parse_tree_column_attrs::*;
use crate::parse_tree_ddl::*;
use crate::parse_tree_dml::*;
use crate::parse_tree_hints::PtHintList;
use crate::parse_tree_items::*;
use crate::parse_tree_node_base::Node;
use crate::parse_tree_nodes::*;
use crate::parse_tree_partitions::*;
use crate::parse_tree_server::*;
use crate::parse_tree_set::*;
use crate::parse_tree_show::*;
use crate::parse_tree_window::PtWindow;
use crate::reported;
use crate::sql_lex;
use crate::sql_parse::Parser;
use crate::statement::*;
use errors::*;
use mysys::my_strtoll10::my_strtoll10;
use smallvec::SmallVec;
use strings::{CharsetInfo, MY_CS_COMPILED, my_charset_bin, my_charset_utf8mb3_general_ci};

type Result<T> = std::result::Result<T, Reported>;

/// `NAME_LEN`, `NAME_CHAR_LEN`
const NAME_LEN: usize = 64 * 3;
const NAME_CHAR_LEN: usize = 64;

pub(crate) fn expr(pos: Pos, kind: PtExprKind) -> Expr {
    Node::new(PtExpr { pos, kind })
}

pub(crate) fn func<const N: usize>(pos: Pos, class: FuncClass, args: [Expr; N]) -> Expr {
    let args = list_of(args);
    expr(pos, PtExprKind::Func { class, args })
}

pub(crate) fn func_list(pos: Pos, class: FuncClass, args: Args) -> Expr {
    expr(pos, PtExprKind::Func { class, args })
}

pub(crate) fn func_dec<const N: usize>(pos: Pos, class: FuncDecClass, args: [Expr; N], dec: u8) -> Expr {
    let args = list_of(args);
    expr(pos, PtExprKind::FuncDec { class, args, dec })
}

pub(crate) fn list_of<const N: usize>(args: [Expr; N]) -> Args {
    let mut list = SmallVec::new();
    list.extend(args);
    list
}

pub(crate) fn add_interval(pos: Pos, a: Expr, b: Expr, int_type: mysys::my_time::IntervalType, subtract: bool) -> Expr {
    expr(
        pos,
        PtExprKind::FuncAddInterval {
            a,
            b,
            int_type,
            subtract,
        },
    )
}

pub(crate) fn truth_transform(pos: Pos, e: Expr, truth_test: BoolTest) -> Expr {
    expr(pos, PtExprKind::TruthTransform { expr: e, truth_test })
}

pub(crate) fn trim<const N: usize>(pos: Pos, args: [Expr; N], mode: TrimMode) -> Expr {
    let args = list_of(args);
    expr(pos, PtExprKind::FuncTrim { args, mode })
}

pub(crate) fn sum<const N: usize>(
    pos: Pos,
    class: SumClass,
    distinct: bool,
    args: [Expr; N],
    window: Option<Box<PtWindow>>,
) -> Expr {
    let args = list_of(args);
    expr(
        pos,
        PtExprKind::Sum {
            class,
            distinct,
            args,
            window,
        },
    )
}

pub(crate) fn window_func<const N: usize>(
    pos: Pos,
    class: WindowFuncClass,
    args: [Expr; N],
    null_treatment: NullTreatment,
    window: Box<PtWindow>,
) -> Expr {
    let args = list_of(args);
    expr(
        pos,
        PtExprKind::WindowFunc {
            class,
            args,
            null_treatment,
            window,
        },
    )
}

/// `Item_lead_lag`
pub(crate) fn lead_lag(
    pos: Pos,
    is_lead: bool,
    args: Args,
    null_treatment: NullTreatment,
    window: Box<PtWindow>,
) -> Expr {
    let class = WindowFuncClass::LeadLag { is_lead };
    expr(
        pos,
        PtExprKind::WindowFunc {
            class,
            args,
            null_treatment,
            window,
        },
    )
}

/// The expressions before a list, and the list.
pub(crate) fn front<const N: usize>(first: [Expr; N], rest: Args) -> Args {
    let mut list = list_of(first);
    list.extend(rest);
    list
}

/// `Item_func_weight_string`; the numbers: `result_length`, `num_codepoints`, `flags`.
pub(crate) fn weight_string(pos: Pos, e: Expr, numbers: [u32; 3], as_binary: bool) -> Expr {
    let [result_length, num_codepoints, flags] = numbers;
    expr(
        pos,
        PtExprKind::FuncWeightString {
            expr: e,
            result_length,
            num_codepoints,
            flags,
            as_binary,
        },
    )
}

pub(crate) fn spatial_collection(pos: Pos, list: Args, coll_type: WkbType, item_type: WkbType) -> Expr {
    expr(
        pos,
        PtExprKind::FuncSpatialCollection {
            list,
            coll_type,
            item_type,
        },
    )
}

/// `Item_string(text, system_charset_info)`: a word that is the value of a variable.
pub(crate) fn system_string(pos: Pos, word: &str) -> Expr {
    expr(pos, PtExprKind::SystemString { str: word.into() })
}

/// The table annotations of `JSON_DUALITY_OBJECT`: none twice, none with its opposite.
pub(crate) fn add_table_tag(tags: u32, tag: u32) -> Result<u32> {
    let opposite = if tag < DVT_NOINSERT { tag << 3 } else { tag >> 3 };
    match tags & (tag | opposite) {
        0 => Ok(tags | tag),
        _ => Err(reported!(ER_JDV_INVALID_DEFINITION_WRONG_ANNOTATIONS)),
    }
}

/// `json_attribute`: JSON, or nothing.
pub(crate) fn check_json_attribute(text: &[u8]) -> Result<()> {
    if text.first().is_none_or(|&c| c == 0) {
        return Ok(());
    }
    check_json_syntax(text).map_err(|e| match e {
        JsonError::TooDeep => reported!(ER_JSON_DOCUMENT_TOO_DEEP),
        JsonError::Syntax(what, at) => {
            reported!(ER_INVALID_JSON_ATTRIBUTE, what, at as i64, c_str(&text[at..]))
        }
    })
}

/// `ucs2_general_ci`, `ucs2_bin`
pub(crate) fn ucs2(collation: &str) -> &'static CharsetInfo {
    strings::find_by_name(collation.as_bytes()).expect("a collation that is always there")
}

/// `Bipartite_name`: the prefix of a system variable, and its name.
pub(crate) type BipartiteName = (Option<LexString>, LexString);

/// `flatten_associative_operator`, for `AND` and `OR`.
pub(crate) fn flatten_associative_operator(pos: Pos, tag: FuncClass, mut left: Expr, mut right: Expr) -> Expr {
    let is = |e: &Expr| matches!(e.kind, PtExprKind::Func { class, .. } if class == tag);
    let (l, r) = (is(&left), is(&right));
    let mut both = match (l, r) {
        (false, false) => return func(pos, tag, [left, right]),
        (true, _) => {
            if let PtExprKind::Func { args, .. } = &mut left.kind {
                match &mut right.kind {
                    PtExprKind::Func { args: more, .. } if r => args.extend(std::mem::take(more)),
                    _ => args.push(right),
                }
            }
            left
        }
        (false, true) => {
            if let PtExprKind::Func { args, .. } = &mut right.kind {
                args.insert(0, left);
            }
            right
        }
    };
    both.pos = pos;
    both
}

/// `Item_hex_string::make_hex_str`
pub(crate) fn make_hex_str(digits: &[u8]) -> LexString {
    let value = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
    let odd = digits.len() % 2;
    let mut bytes: Vec<u8> = digits[..odd].iter().map(|&c| value(c)).collect();
    bytes.extend(digits[odd..].chunks(2).map(|pair| value(pair[0]) << 4 | value(pair[1])));
    bytes.into()
}

/// `Item_bin_string::make_bin_str`
pub(crate) fn make_bin_str(digits: &[u8]) -> LexString {
    let mut bytes: Vec<u8> = digits
        .rchunks(8)
        .map(|byte| byte.iter().fold(0, |n, &c| n << 1 | (c == b'1') as u8))
        .collect();
    bytes.reverse();
    bytes.into()
}

/// `(ulonglong) my_strtoll10(text)`
pub(crate) fn number(text: &[u8]) -> u64 {
    my_strtoll10(text).value as u64
}

/// `my_strtoll(text, nullptr, 16)`
pub(crate) fn hex_number(digits: &[u8]) -> u64 {
    let digits = std::str::from_utf8(digits).unwrap_or("");
    let n = u64::from_str_radix(digits, 16).unwrap_or(if digits.is_empty() { 0 } else { u64::MAX });
    n.min(i64::MAX as u64)
}

/// `strtoul(text, nullptr, 10)`; `None` is `ERANGE`.
pub(crate) fn strtoul(text: &[u8]) -> Option<u64> {
    let mut digits = text.iter().take_while(|c| c.is_ascii_digit());
    digits.try_fold(0u64, |n: u64, c| n.checked_mul(10)?.checked_add((c - b'0') as u64))
}

/// `get_bin_collation`
pub(crate) fn get_bin_collation(cs: &'static CharsetInfo) -> Result<&'static CharsetInfo> {
    strings::find_default_binary(cs.csname.as_bytes())
        .ok_or_else(|| reported!(ER_UNKNOWN_COLLATION, format!("{}_bin", cs.csname).as_str()))
}

/// `my_collation_get_by_name`, with the old names `utf8_...` for `utf8mb3_...`.
pub(crate) fn collation_by_name(name: &[u8]) -> Option<&'static CharsetInfo> {
    match name.get(..5) {
        Some(head) if head.eq_ignore_ascii_case(b"utf8_") => strings::find_by_name(&[b"utf8mb3_", &name[5..]].concat()),
        _ => strings::find_by_name(name),
    }
}

/// `check_reserved_words`: names that are the scope of a system variable.
pub(crate) fn check_reserved_words(name: &[u8]) -> bool {
    [&b"GLOBAL"[..], b"LOCAL", b"SESSION"]
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
}

/// `Ident_name_check`
enum IdentNameCheck {
    Ok,
    Wrong,
    TooLong,
}

/// `check_table_name`; the name is `utf8mb3`.
fn check_table_name(name: &[u8]) -> IdentNameCheck {
    if name.is_empty() || name.len() > NAME_LEN || name.last().is_some_and(|c| matches!(c, b' ' | b'\t'..=b'\r')) {
        return IdentNameCheck::Wrong;
    }
    match my_charset_utf8mb3_general_ci.numchars(name) > NAME_CHAR_LEN {
        true => IdentNameCheck::TooLong,
        false => IdentNameCheck::Ok,
    }
}

/// `ErrConvString` of a string in `utf8mb3`.
fn err_conv_string(s: &[u8]) -> Vec<u8> {
    let mut shown = Vec::new();
    let cs = my_charset_utf8mb3_general_ci;
    let room = cs.well_formed_len(&s[..s.len().min(511)], usize::MAX).0;
    strings::copy_and_convert(&mut shown, cs, &s[..room], cs);
    c_str(&shown).to_vec()
}

/// `check_string_char_length` without an error.
pub(crate) fn is_longer_than(s: &[u8], max_char_length: usize) -> bool {
    let (well_formed, wrong) = my_charset_utf8mb3_general_ci.well_formed_len(s, max_char_length);
    wrong || well_formed != s.len()
}

/// `check_string_char_length`; `what` is a message that names the string.
pub(crate) fn check_string_char_length(s: &[u8], what: u32, max_char_length: usize) -> Result<()> {
    match is_longer_than(s, max_char_length) {
        true => Err(wrong_string_length(s, what, max_char_length)),
        false => Ok(()),
    }
}

/// `check_string_byte_length`
pub(crate) fn check_string_byte_length(s: &[u8], what: u32, max_byte_length: usize) -> Result<()> {
    match s.len() > max_byte_length {
        true => Err(wrong_string_length(s, what, max_byte_length)),
        false => Ok(()),
    }
}

fn wrong_string_length(s: &[u8], what: u32, most: usize) -> Reported {
    let args = vec![
        (&err_conv_string(s)[..]).into(),
        ErrorArg::Text(what),
        (most as i64).into(),
    ];
    crate::error::my_error(ER_WRONG_STRING_LENGTH, args)
}

/// `check_column_name`: whether the name is a wrong one.
pub(crate) fn check_column_name(name: &[u8]) -> bool {
    let (well_formed, wrong) = my_charset_utf8mb3_general_ci.well_formed_len(name, usize::MAX);
    let name = c_str(name);
    wrong
        || well_formed < name.len()
        || name.last().is_none_or(|c| matches!(c, b' ' | b'\t'..=b'\r'))
        || my_charset_utf8mb3_general_ci.numchars(name) > NAME_CHAR_LEN
}

/// `old_or_new_charset_name`
pub(crate) fn old_or_new_charset_name(name: &[u8]) -> Result<&'static CharsetInfo> {
    // `old_conv`; its other names stand for character sets that are gone too.
    const OLD: [(&[u8], &[u8]); 7] = [
        (b"cp1251_koi8", b"cp1251"),
        (b"cp1250_latin2", b"cp1250"),
        (b"kam_latin2", b"keybcs2"),
        (b"mac_latin2", b"macroman"),
        (b"macce_latin2", b"macce"),
        (b"koi8_cp1251", b"koi8r"),
        (b"koi8_ukr_win1251ukr", b"koi8u"),
    ];
    let old = || {
        let (_, new) = OLD.iter().find(|(old, _)| old.eq_ignore_ascii_case(c_str(name)))?;
        sql_lex::get_charset_by_csname(new)
    };
    sql_lex::get_charset_by_csname(name)
        .or_else(old)
        .ok_or_else(|| reported!(ER_UNKNOWN_CHARACTER_SET, c_str(name)))
}

/// `size_number: IDENT_sys`: a number with one of the letters `k`, `m`, `g`.
pub(crate) fn size_number(text: &[u8]) -> Result<u64> {
    let wrong = || reported!(ER_WRONG_SIZE_NUMBER);
    let digits = text.iter().take_while(|c| c.is_ascii_digit()).count();
    let shift = match text[digits..] {
        [b'g' | b'G'] => 30,
        [b'm' | b'M'] => 20,
        [b'k' | b'K'] => 10,
        _ => return Err(wrong()),
    };
    let prefix = my_strtoll10(&text[..digits]).value;
    match prefix >> 31 {
        0 => Ok((prefix as u64) << shift),
        _ => Err(reported!(ER_SIZE_OVERFLOW_ERROR)),
    }
}

/// `LEX::set_channel_name`: names of channels are in lower case.
pub(crate) fn channel_name(name: Option<LexString>) -> Option<LexString> {
    name.map(|name| {
        let mut name = name.to_vec();
        my_charset_utf8mb3_general_ci.casedn(&mut name);
        name.into()
    })
}

/// `Table_ident::change_db`
pub(crate) fn change_db(mut table: Box<TableIdent>, db: Option<LexString>) -> Box<TableIdent> {
    if db.is_some() {
        table.db = db;
    }
    table
}

/// The values of `SET`, whose first one is `head`.
pub(crate) fn option_values(head: PtOptionValue, tail: Vec<PtOptionValue>) -> PtStartOptionValueList {
    let mut values = vec![head];
    values.extend(tail);
    PtStartOptionValueList::Values(values)
}

/// `PT_alter_user_default_role`
pub(crate) fn default_role(
    if_exists: bool,
    users: Vec<LexUser>,
    roles: Vec<LexUser>,
    role_type: RoleEnum,
) -> Box<Statement> {
    Box::new(Statement::AlterUserDefaultRole {
        if_exists,
        users,
        roles,
        role_type,
    })
}

/// `opt_explain_options`: `INTO` needs an explicit `FORMAT = JSON`.
pub(crate) fn explain_options(
    is_analyze: bool,
    explain_format_type: Option<ExplainFormatType>,
    explain_into_variable_name: Option<LexString>,
) -> Result<Box<ExplainOptions>> {
    let into = explain_into_variable_name.filter(|name| !name.is_empty());
    match explain_format_type {
        None if into.is_some() => return Err(reported!(ER_EXPLAIN_INTO_IMPLICIT_FORMAT_NOT_SUPPORTED)),
        Some(format) if into.is_some() && format != ExplainFormatType::Json => {
            return Err(reported!(ER_EXPLAIN_INTO_FORMAT_NOT_SUPPORTED, format.name()));
        }
        _ => {}
    }
    Ok(Box::new(ExplainOptions {
        is_analyze,
        explain_format_type,
        explain_into_variable_name: into,
    }))
}

/// `REPLACE`
pub(crate) fn replace(
    pos: Pos,
    opt_hints: Option<Box<PtHintList>>,
    lock_option: LockOption,
    table_ident: TableIdent,
    opt_use_partition: Option<Vec<LexString>>,
    (column_list, source): (Args, InsertSource),
) -> Box<PtInsert> {
    Box::new(PtInsert {
        pos,
        is_replace: true,
        opt_hints,
        lock_option,
        ignore: false,
        table_ident,
        opt_use_partition,
        column_list,
        source,
        opt_values_table_alias: None,
        opt_values_column_list: Vec::new(),
        opt_on_duplicate: None,
    })
}

/// Whether a node of the expression is as asked, in the order of the text. What subqueries hold is left out.
pub(crate) fn any_expr(e: &Expr, mut asked: impl FnMut(&PtExpr) -> bool) -> bool {
    // A long sum is too deep for calls.
    let mut open = vec![e];
    while let Some(e) = open.pop() {
        if asked(e) {
            return true;
        }
        let first = open.len();
        e.for_each_child(|child| open.push(child));
        open[first..].reverse();
    }
    false
}

/// The first definition of a list, whose errors are shown from the parenthesis on.
pub(crate) fn first_part_def_at(pos: Pos, mut list: Vec<PtPartDefinition>) -> Vec<PtPartDefinition> {
    list[0].errpos = pos;
    list
}

/// `PT_inline_index_definition`
pub(crate) fn inline_index(
    pos: Pos,
    keytype: KeyType,
    name: Option<LexString>,
    type_: Option<HaKeyAlg>,
    columns: Vec<PtKeyPartSpecification>,
    options: Vec<PtIndexOption>,
) -> Box<PtTableConstraintDef> {
    Box::new(PtTableConstraintDef::InlineIndex(PtInlineIndexDefinition {
        pos,
        keytype,
        name,
        type_,
        columns,
        options,
    }))
}

/// `PT_static_privilege`
pub(crate) fn static_privilege(errpos: Pos, grant: u32, columns: Vec<LexString>) -> Box<PtRoleOrPrivilege> {
    let kind = RoleOrPrivilege::StaticPrivilege { grant, columns };
    Box::new(PtRoleOrPrivilege { errpos, kind })
}

/// `ALTER USER` of one account, without the clauses for all.
pub(crate) fn alter_one_user(if_exists: bool, user: LexUser) -> Box<Statement> {
    Box::new(Statement::AlterUser(Box::new(UserStatement {
        if_exists,
        users: vec![user],
        ..Default::default()
    })))
}

/// What `do_contextualize` of the `PT_alter_tablespace_option_…` refuses: an option named twice
pub(crate) fn tablespace_options(options: Vec<TablespaceOption>) -> Result<Vec<TablespaceOption>> {
    use TablespaceOption::*;
    let (mut nodegroup, mut comment, mut engine, mut block_size) = (0, 0, 0, 0);
    for option in &options {
        let (times, name) = match option {
            Nodegroup(_) => (&mut nodegroup, "NODEGROUP"),
            Comment(_) => (&mut comment, "COMMENT"),
            Engine(_) => (&mut engine, "STORAGE ENGINE"),
            FileBlockSize(_) => (&mut block_size, "FILE_BLOCK_SIZE"),
            _ => continue,
        };
        if *times > 0 {
            return Err(reported!(ER_FILEGROUP_OPTION_ONLY_ONCE, name));
        }
        *times += u32::from(*option != FileBlockSize(0));
    }
    Ok(options)
}

/// `srs_attributes`: none twice.
pub(crate) fn srs_attribute(mine: &mut Option<LexString>, value: LexString, name: &str) -> Result<()> {
    match mine.replace(value) {
        Some(_) => Err(reported!(ER_SRS_MULTIPLE_ATTRIBUTE_DEFINITIONS, name)),
        None => Ok(()),
    }
}

/// What the options of one `RESET` add to `LEX`.
#[derive(Default)]
pub struct ResetOptions {
    pub type_: u32,
    pub replica_all: bool,
    pub channel_name: Option<LexString>,
    pub next_binlog_file_nr: Option<u64>,
}

impl ResetOptions {
    pub(crate) fn merge(&mut self, next: ResetOptions) {
        self.type_ |= next.type_;
        if next.type_ == REFRESH_REPLICA {
            self.replica_all = next.replica_all;
            self.channel_name = next.channel_name;
        }
        self.next_binlog_file_nr = next.next_binlog_file_nr.or(self.next_binlog_file_nr);
    }
}

/// The text of a message as MySQL's `%s` takes it: up to a NUL.
pub(crate) fn c_str(s: &[u8]) -> &[u8] {
    s.split(|&c| c == 0).next().unwrap()
}

impl Parser<'_> {
    /// `ORDER BY 1`: the number is a column, which the digest tells from a value.
    pub fn adjust_digest_by_numeric_column(&mut self, expr: &Expr) {
        if let Some(digest) = &mut self.lip.digest
            && let PtExprKind::Int { num } | PtExprKind::Uint { num } = &expr.kind
            && let Some(value) = std::str::from_utf8(num).ok().and_then(|num| num.parse().ok())
        {
            digest.adjust_by_numeric_column_token(value);
        }
    }

    /// `push_warning(thd, SL_WARNING, code, ER_THD(thd, text))`
    pub(crate) fn warn(&mut self, code: u32, text: u32) {
        self.lip.push_warning(Message {
            code,
            text,
            format: None,
            args: vec![],
        });
    }

    /// `THD::syntax_error_at(pos)`
    pub(crate) fn syntax_error_at(&self, pos: Pos) -> Reported {
        self.lip.parse_error_at(pos.raw.start, ErrorArg::Text(ER_SYNTAX_ERROR))
    }

    /// `THD::syntax_error()`: at the token read last.
    pub(crate) fn syntax_error(&self) -> Reported {
        self.syntax_error_with(ER_SYNTAX_ERROR)
    }

    /// `THD::syntax_error(code)`: the same with another text.
    pub(crate) fn syntax_error_with(&self, text: u32) -> Reported {
        self.lip.parse_error_at(self.lip.tok_start(), ErrorArg::Text(text))
    }

    /// `THD::syntax_error_at(pos, text)`
    pub(crate) fn syntax_error_text(&self, pos: Pos, text: &str) -> Reported {
        self.lip.parse_error_at(pos.raw.start, text.into())
    }

    /// An error of `make_cmd()`.
    pub(crate) fn defer_error(&mut self, error: Reported) {
        self.deferred.get_or_insert(error);
    }

    /// `ER_SP_BADSTATEMENT`: a statement that a stored program cannot have.
    pub(crate) fn not_in_stored_program(&self, what: &str) -> Result<()> {
        match self.in_stored_program() {
            true => Err(reported!(ER_SP_BADSTATEMENT, what)),
            false => Ok(()),
        }
    }

    /// `ER_WARN_LEGACY_SYNTAX_CONVERTED`
    pub(crate) fn legacy_syntax_converted(&mut self, old: &str, new: &str) {
        let message = Message::new(ER_WARN_LEGACY_SYNTAX_CONVERTED, vec![old.into(), new.into()]);
        self.lip.push_warning(message);
    }

    /// `xid`
    pub(crate) fn xid(&self, format_id: u64, gtrid: LexString, bqual: LexString) -> Result<Box<Xid>> {
        const MAXGTRIDSIZE: usize = 64;
        const MAXBQUALSIZE: usize = 64;
        match i64::try_from(format_id) {
            Ok(format_id) if gtrid.len() <= MAXGTRIDSIZE && bqual.len() <= MAXBQUALSIZE => Ok(Box::new(Xid {
                format_id,
                gtrid,
                bqual,
            })),
            _ => Err(self.syntax_error()),
        }
    }

    /// `view_tail`: what is checked before the query.
    pub(crate) fn view_name(&self, pos: Pos, if_not_exists: bool, column_names: &[LexString]) -> Result<()> {
        if if_not_exists && self.create_view.mode != ViewCreateMode::CreateNew {
            return Err(self.syntax_error_at(pos));
        }
        if self.create_json_duality_view && !column_names.is_empty() {
            return Err(reported!(ER_JDV_INVALID_DEFINITION_COLUMN_LIST_NOT_SUPPORTED));
        }
        match column_names.iter().find(|name| check_column_name(name)) {
            Some(name) => Err(reported!(ER_WRONG_COLUMN_NAME, c_str(name))),
            None => Ok(()),
        }
    }

    /// `PT_create_table_stmt`, and what its `make_cmd()` refuses.
    pub(crate) fn create_table(
        &mut self,
        pos: Pos,
        table_type: TableType,
        only_if_not_exists: bool,
        table_name: TableIdent,
        definition: CreateTableDefinition,
    ) -> Box<PtCreateTableStmt> {
        if let CreateTableDefinition::Elements(elements) = &definition {
            let checked = self
                .check_table_elements(elements.opt_table_element_list.iter().flatten())
                .and_then(|()| match &elements.opt_partitioning {
                    Some(partitioning) => self.check_partition(partitioning),
                    None => Ok(()),
                });
            if let Err(error) = checked {
                self.defer_error(error);
            }
        }
        Box::new(PtCreateTableStmt {
            pos,
            table_type,
            only_if_not_exists,
            table_name,
            definition,
        })
    }

    fn check_table_elements<'a>(&self, elements: impl IntoIterator<Item = &'a PtTableElement>) -> Result<()> {
        elements.into_iter().try_for_each(|element| match element {
            PtTableElement::Column(column) => self.check_field_def(&column.field_def),
            PtTableElement::Constraint(_) => Ok(()),
        })
    }

    /// `PT_alter_table_stmt`, and what its `make_cmd()` refuses.
    pub(crate) fn alter_table(&mut self, stmt: PtAlterTableStmt) -> Box<PtAlterTableStmt> {
        let checked = match &stmt.actions {
            AlterTableActions::List(actions) => actions.iter().try_for_each(|action| match action {
                PtDdlTableOption::AddColumn(column) => self.check_field_def(&column.field_def),
                PtDdlTableOption::AddColumns(elements) => self.check_table_elements(elements),
                PtDdlTableOption::ChangeColumn(change) => self.check_field_def(&change.field_def),
                PtDdlTableOption::PartitionBy(partition) => self.check_partition(partition),
                _ => Ok(()),
            }),
            AlterTableActions::Standalone(action) => match &**action {
                PtAlterTableStandaloneAction::AddPartitionDefList { def_list: list, .. }
                | PtAlterTableStandaloneAction::ReorganizePartitionInto { into: list, .. } => {
                    self.check_part_def_list(list)
                }
                _ => Ok(()),
            },
        };
        if let Err(error) = checked {
            self.defer_error(error);
        }
        Box::new(stmt)
    }

    /// `LEX::expr_allows_subquery` is off: `PT_subquery::do_contextualize` refuses one.
    pub(crate) fn no_subquery(&self, e: &Expr) -> Result<()> {
        let mut found = None;
        any_expr(e, |e| {
            found = match &e.kind {
                PtExprKind::SinglerowSubselect { subselect }
                | PtExprKind::ExistsSubselect { subselect }
                | PtExprKind::CompOpAll { subselect, .. }
                | PtExprKind::InSubselect {
                    subquery: subselect, ..
                } => Some(subselect.pos),
                _ => None,
            };
            found.is_some()
        });
        found.map_or(Ok(()), |pos| Err(self.syntax_error_at(pos)))
    }

    /// `ALTER INSTANCE ENABLE INNODB REDO_LOG`
    pub(crate) fn innodb_redo_log(&self, engine_pos: Pos, engine: &[u8], log_pos: Pos, log: &[u8]) -> Result<()> {
        match () {
            _ if !engine.eq_ignore_ascii_case(b"INNODB") => Err(self.syntax_error_at(engine_pos)),
            _ if !log.eq_ignore_ascii_case(b"REDO_LOG") => Err(self.syntax_error_at(log_pos)),
            _ => Ok(()),
        }
    }

    /// `PT_handler_*::make_cmd`: what they refuse from the tree alone.
    pub(crate) fn check_handler(&mut self, handler: &HandlerStatement) {
        let (values, where_, limit) = match handler {
            HandlerStatement::Open { .. } | HandlerStatement::Close { .. } => (None, None, None),
            HandlerStatement::TableScan {
                opt_where_clause,
                opt_limit_clause,
                ..
            }
            | HandlerStatement::IndexScan {
                opt_where_clause,
                opt_limit_clause,
                ..
            } => (None, opt_where_clause.as_ref(), opt_limit_clause.as_ref()),
            HandlerStatement::IndexRangeScan {
                keypart_values,
                opt_where_clause,
                opt_limit_clause,
                ..
            } => (
                Some(keypart_values),
                opt_where_clause.as_ref(),
                opt_limit_clause.as_ref(),
            ),
        };
        let limit = limit
            .into_iter()
            .flat_map(|clause| [Some(&clause.limit), clause.opt_offset.as_ref()]);
        let checked = values
            .into_iter()
            .flatten()
            .try_for_each(|e| self.no_subquery(e))
            .and_then(|()| self.not_in_stored_program("HANDLER"))
            .and_then(|()| {
                let rest = where_.into_iter().chain(limit.flatten());
                rest.into_iter().try_for_each(|e| self.no_subquery(e))
            });
        if let Err(error) = checked {
            self.defer_error(error);
        }
    }

    /// `sql_statement: END_OF_INPUT`
    pub(crate) fn empty_query(&self) -> Result<()> {
        match self.lip.has_comment || self.bootstrap_system_thread {
            true => Ok(()),
            false => Err(reported!(ER_EMPTY_QUERY)),
        }
    }

    /// The expression of a generated column, as `PARSE_GCOL_EXPR(...)`.
    pub(crate) fn gcol_expression(&mut self, name: LexString, e: Expr) -> Result<()> {
        if !name.eq_ignore_ascii_case(b"PARSE_GCOL_EXPR") {
            return Err(self.syntax_error());
        }
        self.statement = Statement::Partial(PartialTree::Expression(e));
        Ok(())
    }

    /// `prefix.name`, where the prefix is no scope: `GLOBAL.GLOBAL.x`.
    pub(crate) fn bipartite_name(&self, pos: Pos, prefix: LexString, name: LexString) -> Result<Box<BipartiteName>> {
        match check_reserved_words(c_str(&prefix)) {
            true => Err(self.syntax_error_at(pos)),
            false => Ok(Box::new((Some(prefix), name))),
        }
    }

    pub(crate) fn deprecated_ascii(&mut self) {
        self.lip.push_deprecated_warn("ASCII", "CHARACTER SET charset_name");
    }

    pub(crate) fn deprecated_unicode(&mut self) {
        self.lip.push_deprecated_warn("UNICODE", "CHARACTER SET charset_name");
    }

    pub(crate) fn deprecated_binary(&mut self) {
        self.lip.push_deprecated_warn(
            "BINARY as attribute of a type",
            "a CHARACTER SET clause with _bin collation",
        );
    }

    pub(crate) fn deprecated_national(&mut self) {
        self.lip.push_warning(Message::new(ER_DEPRECATED_NATIONAL, vec![]));
    }

    /// The text of a keyword as the name that it is here.
    pub(crate) fn keyword(&self, pos: Pos) -> LexString {
        // With IGNORE_SPACE the scanner has gone over the spaces behind it.
        LexString::new(crate::lex_user::trim_whitespace(self.lip.raw(pos.raw)))
    }

    /// `THD::convert_string`
    pub(crate) fn convert_string(
        &mut self,
        to_cs: &'static CharsetInfo,
        from: LexString,
        report_error: bool,
    ) -> Result<LexString> {
        let from_cs = self.lip.cs.info();
        if from.is_ascii() && to_cs.mbminlen == 1 || !strings::needs_conversion(0, from_cs, Some(to_cs)).0 {
            return Ok(from);
        }
        let mut to = Vec::with_capacity(from.len());
        if strings::copy_and_convert(&mut to, to_cs, &from, from_cs) > 0 {
            let args = vec![
                (&strings::convert_to_printable(32, &from, from_cs, 6)[..]).into(),
                from_cs.csname.into(),
                to_cs.csname.into(),
            ];
            if report_error {
                return Err(crate::error::my_error(ER_CANNOT_CONVERT_STRING, args));
            }
            self.lip.push_warning(Message {
                code: ER_INVALID_CHARACTER_STRING,
                text: ER_CANNOT_CONVERT_STRING,
                format: None,
                args,
            });
        }
        Ok(to.into())
    }

    /// `IDENT_sys: IDENT_QUOTED`: a name in `utf8mb3`.
    pub(crate) fn ident_sys(&mut self, name: LexString) -> Result<LexString> {
        if name.is_ascii() {
            return Ok(name);
        }
        if self.lip.cs.is_system_charset() {
            let cs = my_charset_utf8mb3_general_ci;
            if cs.well_formed_len(&name, name.len()).0 < name.len() {
                let shown = strings::convert_to_printable(512, &name, my_charset_bin, 0);
                return Err(reported!(ER_INVALID_CHARACTER_STRING, cs.csname, &shown[..]));
            }
            return Ok(name);
        }
        self.convert_string(my_charset_utf8mb3_general_ci, name, false)
    }

    /// `TEXT_STRING_sys`: a string in `utf8mb3`.
    pub(crate) fn text_string_sys(&mut self, text: LexString) -> Result<LexString> {
        self.convert_string(my_charset_utf8mb3_general_ci, text, false)
    }

    /// `TEXT_STRING_validated`: the same, where a character without a counterpart is an error.
    pub(crate) fn text_string_validated(&mut self, text: LexString) -> Result<LexString> {
        self.convert_string(my_charset_utf8mb3_general_ci, text, true)
    }

    /// `TEXT_STRING_literal`: a string in the character set of `collation_connection`.
    pub(crate) fn text_string_literal(&mut self, text: LexString) -> Result<LexString> {
        self.convert_string(self.collation_connection, text, false)
    }

    /// `TEXT_STRING_filesystem`: a string in `character_set_filesystem`.
    pub(crate) fn text_string_filesystem(&mut self, text: LexString) -> Result<LexString> {
        self.convert_string(self.character_set_filesystem, text, false)
    }

    /// `check_and_convert_db_name(name, false)`
    pub(crate) fn check_and_convert_db_name(&self, name: LexString) -> Result<LexString> {
        if name.is_empty() || name.len() > NAME_LEN {
            return Err(reported!(ER_WRONG_DB_NAME, c_str(&name)));
        }
        let name = self.casedn(name);
        match check_table_name(&name) {
            IdentNameCheck::Ok => Ok(name),
            IdentNameCheck::Wrong => Err(reported!(ER_WRONG_DB_NAME, c_str(&name))),
            IdentNameCheck::TooLong => Err(reported!(ER_TOO_LONG_IDENT, c_str(&name))),
        }
    }

    /// The name of a table or database in lower case, if `lower_case_table_names` is set.
    fn casedn(&self, name: LexString) -> LexString {
        if self.lower_case_table_names == 0 {
            return name;
        }
        let mut name = name.to_vec();
        my_charset_utf8mb3_general_ci.casedn(&mut name);
        name.into()
    }

    /// `charset_name`
    pub(crate) fn charset_name(&mut self, name: &[u8]) -> Result<&'static CharsetInfo> {
        let cs =
            sql_lex::get_charset_by_csname(name).ok_or_else(|| reported!(ER_UNKNOWN_CHARACTER_SET, c_str(name)))?;
        self.lip.warn_on_deprecated_charset(cs, name);
        Ok(cs)
    }

    /// `collation_name`
    pub(crate) fn collation_name(&mut self, name: &[u8]) -> Result<&'static CharsetInfo> {
        let cs = collation_by_name(c_str(name)).ok_or_else(|| reported!(ER_UNKNOWN_COLLATION, c_str(name)))?;
        self.lip.warn_on_deprecated_collation(cs);
        Ok(cs)
    }

    /// `warn_on_deprecated_user_defined_collation`, and the name to give to `Item_func_set_collation`.
    pub(crate) fn user_defined_collation(&mut self, name: LexString) -> Result<LexString> {
        if name.is_empty() {
            return Ok(name);
        }
        let cs = collation_by_name(c_str(&name)).ok_or_else(|| reported!(ER_UNKNOWN_COLLATION, c_str(&name)))?;
        if cs.state & MY_CS_COMPILED == 0 {
            let message = Message::new(ER_WARN_DEPRECATED_USER_DEFINED_COLLATIONS, vec![cs.m_coll_name.into()]);
            self.lip.push_warning(message);
        }
        Ok(cs.m_coll_name.into())
    }

    /// `param_marker`
    pub(crate) fn param_marker(&mut self, pos: Pos) -> Expr {
        self.param_list.push(pos.raw.start);
        let index = self.param_list.len() as u32 - 1;
        expr(pos, PtExprKind::Param { index })
    }

    /// `ident '.' ident '.' ident`
    pub(crate) fn simple_ident_q_3d(
        &self,
        pos: Pos,
        db: LexString,
        table: LexString,
        field: LexString,
    ) -> Result<Expr> {
        let db = (!self.client_no_schema).then_some(self.check_and_convert_db_name(db)?);
        Ok(expr(pos, PtExprKind::SimpleIdentQ { db, table, field }))
    }

    /// `db.*`, `db.t.*`
    pub(crate) fn schema_wild(&self, pos: Pos, db: LexString, table: LexString) -> Result<Expr> {
        let db = self.check_and_convert_db_name(db)?;
        Ok(expr(
            pos,
            PtExprKind::Asterisk {
                opt_schema_name: (!self.client_no_schema).then_some(db),
                opt_table_name: Some(table),
            },
        ))
    }

    /// `Table_ident(db, table)`
    pub(crate) fn table_ident(&self, db: LexString, table: LexString) -> TableIdent {
        TableIdent {
            db: (!self.client_no_schema).then_some(db),
            table,
        }
    }

    /// `NCHAR` and its like: `utf8mb3`.
    pub(crate) fn national_type(
        &mut self,
        pos: Pos,
        field_type: FieldTypes,
        length: LexString,
        binary: bool,
    ) -> Box<PtType> {
        let cs = match binary {
            true => strings::my_charset_utf8mb3_bin,
            false => my_charset_utf8mb3_general_ci,
        };
        self.deprecated_national();
        PtType::text(pos, field_type, Some(length), Some(cs).into())
    }

    /// `JSON_DUALITY_OBJECT(...)`: only in the definition of a JSON duality view.
    pub(crate) fn json_duality_object(
        &self,
        pos: Pos,
        table_tags: u32,
        name_value_list: Vec<PtJdvNameValue>,
    ) -> Result<Expr> {
        match self.create_json_duality_view || self.parsing_json_duality_view {
            true => Ok(expr(
                pos,
                PtExprKind::FuncJsonDualityObject {
                    table_tags,
                    name_value_list,
                },
            )),
            false => Err(reported!(ER_JDV_INVALID_JSON_DUALITY_OBJECT_USAGE)),
        }
    }

    /// Whether a stored program is being parsed.
    pub(crate) fn in_stored_program(&self) -> bool {
        self.sphead.is_some()
    }

    /// `validate_cast_type_and_extract_length`: the length and the precision.
    fn validate_cast_type(&self, arg: &Expr, cast_type: &CastType, as_array: bool) -> Result<(i64, u32)> {
        use CastTarget::*;
        const DATETIME_MAX_DECIMALS: u64 = 6;
        const DECIMAL_MAX_PRECISION: u64 = 65;
        const DECIMAL_MAX_SCALE: u64 = 30;
        const PRECISION_FOR_DOUBLE: u64 = 53;
        const MAX_FIELD_BLOBLENGTH: u64 = u32::MAX as u64;
        const CONVERT_IF_BIGGER_TO_BLOB: i64 = 512;
        let not_yet = |what: &str| Err(reported!(ER_NOT_SUPPORTED_YET, what));
        if as_array {
            if self.in_stored_program() {
                return Err(reported!(ER_WRONG_USAGE, "CAST( .. AS .. ARRAY)", "stored routines"));
            }
            if cast_type.charset.is_some_and(|cs| cs != my_charset_bin) {
                return not_yet("specifying charset for multi-valued index");
            }
            let name = match cast_type.target {
                Year => "YEAR",
                Double => "DOUBLE",
                Float => "FLOAT",
                Json => "JSON",
                Point => "POINT",
                Linestring => "LINESTRING",
                Polygon => "POLYGON",
                Multipoint => "MULTIPOINT",
                Multilinestring => "MULTILINESTRING>",
                Multipolygon => "MULTIPOLYGON",
                Geometrycollection => "GEOMETRYCOLLECTION",
                _ => "",
            };
            if !name.is_empty() {
                return not_yet(&format!("CAST-ing data to array of {name}"));
            }
        }
        // The text of the argument, for a message.
        let shown = || {
            let text = self.lip.cpp_text(arg.pos.cpp.start, arg.pos.cpp.end);
            LexString::new(c_str(&text))
        };
        let precision_error = |n: i64| {
            Err(reported!(
                ER_TOO_BIG_PRECISION,
                n,
                &shown(),
                DECIMAL_MAX_PRECISION as i64
            ))
        };
        match cast_type.target {
            Time | Datetime => {
                let dec = cast_type
                    .dec
                    .as_ref()
                    .map_or(0, |dec| strtoul(dec).unwrap_or(u64::MAX) as u32 as u64);
                if dec > DATETIME_MAX_DECIMALS {
                    return Err(reported!(
                        ER_TOO_BIG_PRECISION,
                        dec as i32 as i64,
                        "CAST",
                        DATETIME_MAX_DECIMALS as i64
                    ));
                }
                Ok((0, dec as u32))
            }
            Decimal => {
                let Some(mut len) = cast_type.length.as_ref().map_or(Some(0), |len| strtoul(len)) else {
                    return precision_error(i32::MAX as i64);
                };
                let dec = cast_type.dec.as_ref().map_or(Some(0), |dec| strtoul(dec));
                let Some(dec) = dec.filter(|&dec| dec <= u32::MAX as u64) else {
                    return Err(reported!(
                        ER_TOO_BIG_SCALE,
                        i32::MAX as i64,
                        &shown(),
                        DECIMAL_MAX_SCALE as i64
                    ));
                };
                // `my_decimal_trim`
                if len == 0 && dec == 0 {
                    len = 10;
                }
                if len < dec {
                    return Err(reported!(ER_M_BIGGER_THAN_D, ""));
                }
                if len > DECIMAL_MAX_PRECISION {
                    return precision_error(len as i32 as i64);
                }
                if dec > DECIMAL_MAX_SCALE {
                    return Err(reported!(
                        ER_TOO_BIG_SCALE,
                        dec as i64,
                        &shown(),
                        DECIMAL_MAX_SCALE as i64
                    ));
                }
                Ok((len as i64, dec as u32))
            }
            Char => {
                let mut len = -1;
                if let Some(text) = &cast_type.length {
                    let read = my_strtoll10(text);
                    len = read.value;
                    if read.error != 0 || len > MAX_FIELD_BLOBLENGTH as i64 {
                        return Err(reported!(
                            ER_TOO_BIG_DISPLAYWIDTH,
                            "cast as char",
                            MAX_FIELD_BLOBLENGTH as i64
                        ));
                    }
                }
                if as_array && (len == -1 || len > CONVERT_IF_BIGGER_TO_BLOB) {
                    return not_yet("CAST-ing data to array of char/binary BLOBs");
                }
                Ok((len, 0))
            }
            Float => {
                let size = cast_type.length.as_ref().map_or(Some(0), |len| strtoul(len));
                match size {
                    Some(n) if n <= PRECISION_FOR_DOUBLE => Ok((n as i64, 0)),
                    _ => Err(reported!(
                        ER_TOO_BIG_PRECISION,
                        size.unwrap_or(u64::MAX) as i32 as i64,
                        "CAST",
                        PRECISION_FOR_DOUBLE as i64
                    )),
                }
            }
            _ => Ok((0, 0)),
        }
    }

    /// `create_func_cast`
    pub(crate) fn create_func_cast(&self, pos: Pos, a: Expr, cast_type: CastType, as_array: bool) -> Result<Expr> {
        const PRECISION_FOR_FLOAT: i64 = 24;
        let (length, dec) = self.validate_cast_type(&a, &cast_type, as_array)?;
        let CastType { target, charset, .. } = cast_type;
        if as_array {
            let cast_type = target;
            return Ok(expr(
                pos,
                PtExprKind::FuncArrayCast {
                    a,
                    cast_type,
                    length,
                    dec,
                    charset,
                },
            ));
        }
        let class = match target {
            CastTarget::SignedInt => FuncClass::ItemTypecastSigned,
            CastTarget::UnsignedInt => FuncClass::ItemTypecastUnsigned,
            CastTarget::Date => FuncClass::ItemTypecastDate,
            CastTarget::Year => FuncClass::ItemTypecastYear,
            CastTarget::Json => FuncClass::ItemTypecastJson,
            CastTarget::Point => FuncClass::ItemTypecastPoint,
            CastTarget::Linestring => FuncClass::ItemTypecastLinestring,
            CastTarget::Polygon => FuncClass::ItemTypecastPolygon,
            CastTarget::Multipoint => FuncClass::ItemTypecastMultipoint,
            CastTarget::Multilinestring => FuncClass::ItemTypecastMultilinestring,
            CastTarget::Multipolygon => FuncClass::ItemTypecastMultipolygon,
            CastTarget::Geometrycollection => FuncClass::ItemTypecastGeometrycollection,
            CastTarget::Time => return Ok(func_dec(pos, FuncDecClass::ItemTypecastTime, [a], dec as u8)),
            CastTarget::Datetime => return Ok(func_dec(pos, FuncDecClass::ItemTypecastDatetime, [a], dec as u8)),
            CastTarget::Decimal => {
                let length = length as u32;
                return Ok(expr(pos, PtExprKind::TypecastDecimal { a, length, dec }));
            }
            CastTarget::Char => {
                let charset = charset.unwrap_or(self.collation_connection);
                return Ok(expr(pos, PtExprKind::TypecastChar { a, length, charset }));
            }
            CastTarget::Float | CastTarget::Double => {
                let as_double = target == CastTarget::Double || length > PRECISION_FOR_FLOAT;
                return Ok(expr(pos, PtExprKind::TypecastReal { a, as_double }));
            }
        };
        Ok(func(pos, class, [a]))
    }

    /// `create_func_json_value`
    pub(crate) fn create_func_json_value(
        &self,
        pos: Pos,
        arg: Expr,
        path: Expr,
        cast_type: CastType,
        responses: JsonResponses,
    ) -> Result<Expr> {
        let (length, precision) = self.validate_cast_type(&arg, &cast_type, false)?;
        Ok(expr(
            pos,
            PtExprKind::FuncJsonValue(Box::new(ItemFuncJsonValue {
                arg,
                path,
                cast_type,
                length,
                precision,
                on_empty: responses.empty,
                on_error: responses.error,
            })),
        ))
    }

    /// The warnings of `PT_numeric_type`.
    pub(crate) fn numeric_type(
        &mut self,
        pos: Pos,
        field_type: FieldTypes,
        precision: Precision,
        options: u32,
    ) -> Box<PtType> {
        use FieldTypes::*;
        const CODE: u32 = ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT;
        if matches!(field_type, Float | Double | Newdecimal) {
            if field_type != Newdecimal && precision.dec.is_some() {
                self.warn(CODE, ER_WARN_DEPRECATED_FLOAT_DIGITS);
            }
            if options & UNSIGNED_FLAG != 0 {
                self.warn(CODE, ER_WARN_DEPRECATED_FLOAT_UNSIGNED);
            }
        } else if precision.length.is_some() {
            self.warn(CODE, ER_WARN_DEPRECATED_INTEGER_DISPLAY_WIDTH);
        }
        let mut t = PtType::new(pos, field_type);
        t.type_flags = options | if options & ZEROFILL_FLAG != 0 { UNSIGNED_FLAG } else { 0 };
        t.length = precision.length;
        t.dec = precision.dec;
        t
    }

    /// `YEAR(length)`
    pub(crate) fn year_type(&mut self, pos: Pos, length: Option<LexString>, options: u32) -> Result<Box<PtType>> {
        if let Some(length) = length {
            if strtoul(&length) != Some(4) {
                return Err(reported!(ER_INVALID_YEAR_COLUMN_LENGTH, "YEAR"));
            }
            self.lip.push_deprecated_warn("YEAR(4)", "YEAR");
        }
        if options == UNSIGNED_FLAG {
            self.warn(
                ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT,
                ER_WARN_DEPRECATED_YEAR_UNSIGNED,
            );
        }
        Ok(PtType::new(pos, FieldTypes::Year))
    }
}

/// `ON EMPTY` and `ON ERROR`.
#[derive(Clone, Debug, Default)]
pub struct JsonResponses {
    pub empty: JsonOnResponse,
    pub error: JsonOnResponse,
}

/// `init_index_hints`, and MySQL's order of the names, which it puts at the front of the list one by one.
pub(crate) fn init_index_hints(
    mut names: Vec<Option<LexString>>,
    hint_type: IndexHintType,
    clause: u8,
) -> Vec<IndexHint> {
    names.reverse();
    names
        .into_iter()
        .map(|key_name| IndexHint {
            hint_type,
            clause,
            key_name,
        })
        .collect()
}

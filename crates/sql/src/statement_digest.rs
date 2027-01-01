// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_strfunc.cc (Item_func_statement_digest, Item_func_statement_digest_text).

//! `STATEMENT_DIGEST()` and `STATEMENT_DIGEST_TEXT()`: the parser reads a statement that is a value.

use crate::sql_parse::command_of;
use ::handler::FieldType;
use errors::*;
use item::{Base, EvalContext, FuncImpl, ItemBase, ItemId, Items, MAX_BLOB_WIDTH, OpenTables, ResolveContext, Val};
use parser::{Parsed, ParserOptions};
use query::{Lex, Resolver, parser_options};
use session::charset::CollationId;
use session::{DiagnosticsArea, GLOBAL, Reported, Thd};
use strings::{SqlString, my_charset_bin};

/// `create_native` asks here for a function that `item` does not have.
pub fn make(name: &str) -> Option<Box<dyn FuncImpl>> {
    let is_text = match name {
        "statement_digest" => false,
        "statement_digest_text" => true,
        _ => return None,
    };
    Some(Box::new(ItemFuncStatementDigest { is_text }))
}

#[derive(Clone)]
struct ItemFuncStatementDigest {
    is_text: bool,
}

impl FuncImpl for ItemFuncStatementDigest {
    fn func_name(&self) -> &'static str {
        match self.is_text {
            true => "statement_digest_text",
            false => "statement_digest",
        }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    item::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector(self.func_name(), args)?;
        if self.is_text {
            me.collation = cx.base(args[0]).collation;
            me.set_data_type_string_32(MAX_BLOB_WIDTH);
        } else {
            let cs = cx.default_charset();
            me.set_string_in(64, cs);
        }
        Ok(())
    }

    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        use sha2::Digest;
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let cs = out.charset();
        if cs.mbminlen > 1 || cs == my_charset_bin {
            let args = [self.func_name().into(), cs.m_coll_name.into()];
            return Err(cx.thd.my_error(ER_FUNCTION_DOES_NOT_SUPPORT_CHARACTER_SET, &args));
        }
        let text = match out.as_bytes() {
            [0, ..] => b"",
            text => text,
        };
        let client = CollationId(cs.number as u16);
        let client = std::mem::replace(&mut cx.thd.variables.character_set_client, client);
        cx.thd.push_diagnostics_area(DiagnosticsArea::default());
        let options = parser_options(cx.thd);
        let parsed = options.and_then(|options| {
            let options = ParserOptions {
                digest: Some(GLOBAL.max_digest_length.get() as usize),
                ..options
            };
            let parsed = parse(cx.thd, text, &options)?;
            Ok((options, parsed))
        });
        let da = cx.thd.pop_diagnostics_area();
        cx.thd.variables.character_set_client = client;
        let Ok((options, parsed)) = parsed else {
            let error = da.error().expect("it was reported");
            // Only a literal shows what is wrong with it: the text may be somebody's secret.
            return Err(match cx.items[args[0]].basic_const_item() {
                true => {
                    let args = [(&error.message_text[..]).into()];
                    cx.thd.my_error(ER_PARSE_ERROR_IN_DIGEST_FN, &args)
                }
                false => cx.thd.my_error(ER_UNDISCLOSED_PARSE_ERROR_IN_DIGEST_FN, &[]),
            });
        };
        let digest = parsed.digest.expect("it was asked for");
        if self.is_text {
            out.copy_from(&digest.compute_digest_text(options.charset), cs);
        } else {
            out.clear();
            for byte in sha2::Sha256::digest(digest.bytes()) {
                out.append(format!("{byte:02x}").as_bytes());
            }
            cx.ascii_result(me, out);
        }
        Ok(Some(()))
    }
}

/// `THD::sql_parser`, which takes the tree apart too.
fn parse(thd: &mut Thd, text: &[u8], options: &ParserOptions) -> Result<Parsed, Reported> {
    let (mut parsed, _) = query::parse_sql(thd, text, options)?;
    let mut lex = Lex {
        text: parsed.cpp.text(text).into(),
        param_positions: parsed.param_list.clone(),
        ..Lex::default()
    };
    let statement = std::mem::replace(&mut parsed.statement, parser::Statement::Empty);
    if let Ok((sql_command, make_cmd)) = command_of(statement) {
        lex.sql_command = sql_command;
        let mut r = Resolver {
            thd: &mut *thd,
            items: &mut Items::default(),
            tables: &mut OpenTables::default(),
            lex: &mut lex,
        };
        let made = r.new_top_level_query().and_then(|_| make_cmd(&mut r));
        // What the server cannot do yet is no error of the text.
        let is_unported = |da: &DiagnosticsArea| da.error().is_some_and(|e| e.mysql_errno == ER_NOT_SUPPORTED_YET);
        if let Err(error) = made
            && !is_unported(thd.da())
        {
            return Err(error);
        }
    }
    Ok(parsed)
}

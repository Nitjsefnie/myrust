// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (parse_sql).

//! Runs the parser for a session: with its settings, and with its diagnostics area for what the parser has to say.

use parser::error::{Level, Warning};
use parser::{Parsed, ParserOptions};
use session::{GLOBAL, Reported, Severity, SqlCondition, Thd};

/// The settings of the session that decide how a text is read.
pub fn parser_options(thd: &mut Thd) -> Result<ParserOptions<'static>, Reported> {
    let bootstrap_system_thread = thd.is_bootstrap_system_thread();
    let v = &thd.variables;
    let client = v.character_set_client.get().expect("it cannot be NULL");
    let charset = parser::client_charset::client_charset(client);
    let collation = |id: session::charset::CollationId| id.get().expect("it cannot be NULL");
    Ok(ParserOptions {
        charset,
        sql_mode: v.sql_mode,
        default_collation_for_utf8mb4: collation(v.default_collation_for_utf8mb4),
        collation_connection: collation(v.collation_connection),
        character_set_filesystem: collation(v.character_set_filesystem),
        lower_case_table_names: GLOBAL.lower_case_table_names.get() as u8,
        bootstrap_system_thread,
        is_native_function: |name| item::item_create::find_native_function_builder(name).is_some(),
        ..Default::default()
    })
}

/// `parse_sql`. The conditions of the statement before stay until the parser has one of its own: `true` with the tree says so, and
/// that they are no longer to be thrown away before the statement runs (`DA_KEEP_PARSE_ERROR`).
pub fn parse_sql(thd: &mut Thd, text: &[u8], options: &ParserOptions) -> Result<(Parsed, bool), Reported> {
    let (result, warnings) = match parser::parse(text, options) {
        Ok(mut parsed) => {
            let warnings = std::mem::take(&mut parsed.warnings);
            (Ok(parsed), warnings)
        }
        Err(error) => (Err(error.message), error.warnings),
    };
    let has_conditions = result.is_err() || !warnings.is_empty();
    if has_conditions {
        thd.da().reset_conditions();
    }
    for warning in warnings {
        raise(thd, warning);
    }
    match result {
        Ok(parsed) => Ok((parsed, has_conditions)),
        Err(mut message) => {
            // `m_qname`: the parser does not know the current database.
            if message.code == errors::ER_SP_NORETURN
                && let (Some(db), [parser::error::ErrorArg::Str(name)]) = (thd.db(), &mut message.args[..])
            {
                *name = [db, &b"."[..], name].concat().into();
            }
            let text = message.text_in(thd.message_language);
            Err(thd.my_message(message.code, text))
        }
    }
}

/// `sql_parser()` within a statement: its warnings come to those that there are, but for a program, which was told when it was made.
pub(crate) fn parse_again(thd: &mut Thd, text: &[u8], options: &ParserOptions) -> Result<Parsed, Reported> {
    let (result, warnings) = match parser::parse(text, options) {
        Ok(mut parsed) => {
            let warnings = std::mem::take(&mut parsed.warnings);
            (Ok(parsed), warnings)
        }
        Err(error) => (Err(error.message), error.warnings),
    };
    if options.program.is_none() {
        warnings.into_iter().for_each(|warning| raise(thd, warning));
    }
    result.map_err(|message| {
        let text = message.text_in(thd.message_language);
        thd.my_message(message.code, text)
    })
}

fn raise(thd: &mut Thd, warning: Warning) {
    let severity = match warning.level {
        Level::Note => Severity::Note,
        Level::Warning => Severity::Warning,
    };
    let text = warning.message.text_in(thd.message_language);
    thd.raise(SqlCondition::new(warning.message.code, severity, text));
}

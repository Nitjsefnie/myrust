// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/admin_cmd_arguments.cc.

//! The arguments of a command of the namespace `mysqlx`: one object, whose fields are asked for by name.

use crate::getter_any::{ScalarValue, scalar_value};
use crate::messages::*;
use crate::xpl_error::*;

/// `Admin_command_arguments_object`. What nobody has asked for is an error at the [`end`](Arguments::end).
pub struct Arguments<'a> {
    fields: Option<&'a [ObjectField]>,
    is_empty: bool,
    asked: Vec<&'static str>,
}

fn invalid(name: &str) -> ErrorCode {
    let text = format!("Invalid value for argument '{name}'");
    ErrorCode::new(ER_X_CMD_ARGUMENT_VALUE, text)
}

/// `String_argument_validator`
fn string_of(value: &Any, name: &str) -> Result<Vec<u8>> {
    match scalar_value(value) {
        Ok(ScalarValue::String(text)) if !text.contains(&0) => Ok(text.to_vec()),
        _ => Err(invalid(name)),
    }
}

impl<'a> Arguments<'a> {
    pub fn new(args: &'a [Any]) -> Arguments<'a> {
        let object = match args {
            [Any { obj: Some(object), .. }] => Some(&object.fld[..]),
            _ => None,
        };
        Arguments {
            fields: object,
            is_empty: args.is_empty(),
            asked: Vec::new(),
        }
    }

    /// `get_object_field`
    pub fn optional(&mut self, name: &'static str) -> Option<&'a Any> {
        let field = self.fields?.iter().find(|field| field.key == name.as_bytes())?;
        self.asked.push(name);
        Some(&field.value)
    }

    pub fn obligatory(&mut self, name: &'static str) -> Result<&'a Any> {
        self.optional(name).ok_or_else(|| {
            let text = format!("Invalid number of arguments, expected value for '{name}'");
            ErrorCode::new(ER_X_CMD_NUM_ARGUMENTS, text)
        })
    }

    pub fn optional_string(&mut self, name: &'static str) -> Result<Vec<u8>> {
        self.optional(name)
            .map_or(Ok(Vec::new()), |value| string_of(value, name))
    }

    pub fn uint(&mut self, name: &'static str) -> Result<u64> {
        match scalar_value(self.obligatory(name)?) {
            Ok(ScalarValue::Unsigned(value)) => Ok(value),
            _ => Err(invalid(name)),
        }
    }

    /// `string_list`: one, or an array of them
    pub fn strings(&mut self, name: &'static str) -> Result<Vec<Vec<u8>>> {
        let value = self.obligatory(name)?;
        match value.type_ {
            AnyType::Scalar => Ok(vec![string_of(value, name)?]),
            AnyType::Array => {
                let values = value.array.as_ref().map_or(&[][..], |array| &array.value);
                if values.is_empty() {
                    return Err(invalid(name));
                }
                let numbered = values.iter().enumerate();
                numbered
                    .map(|(i, value)| string_of(value, &format!("{name}[{i}]")))
                    .collect()
            }
            AnyType::Object => Err(invalid(name)),
        }
    }

    pub fn end(&self) -> Result {
        let Some(fields) = self.fields else {
            return match self.is_empty {
                true => Ok(()),
                false => {
                    let text = "Invalid type of arguments, expected object of arguments";
                    Err(ErrorCode::new(ER_X_CMD_ARGUMENT_TYPE, text))
                }
            };
        };
        let is_unknown = |field: &&ObjectField| !self.asked.iter().any(|name| name.as_bytes() == field.key);
        match fields.iter().find(is_unknown) {
            None => Ok(()),
            Some(field) => {
                let text = [b"'", &field.key[..], b"' is not a valid field"].concat();
                Err(ErrorCode::new(ER_X_CMD_INVALID_ARGUMENT, text))
            }
        }
    }
}

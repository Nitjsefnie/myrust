// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/admin_cmd_arguments.cc.

//! The arguments of a command of the namespace `mysqlx`: one object, whose fields are asked for by name.

use crate::getter_any::{ScalarValue, scalar_value};
use crate::messages::*;
use crate::xpl_error::*;
use crate::xpl_regex::Regex;
use std::sync::LazyLock;

/// `Admin_command_arguments_object`. What nobody has asked for is an error at the [`end`](Arguments::end).
pub struct Arguments<'a> {
    fields: Option<&'a [ObjectField]>,
    is_empty: bool,
    asked: Vec<&'static str>,
    /// Of an object in another one: where it is, for the errors
    path: String,
}

/// `String_argument_validator`
fn string_of(value: &Any) -> Option<Vec<u8>> {
    match scalar_value(value) {
        Ok(ScalarValue::String(text)) if !text.contains(&0) => Some(text.to_vec()),
        _ => None,
    }
}

/// `DOC_MEMBER_REGEX_NO_BACKSLASH_ESCAPES`
pub const DOC_MEMBER_REGEX: &str = concat!(
    r#"\$((\*{2})?(\[([[:digit:]]+|\*)\]|\.([[:alpha:]_\$][[:alnum:]_"#,
    r#"\$]*|\*|\".*\"|`.*`)))*"#
);

/// `Docpath_argument_validator`
fn docpath_of(value: &Any) -> Option<Vec<u8>> {
    static REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(DOC_MEMBER_REGEX));
    string_of(value).filter(|text| REGEX.matches(text))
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
            path: String::new(),
        }
    }

    /// The fields of an object that is an argument
    pub fn of_fields(fields: &'a [ObjectField]) -> Arguments<'a> {
        Arguments {
            fields: Some(fields),
            is_empty: true,
            asked: Vec::new(),
            path: String::new(),
        }
    }

    fn path(&self, name: &str) -> String {
        match self.path.is_empty() {
            true => name.into(),
            false => format!("{}.{name}", self.path),
        }
    }

    fn invalid(&self, name: &str) -> ErrorCode {
        let text = format!("Invalid value for argument '{}'", self.path(name));
        ErrorCode::new(ER_X_CMD_ARGUMENT_VALUE, text)
    }

    /// `get_object_field`
    pub fn optional(&mut self, name: &'static str) -> Option<&'a Any> {
        let field = self.fields?.iter().find(|field| field.key == name.as_bytes())?;
        self.asked.push(name);
        Some(&field.value)
    }

    fn missing(&self, name: &str) -> ErrorCode {
        let path = self.path(name);
        let text = format!("Invalid number of arguments, expected value for '{path}'");
        ErrorCode::new(ER_X_CMD_NUM_ARGUMENTS, text)
    }

    pub fn obligatory(&mut self, name: &'static str) -> Result<&'a Any> {
        self.optional(name).ok_or_else(|| self.missing(name))
    }

    pub fn string(&mut self, name: &'static str) -> Result<Vec<u8>> {
        string_of(self.obligatory(name)?).ok_or_else(|| self.invalid(name))
    }

    pub fn optional_string(&mut self, name: &'static str) -> Result<Option<Vec<u8>>> {
        let value = self.optional(name);
        value
            .map(|value| string_of(value).ok_or_else(|| self.invalid(name)))
            .transpose()
    }

    fn bool_of(&self, value: &Any, name: &str) -> Result<bool> {
        match scalar_value(value) {
            Ok(ScalarValue::Bool(value)) => Ok(value),
            _ => Err(self.invalid(name)),
        }
    }

    pub fn bool(&mut self, name: &'static str) -> Result<bool> {
        let value = self.obligatory(name)?;
        self.bool_of(value, name)
    }

    pub fn optional_bool(&mut self, name: &'static str) -> Result<bool> {
        match self.optional(name) {
            Some(value) => self.bool_of(value, name),
            None => Ok(false),
        }
    }

    fn uint_of(&self, value: &Any, name: &str) -> Result<u64> {
        match scalar_value(value) {
            Ok(ScalarValue::Unsigned(value)) => Ok(value),
            _ => Err(self.invalid(name)),
        }
    }

    pub fn uint(&mut self, name: &'static str) -> Result<u64> {
        let value = self.obligatory(name)?;
        self.uint_of(value, name)
    }

    pub fn optional_uint(&mut self, name: &'static str) -> Result<Option<u64>> {
        let value = self.optional(name);
        value.map(|value| self.uint_of(value, name)).transpose()
    }

    /// `docpath_arg`: the way to a member of a document; the argument has two names.
    pub fn docpath(&mut self, names: [&'static str; 2]) -> Result<Vec<u8>> {
        let value = self.optional(names[0]).or_else(|| self.optional(names[1]));
        let value = value.ok_or_else(|| self.missing(names[0]))?;
        docpath_of(value).ok_or_else(|| self.invalid(names[0]))
    }

    /// `object_arg`: the fields of an object
    pub fn optional_object(&mut self, name: &'static str) -> Result<Option<&'a [ObjectField]>> {
        let value = self.optional(name);
        value.map(|value| self.fields_of(value, name)).transpose()
    }

    pub fn object(&mut self, name: &'static str) -> Result<&'a [ObjectField]> {
        let value = self.obligatory(name)?;
        self.fields_of(value, name)
    }

    fn fields_of(&self, value: &'a Any, name: &str) -> Result<&'a [ObjectField]> {
        if value.type_ != AnyType::Object {
            let text = format!("Invalid data type for argument '{name}', expected 'object' type");
            return Err(ErrorCode::new(ER_X_CMD_ARGUMENT_TYPE, text));
        }
        Ok(value.obj.as_ref().map_or(&[], |object| &object.fld))
    }

    /// `object_list`: one, or an array of them; the argument has two names.
    pub fn objects(&mut self, names: [&'static str; 2]) -> Result<Vec<Arguments<'a>>> {
        let value = self.optional(names[0]).or_else(|| self.optional(names[1]));
        let value = value.ok_or_else(|| self.missing(names[0]))?;
        let name = names[0];
        let of = |value: &'a Any, name: &str| Arguments {
            path: self.path(name),
            ..Arguments::of_fields(value.obj.as_ref().map_or(&[], |object| &object.fld))
        };
        match value.type_ {
            AnyType::Object => Ok(vec![of(value, name)]),
            AnyType::Array => {
                let values = value.array.as_ref().map_or(&[][..], |array| &array.value);
                if values.is_empty() {
                    return Err(self.invalid(name));
                }
                let mut all = Vec::new();
                for (i, value) in values.iter().enumerate() {
                    let name = format!("{name}[{i}]");
                    if value.type_ != AnyType::Object {
                        return Err(self.invalid(&name));
                    }
                    all.push(of(value, &name));
                }
                Ok(all)
            }
            AnyType::Scalar => Err(self.invalid(name)),
        }
    }

    /// `string_list`: one, or an array of them
    pub fn strings(&mut self, name: &'static str) -> Result<Vec<Vec<u8>>> {
        let value = self.obligatory(name)?;
        let values = match value.type_ {
            AnyType::Scalar => return Ok(vec![string_of(value).ok_or_else(|| self.invalid(name))?]),
            AnyType::Array => value.array.as_ref().map_or(&[][..], |array| &array.value),
            AnyType::Object => &[],
        };
        if values.is_empty() {
            return Err(self.invalid(name));
        }
        let of = |(i, value)| string_of(value).ok_or_else(|| self.invalid(&format!("{name}[{i}]")));
        values.iter().enumerate().map(of).collect()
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

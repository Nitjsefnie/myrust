// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/meta_schema_validator.cc.

//! Whether the schema that the documents of a collection shall keep to is a schema itself: a document that keeps to the schema of schemas.

use crate::messages::*;
use crate::xpl_error::*;
use json::json_schema::{MakePattern, Raw, Validator, append_token, resolve};

const MAX_DEPTH: usize = 100;
/// Deep enough to find what is too deep, and no deeper than the stack is
const MAX_PARSED_DEPTH: usize = 2 * MAX_DEPTH;

fn invalid(text: impl Into<Vec<u8>>) -> ErrorCode {
    ErrorCode::new(ER_X_INVALID_VALIDATION_SCHEMA, text)
}

fn invalid_document() -> ErrorCode {
    invalid("Validation schema is not a valid JSON document")
}

fn scalar_to_json(scalar: &Scalar) -> Option<Raw> {
    Some(match scalar.type_ {
        ScalarType::VSint => Raw::Int(scalar.v_signed_int?),
        ScalarType::VUint => match scalar.v_unsigned_int? {
            value if value <= i64::MAX as u64 => Raw::Int(value as i64),
            value => Raw::Uint(value),
        },
        ScalarType::VNull => Raw::Null,
        ScalarType::VOctets => Raw::String(scalar.v_octets.as_ref()?.value[..].into()),
        ScalarType::VDouble => Raw::Double(scalar.v_double?),
        ScalarType::VFloat => Raw::Double(scalar.v_float?.into()),
        ScalarType::VBool => Raw::Bool(scalar.v_bool?),
        ScalarType::VString => Raw::String(scalar.v_string.as_ref()?.value[..].into()),
    })
}

fn any_to_json(any: &Any) -> Option<Raw> {
    match any.type_ {
        AnyType::Scalar => scalar_to_json(any.scalar.as_ref()?),
        AnyType::Object => {
            let fields = any.obj.iter().flat_map(|object| &object.fld);
            let member = |field: &ObjectField| Some((field.key[..].into(), any_to_json(&field.value)?));
            fields.map(member).collect::<Option<_>>().map(Raw::Object)
        }
        AnyType::Array => {
            let values = any.array.iter().flat_map(|array| &array.value);
            values.map(any_to_json).collect::<Option<_>>().map(Raw::Array)
        }
    }
}

/// `Meta_schema_validator::validate`. Returns the text of the schema.
pub fn validate(schema: &Any) -> Result<Vec<u8>> {
    let document = match schema.type_ {
        AnyType::Object => any_to_json(schema),
        AnyType::Scalar => {
            let text = schema.scalar.as_ref().and_then(|scalar| scalar.v_string.as_ref());
            let text = &text.ok_or_else(invalid_document)?.value;
            if text.is_empty() {
                return Ok(Vec::new());
            }
            // The C++ parses a text that ends with a zero.
            let text = text.split(|c| *c == 0).next().unwrap_or_default();
            Raw::parse(text, MAX_PARSED_DEPTH)
        }
        AnyType::Array => None,
    };
    let document = document.ok_or_else(invalid_document)?;
    if !matches!(document, Raw::Object(_)) {
        return Err(invalid("Validation schema is not a valid JSON object"));
    }
    pre_validate(0, "#", &document, &document)?;
    check_by_meta_schema(&document)?;
    let mut text = Vec::new();
    document.write(&mut text);
    Ok(text)
}

/// Nothing is too deep, and each reference leads somewhere.
fn pre_validate(level: usize, pointer: &str, document: &Raw, value: &Raw) -> Result {
    if level > MAX_DEPTH {
        let text = format!("Validation schema exceeds the maximum depth on {pointer}");
        return Err(invalid(text));
    }
    match value {
        Raw::Array(values) => {
            for (i, value) in values.iter().enumerate() {
                pre_validate(level + 1, &format!("{pointer}/{i}"), document, value)?;
            }
        }
        Raw::Object(members) => {
            let Some((_, reference)) = members.iter().find(|(name, _)| **name == *b"$ref") else {
                for (name, value) in members {
                    pre_validate(level + 1, &append_token(pointer, name), document, value)?;
                }
                return Ok(());
            };
            if !is_reference_valid(document, reference) {
                let text = format!("Validation schema reference '{pointer}' is not valid");
                return Err(invalid(text));
            }
        }
        _ => {}
    }
    Ok(())
}

/// `rapidjson::Pointer` takes the fragment of a URI, which begins with `#`, or the plain form.
fn is_reference_valid(document: &Raw, reference: &Raw) -> bool {
    match reference {
        Raw::String(text) if text.starts_with(b"#") => resolve(document, text).is_some(),
        Raw::String(text) => {
            let fragment = format!("#{}", String::from_utf8_lossy(text).replace('%', "%25"));
            resolve(document, fragment.as_bytes()).is_some()
        }
        _ => false,
    }
}

fn check_by_meta_schema(document: &Raw) -> Result {
    // `^#(/(.+))*$`, the only expression in it
    let is_fragment = |text: &[u8]| text == b"#" || text.starts_with(b"#/") && text.len() > 2;
    let make_pattern: MakePattern = &|_| Some(Box::new(is_fragment));
    let Some(schema) = Raw::parse(REFERENCE_SCHEMA, MAX_DEPTH) else {
        return Err(invalid_document());
    };
    Validator::of_trusted(&schema, make_pattern)
        .validate_tree(document)
        .map_err(|report| {
            invalid(format!(
                "JSON validation schema location {} failed requirement: '{}' at meta schema location '{}'",
                report.document_location, report.schema_failed_keyword, report.schema_location
            ))
        })
}

/// `k_reference_schema`: that of draft 4, which takes no member that it does not name, but references
const REFERENCE_SCHEMA: &[u8] = br##"{
  "id": "http://json-schema.org/draft-04/schema#",
  "$schema": "http://json-schema.org/draft-04/schema#",
  "description": "Core schema meta-schema",
  "definitions": {
    "schemaArray": {
      "type": "array",
      "minItems": 1,
      "items": { "$ref": "#" }
    },
    "positiveInteger": {
      "type": "integer",
      "minimum": 0
    },
    "positiveIntegerDefault0": {
      "allOf": [
        { "$ref": "#/definitions/positiveInteger" },
        { "default": 0 }
      ]
    },
    "simpleTypes": {
      "enum": [ "array", "boolean", "integer", "null", "number", "object", "string" ]
    },
    "stringArray": {
      "type": "array",
      "items": { "type": "string" },
      "minItems": 1,
      "uniqueItems": true
    }
  },
  "type": "object",
  "properties": {
    "$ref": { "type": "string", "pattern": "^#(/(.+))*$" },
    "id": { "type": "string" },
    "$schema": { "type": "string" },
    "title": { "type": "string" },
    "description": { "type": "string" },
    "default": {},
    "multipleOf": {
      "type": "number",
      "minimum": 0,
      "exclusiveMinimum": true
    },
    "maximum": { "type": "number" },
    "exclusiveMaximum": {
      "type": "boolean",
      "default": false
    },
    "minimum": { "type": "number" },
    "exclusiveMinimum": {
      "type": "boolean",
      "default": false
    },
    "maxLength": { "$ref": "#/definitions/positiveInteger" },
    "minLength": { "$ref": "#/definitions/positiveIntegerDefault0" },
    "pattern": {
      "type": "string",
      "format": "regex"
    },
    "additionalItems": {
      "anyOf": [
        { "type": "boolean" },
        { "$ref": "#" }
      ],
      "default": {}
    },
    "items": {
      "anyOf": [
        { "$ref": "#" },
        { "$ref": "#/definitions/schemaArray" }
      ],
      "default": {}
    },
    "maxItems": { "$ref": "#/definitions/positiveInteger" },
    "minItems": { "$ref": "#/definitions/positiveIntegerDefault0" },
    "uniqueItems": {
      "type": "boolean",
      "default": false
    },
    "maxProperties": { "$ref": "#/definitions/positiveInteger" },
    "minProperties": { "$ref": "#/definitions/positiveIntegerDefault0" },
    "required": { "$ref": "#/definitions/stringArray" },
    "additionalProperties": {
      "anyOf": [
        { "type": "boolean" },
        { "$ref": "#" }
      ],
      "default": {}
    },
    "definitions": {
      "type": "object",
      "additionalProperties": { "$ref": "#" },
      "default": {}
    },
    "properties": {
      "type": "object",
      "additionalProperties": { "$ref": "#" },
      "default": {}
    },
    "patternProperties": {
      "type": "object",
      "additionalProperties": { "$ref": "#" },
      "default": {}
    },
    "dependencies": {
      "type": "object",
      "additionalProperties": {
        "anyOf": [
          { "$ref": "#" },
          { "$ref": "#/definitions/stringArray" }
        ]
      }
    },
    "enum": {
      "type": "array",
      "minItems": 1,
      "uniqueItems": true
    },
    "type": {
      "anyOf": [
        { "$ref": "#/definitions/simpleTypes" },
        {
          "type": "array",
          "items": { "$ref": "#/definitions/simpleTypes" },
          "minItems": 1,
          "uniqueItems": true
        }
      ]
    },
    "format": { "type": "string" },
    "allOf": { "$ref": "#/definitions/schemaArray" },
    "anyOf": { "$ref": "#/definitions/schemaArray" },
    "oneOf": { "$ref": "#/definitions/schemaArray" },
    "not": { "$ref": "#" }
  },
  "dependencies": {
    "exclusiveMaximum": [ "maximum" ],
    "exclusiveMinimum": [ "minimum" ]
  },
  "default": {},
  "additionalProperties": false
}"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::getter_any::{any_scalar, string_scalar};

    #[test]
    fn what_is_a_schema() {
        let check = |text: &str| {
            let done = validate(&any_scalar(string_scalar(text.as_bytes())));
            done.map_or_else(|e| e.text(), |text| String::from_utf8(text).unwrap())
        };
        for (schema, expected) in [
            ("", ""),
            (r#"{ "type" : "object" }"#, r#"{"type":"object"}"#),
            (r##"{"$ref":"#"}"##, r##"{"$ref":"#"}"##),
            ("[1]", "Validation schema is not a valid JSON object"),
            ("{", "Validation schema is not a valid JSON document"),
            (
                r##"{"properties":{"a":{"$ref":"#/b"}}}"##,
                "Validation schema reference '#/properties/a' is not valid",
            ),
            (
                r#"{"properties":{"a":{"type":"number","minimum":"1"}}}"#,
                "JSON validation schema location #/properties/a/minimum failed requirement: 'type' at meta schema location \
                 '#/properties/minimum'",
            ),
            (
                r#"{"foo":1}"#,
                "JSON validation schema location #/foo failed requirement: 'additionalProperties' at meta schema location '#'",
            ),
        ] {
            assert_eq!(check(schema), expected, "{schema}");
        }
        let deep = |n: usize| format!("{}{{}}{}", r#"{"not":"#.repeat(n), "}".repeat(n));
        assert!(check(&deep(100)).starts_with(r#"{"not""#));
        let text = check(&deep(150));
        assert_eq!(
            text,
            format!("Validation schema exceeds the maximum depth on #{}", "/not".repeat(101))
        );
    }
}

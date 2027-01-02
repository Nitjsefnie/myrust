// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_schema.h, sql-common/json_schema.cc, and RapidJSON's schema.h, which does the work there.

//! Whether a document keeps to a JSON schema (draft 4), and what of it does not.
//!
//! RapidJSON validates while it reads: the first thing that is wrong ends the reading, be it the schema or the text. Here the text becomes a
//! tree that ends where the text goes wrong, and going through that tree in the order of the text finds the same thing first.

use crate::ParseError;
use crate::json_parse::{Handler, JSON_DOCUMENT_MAX_DEPTH, read};
use std::collections::HashMap;

/// A regular expression of a schema: whether it matches somewhere in a text. `None`: it is no expression, and is not asked.
pub type Pattern = Box<dyn Fn(&[u8]) -> bool + Send>;
pub type MakePattern<'m> = &'m dyn Fn(&[u8]) -> Option<Pattern>;

/// What a `JsonSchemaErrorHandler` is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaError {
    /// `InvalidJsonText`: argument 1 is the schema, 2 the document.
    Text(u32, ParseError),
    /// `InvalidJsonType`: the schema is no object.
    NoObject,
    /// `NotSupported`: a reference to another document.
    Reference,
    TooDeep,
}

/// `Json_schema_validation_report`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub schema_location: String,
    pub schema_failed_keyword: &'static str,
    pub document_location: String,
}

impl Report {
    pub fn human_readable_reason(&self) -> String {
        format!(
            "The JSON document location '{}' failed requirement '{}' at JSON Schema location '{}'",
            self.document_location, self.schema_failed_keyword, self.schema_location
        )
    }
}

/// A document as it was written: members keep their order, and a name may stand twice.
#[derive(Clone, Debug)]
pub enum Raw {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    String(Box<[u8]>),
    Array(Vec<Raw>),
    Object(Vec<(Box<[u8]>, Raw)>),
    /// Here the text goes wrong.
    Broken,
}

struct RawBuilder {
    open: Vec<(Raw, Box<[u8]>)>,
    done: Option<Raw>,
    max_depth: usize,
    too_deep: bool,
}

impl Default for RawBuilder {
    fn default() -> RawBuilder {
        RawBuilder {
            open: Vec::new(),
            done: None,
            max_depth: JSON_DOCUMENT_MAX_DEPTH,
            too_deep: false,
        }
    }
}

/// `WriteString`
fn write_string(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &c in text {
        let escape = match c {
            b'"' | b'\\' => c,
            8 => b'b',
            12 => b'f',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            ..0x20 => {
                out.extend_from_slice(format!("\\u{c:04X}").as_bytes());
                continue;
            }
            _ => {
                out.push(c);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', escape]);
    }
    out.push(b'"');
}

/// `internal::dtoa`, `Prettify`: a number as short as it can be, with an exponent only when it is very great or small
fn write_double(value: f64, out: &mut Vec<u8>) {
    let scientific = format!("{value:e}");
    let exponent = scientific.split_once('e').and_then(|(_, e)| e.parse().ok());
    let text = match exponent.unwrap_or(0) {
        -6..21 => value.to_string(),
        _ => scientific,
    };
    out.extend_from_slice(text.as_bytes());
    if !text.contains(['.', 'e']) {
        out.extend_from_slice(b".0");
    }
}

impl RawBuilder {
    fn put(&mut self, value: Raw) -> bool {
        match self.open.last_mut() {
            None => self.done = Some(value),
            Some((Raw::Array(array), _)) => array.push(value),
            Some((Raw::Object(object), key)) => object.push((std::mem::take(key), value)),
            Some(_) => unreachable!("only containers are open"),
        }
        true
    }

    fn start(&mut self, value: Raw) -> bool {
        self.open.push((value, Box::default()));
        self.too_deep = self.open.len() > self.max_depth;
        !self.too_deep
    }

    fn end(&mut self) -> bool {
        let (value, _) = self.open.pop().expect("it was started");
        self.put(value)
    }

    /// The tree, up to where the text went wrong.
    fn finish(mut self, good: bool) -> Raw {
        // What follows a whole document does not belong to it.
        if !good && self.done.is_none() {
            self.put(Raw::Broken);
            while !self.open.is_empty() {
                self.end();
            }
        }
        self.done.expect("there is a value")
    }
}

impl Handler for RawBuilder {
    fn null(&mut self) -> bool {
        self.put(Raw::Null)
    }
    fn bool(&mut self, v: bool) -> bool {
        self.put(Raw::Bool(v))
    }
    fn int(&mut self, v: i64) -> bool {
        self.put(Raw::Int(v))
    }
    fn uint(&mut self, v: u64) -> bool {
        self.put(Raw::Uint(v))
    }
    fn double(&mut self, v: f64) -> bool {
        self.put(Raw::Double(v))
    }
    fn string(&mut self, v: &[u8]) -> bool {
        self.put(Raw::String(v.into()))
    }
    fn start_object(&mut self) -> bool {
        self.start(Raw::Object(Vec::new()))
    }
    fn key(&mut self, v: &[u8]) -> bool {
        self.open.last_mut().expect("a key stands in an object").1 = v.into();
        true
    }
    fn end_object(&mut self, _: usize) -> bool {
        self.end()
    }
    fn start_array(&mut self) -> bool {
        self.start(Raw::Array(Vec::new()))
    }
    fn end_array(&mut self, _: usize) -> bool {
        self.end()
    }
    fn too_deep(&self) -> bool {
        self.too_deep
    }
}

impl Raw {
    /// The document of a text. Where it has more than `max_depth` levels it is broken. `None`: the text is no document.
    pub fn parse(text: &[u8], max_depth: usize) -> Option<Raw> {
        let builder = RawBuilder {
            max_depth,
            ..Default::default()
        };
        let (builder, result) = read(text, builder);
        (result.is_ok() || builder.too_deep).then(|| builder.finish(result.is_ok()))
    }

    /// `rapidjson::Writer`: without spaces
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Raw::Null | Raw::Broken => out.extend_from_slice(b"null"),
            Raw::Bool(v) => out.extend_from_slice(v.to_string().as_bytes()),
            Raw::Int(v) => out.extend_from_slice(v.to_string().as_bytes()),
            Raw::Uint(v) => out.extend_from_slice(v.to_string().as_bytes()),
            Raw::Double(v) => write_double(*v, out),
            Raw::String(text) => write_string(text, out),
            Raw::Array(array) => {
                out.push(b'[');
                for (i, value) in array.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    value.write(out);
                }
                out.push(b']');
            }
            Raw::Object(members) => {
                out.push(b'{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    write_string(key, out);
                    out.push(b':');
                    value.write(out);
                }
                out.push(b'}');
            }
        }
    }

    fn get(&self, key: &[u8]) -> Option<&Raw> {
        match self {
            Raw::Object(members) => members.iter().find(|m| *m.0 == *key).map(|m| &m.1),
            _ => None,
        }
    }

    /// As the hash numbers of RapidJSON tell values apart: 1 and 1.0 are the same.
    fn same(&self, other: &Raw) -> bool {
        match (self, other) {
            (Raw::Null, Raw::Null) => true,
            (Raw::Bool(a), Raw::Bool(b)) => a == b,
            (Raw::String(a), Raw::String(b)) => a == b,
            (Raw::Array(a), Raw::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same(b)),
            (Raw::Object(a), Raw::Object(b)) => {
                a.len() == b.len() && a.iter().all(|(key, a)| b.iter().any(|(k, b)| k == key && a.same(b)))
            }
            _ => match (self.number(), other.number()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
        }
    }

    /// An integer and the same as a double.
    fn number(&self) -> Option<(i128, f64)> {
        Some(match *self {
            Raw::Int(v) => (v.into(), v as f64),
            Raw::Uint(v) => (v.into(), v as f64),
            Raw::Double(v) => (v as i128, v),
            _ => return None,
        })
    }

    fn is_integer(&self) -> bool {
        matches!(self, Raw::Int(_) | Raw::Uint(_))
    }

    /// `AssignIfExist` of a size.
    fn size(&self) -> Option<usize> {
        match *self {
            Raw::Int(v) => u32::try_from(v).ok().map(|v| v as usize),
            _ => None,
        }
    }

    fn is_broken(&self) -> bool {
        match self {
            Raw::Broken => true,
            Raw::Array(array) => array.last().is_some_and(Raw::is_broken),
            Raw::Object(object) => object.last().is_some_and(|m| m.1.is_broken()),
            _ => false,
        }
    }
}

const NULL: u32 = 1;
const BOOLEAN: u32 = 2;
const OBJECT: u32 = 4;
const ARRAY: u32 = 8;
const STRING: u32 = 16;
const NUMBER: u32 = 32;
const INTEGER: u32 = 64;

/// The schema that lets everything pass.
const TYPELESS: usize = 0;

struct Property {
    name: Box<[u8]>,
    schema: usize,
    required: bool,
    /// The names that have to be there with this one, or the schema that the object has to keep then.
    dependencies: Vec<Box<[u8]>>,
    dependencies_schema: Option<usize>,
}

/// `Schema`
struct Schema {
    /// `pointer_`, as a fragment of a URI.
    pointer: String,
    types: u32,
    values: Vec<Raw>,
    all_of: Vec<usize>,
    any_of: Vec<usize>,
    one_of: Vec<usize>,
    not: Option<usize>,
    properties: Vec<Property>,
    pattern_properties: Vec<(Option<Pattern>, usize)>,
    has_dependencies: bool,
    additional_properties: bool,
    additional_properties_schema: Option<usize>,
    min_properties: usize,
    max_properties: usize,
    items_list: Option<usize>,
    items_tuple: Option<Vec<usize>>,
    additional_items: bool,
    additional_items_schema: Option<usize>,
    min_items: usize,
    max_items: usize,
    unique_items: bool,
    pattern: Option<Pattern>,
    min_length: usize,
    max_length: usize,
    minimum: Option<Raw>,
    maximum: Option<Raw>,
    exclusive_minimum: bool,
    exclusive_maximum: bool,
    multiple_of: Option<Raw>,
    default_length: usize,
}

impl Default for Schema {
    fn default() -> Schema {
        Schema {
            pointer: "#".into(),
            types: u32::MAX,
            values: Vec::new(),
            all_of: Vec::new(),
            any_of: Vec::new(),
            one_of: Vec::new(),
            not: None,
            properties: Vec::new(),
            pattern_properties: Vec::new(),
            has_dependencies: false,
            additional_properties: true,
            additional_properties_schema: None,
            min_properties: 0,
            max_properties: usize::MAX,
            items_list: None,
            items_tuple: None,
            additional_items: true,
            additional_items_schema: None,
            min_items: 0,
            max_items: usize::MAX,
            unique_items: false,
            pattern: None,
            min_length: 0,
            max_length: usize::MAX,
            minimum: None,
            maximum: None,
            exclusive_minimum: false,
            exclusive_maximum: false,
            multiple_of: None,
            default_length: 0,
        }
    }
}

/// `Json_schema_validator`: a schema ready for many documents.
pub struct Validator {
    schemas: Vec<Schema>,
    root: usize,
    /// It refers to another document, which nobody can give.
    is_remote: bool,
}

struct Compiler<'c> {
    document: &'c Raw,
    schemas: Vec<Schema>,
    known: HashMap<String, usize>,
    is_remote: bool,
    make_pattern: MakePattern<'c>,
}

/// `StringifyUriFragment` of one more token behind a pointer, which begins with `#`.
pub fn append_token(pointer: &str, token: &[u8]) -> String {
    let mut out = String::from(pointer);
    out.push('/');
    for &c in token {
        match c {
            b'~' => out.push_str("~0"),
            b'/' => out.push_str("~1"),
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'.' | b'_' => out.push(c as char),
            _ => out.push_str(&format!("%{c:02X}")),
        }
    }
    out
}

/// The tokens of `#/a/b`, their escapes undone. `None`: it is no JSON pointer.
fn pointer_tokens(reference: &[u8]) -> Option<Vec<Vec<u8>>> {
    let text = reference.strip_prefix(b"#")?;
    if text.is_empty() {
        return Some(Vec::new());
    }
    let mut tokens = Vec::new();
    for token in text.strip_prefix(b"/")?.split(|&c| c == b'/') {
        let mut out = Vec::new();
        let mut rest = token;
        while let Some((&c, after)) = rest.split_first() {
            rest = after;
            let c = if c == b'%' {
                let digits = std::str::from_utf8(rest.get(..2)?).ok()?;
                rest = &rest[2..];
                u8::from_str_radix(digits, 16).ok()?
            } else {
                c
            };
            if c != b'~' {
                out.push(c);
                continue;
            }
            let (&escaped, after) = rest.split_first()?;
            rest = after;
            out.push(match escaped {
                b'0' => b'~',
                b'1' => b'/',
                _ => return None,
            });
        }
        tokens.push(out);
    }
    Some(tokens)
}

pub fn resolve<'d>(document: &'d Raw, reference: &[u8]) -> Option<(String, &'d Raw)> {
    let mut at = document;
    let mut pointer = String::from("#");
    for token in pointer_tokens(reference)? {
        at = match at {
            Raw::Object(_) => at.get(&token)?,
            Raw::Array(array) => {
                let index: usize = std::str::from_utf8(&token).ok()?.parse().ok()?;
                array.get(index)?
            }
            _ => return None,
        };
        pointer = append_token(&pointer, &token);
    }
    Some((pointer, at))
}

fn is_local_reference(node: &Raw) -> Option<&[u8]> {
    match node.get(b"$ref") {
        Some(Raw::String(s)) if **s == *b"#" || s.starts_with(b"#/") => Some(s),
        _ => None,
    }
}

/// `json_schema_has_unsafe_expansion`: a reference leads back to where it stands, or the schema is nested too deeply with its references.
fn has_unsafe_expansion(document: &Raw, node: &Raw, depth: usize, visiting: &mut Vec<*const Raw>) -> bool {
    if depth > JSON_DOCUMENT_MAX_DEPTH || visiting.contains(&(node as *const Raw)) {
        return true;
    }
    visiting.push(node);
    let mut children: Vec<&Raw> = Vec::new();
    if let Some(reference) = is_local_reference(node) {
        children.extend(resolve(document, reference).map(|r| r.1));
    }
    let nested = |v: &&Raw| matches!(v, Raw::Object(_) | Raw::Array(_));
    match node {
        Raw::Object(members) => children.extend(members.iter().map(|m| &m.1).filter(nested)),
        Raw::Array(array) => children.extend(array.iter().filter(nested)),
        _ => {}
    }
    let found = children
        .into_iter()
        .any(|child| has_unsafe_expansion(document, child, depth + 1, visiting));
    visiting.pop();
    found
}

/// `CreateSchemaRecursive`: every object of the document is taken for a schema, and what it refers to is looked for.
fn refers_elsewhere(node: &Raw) -> bool {
    match node {
        Raw::Object(members) => {
            matches!(node.get(b"$ref"), Some(Raw::String(s)) if !s.is_empty() && !s.starts_with(b"#"))
                || members.iter().any(|m| refers_elsewhere(&m.1))
        }
        Raw::Array(array) => array.iter().any(refers_elsewhere),
        _ => false,
    }
}

impl Compiler<'_> {
    /// `CreateSchema`
    fn create(&mut self, pointer: String, value: &Raw) -> usize {
        if !matches!(value, Raw::Object(_)) {
            return TYPELESS;
        }
        if let Some(&known) = self.known.get(&pointer) {
            return known;
        }
        match value.get(b"$ref") {
            Some(Raw::String(reference)) => {
                if reference.starts_with(b"#") {
                    let document = self.document;
                    return match resolve(document, reference) {
                        Some((at, target)) => self.create(at, target),
                        None => TYPELESS,
                    };
                }
                return TYPELESS;
            }
            Some(_) => return TYPELESS,
            None => {}
        }
        let id = self.schemas.len();
        self.schemas.push(Schema::default());
        self.known.insert(pointer.clone(), id);
        let schema = self.compile(pointer, value);
        self.schemas[id] = schema;
        id
    }

    fn list(&mut self, pointer: &str, value: &Raw, name: &str) -> Vec<usize> {
        let Some(Raw::Array(array)) = value.get(name.as_bytes()) else {
            return Vec::new();
        };
        let pointer = append_token(pointer, name.as_bytes());
        let create = |(i, v)| self.create(format!("{pointer}/{i}"), v);
        array.iter().enumerate().map(create).collect()
    }

    fn child(&mut self, pointer: &str, value: &Raw, name: &str) -> Option<usize> {
        let child = value.get(name.as_bytes())?;
        matches!(child, Raw::Object(_)).then(|| self.create(append_token(pointer, name.as_bytes()), child))
    }

    fn compile(&mut self, pointer: String, value: &Raw) -> Schema {
        let mut s = Schema::default();
        let get = |name: &str| value.get(name.as_bytes());
        let size = |name: &str, default: usize| get(name).and_then(Raw::size).unwrap_or(default);
        let flag = |name: &str, default: bool| match get(name) {
            Some(Raw::Bool(v)) => *v,
            _ => default,
        };
        let type_of = |v: &Raw| match v {
            Raw::String(name) => match &**name {
                b"null" => NULL,
                b"boolean" => BOOLEAN,
                b"object" => OBJECT,
                b"array" => ARRAY,
                b"string" => STRING,
                b"integer" => INTEGER,
                b"number" => NUMBER | INTEGER,
                _ => 0,
            },
            _ => 0,
        };
        match get("type") {
            Some(Raw::Array(types)) => s.types = types.iter().map(type_of).fold(0, |a, b| a | b),
            Some(name) => s.types = type_of(name),
            None => {}
        }
        if let Some(Raw::Array(values)) = get("enum") {
            s.values.clone_from(values);
        }
        s.all_of = self.list(&pointer, value, "allOf");
        s.any_of = self.list(&pointer, value, "anyOf");
        s.one_of = self.list(&pointer, value, "oneOf");
        s.not = get("not").map(|v| self.create(append_token(&pointer, b"not"), v));

        // Every name that is mentioned, once, in the order of the schema.
        let mut names: Vec<&[u8]> = Vec::new();
        let mut mention = |name| {
            if !names.contains(&name) {
                names.push(name);
            }
        };
        let properties = match get("properties") {
            Some(Raw::Object(members)) => &members[..],
            _ => &[],
        };
        properties.iter().for_each(|m| mention(&m.0));
        let strings = |v: Option<&'_ Raw>| -> Vec<Box<[u8]>> {
            match v {
                Some(Raw::Array(array)) => array
                    .iter()
                    .filter_map(|v| match v {
                        Raw::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            }
        };
        let required = strings(get("required"));
        required.iter().for_each(|name| mention(name));
        let dependencies = match get("dependencies") {
            Some(Raw::Object(members)) => {
                s.has_dependencies = true;
                &members[..]
            }
            _ => &[],
        };
        let targets: Vec<Vec<Box<[u8]>>> = dependencies.iter().map(|m| strings(Some(&m.1))).collect();
        for (member, targets) in dependencies.iter().zip(&targets) {
            mention(&member.0);
            targets.iter().for_each(|name| mention(name));
        }
        s.properties = names
            .into_iter()
            .map(|name| Property {
                name: name.into(),
                schema: TYPELESS,
                required: required.iter().any(|r| **r == *name),
                dependencies: Vec::new(),
                dependencies_schema: None,
            })
            .collect();
        let of_properties = append_token(&pointer, b"properties");
        for (name, schema) in properties {
            let schema = self.create(append_token(&of_properties, name), schema);
            if let Some(property) = s.properties.iter_mut().find(|p| p.name == *name) {
                property.schema = schema;
            }
        }
        if let Some(Raw::Object(members)) = get("patternProperties") {
            let of_patterns = append_token(&pointer, b"patternProperties");
            for (name, schema) in members {
                let schema = self.create(append_token(&of_patterns, name), schema);
                s.pattern_properties.push(((self.make_pattern)(name), schema));
            }
        }
        let of_dependencies = append_token(&pointer, b"dependencies");
        for ((name, schema), targets) in dependencies.iter().zip(targets) {
            let object = matches!(schema, Raw::Object(_));
            let schema = object.then(|| self.create(append_token(&of_dependencies, name), schema));
            if let Some(property) = s.properties.iter_mut().find(|p| p.name == *name) {
                property.dependencies = targets;
                property.dependencies_schema = schema;
            }
        }
        s.additional_properties = flag("additionalProperties", true);
        s.additional_properties_schema = self.child(&pointer, value, "additionalProperties");
        s.min_properties = size("minProperties", 0);
        s.max_properties = size("maxProperties", usize::MAX);
        s.items_list = self.child(&pointer, value, "items");
        if matches!(get("items"), Some(Raw::Array(_))) {
            s.items_tuple = Some(self.list(&pointer, value, "items"));
        }
        s.min_items = size("minItems", 0);
        s.max_items = size("maxItems", usize::MAX);
        s.additional_items = flag("additionalItems", true);
        s.additional_items_schema = self.child(&pointer, value, "additionalItems");
        s.unique_items = flag("uniqueItems", false);
        s.min_length = size("minLength", 0);
        s.max_length = size("maxLength", usize::MAX);
        if let Some(Raw::String(pattern)) = get("pattern") {
            s.pattern = (self.make_pattern)(pattern);
        }
        let number = |name| get(name).filter(|v| v.number().is_some()).cloned();
        s.minimum = number("minimum");
        s.maximum = number("maximum");
        s.exclusive_minimum = flag("exclusiveMinimum", false);
        s.exclusive_maximum = flag("exclusiveMaximum", false);
        s.multiple_of = number("multipleOf").filter(|v| v.number().is_some_and(|n| n.1 > 0.0));
        if let Some(Raw::String(default)) = get("default") {
            s.default_length = default.len();
        }
        s.pointer = pointer;
        s
    }
}

/// Why going through the document ends.
enum Stop {
    Invalid(Report),
    /// The text goes wrong here.
    Text,
}

type Checked = Result<(), Stop>;

/// `Validator`, with the way to the value that is looked at.
impl Validator {
    /// `Json_schema_validator::initialize`
    pub fn new(schema: &[u8], make_pattern: MakePattern) -> Result<Validator, SchemaError> {
        let (builder, result) = read(schema, RawBuilder::default());
        result.map_err(|e| SchemaError::Text(1, e))?;
        let document = builder.finish(true);
        if !matches!(document, Raw::Object(_)) {
            return Err(SchemaError::NoObject);
        }
        if has_unsafe_expansion(&document, &document, 0, &mut Vec::new()) {
            return Err(SchemaError::TooDeep);
        }
        Ok(Validator::of_trusted(&document, make_pattern))
    }

    /// Of a schema that is known to end, though it refers to itself
    pub fn of_trusted(document: &Raw, make_pattern: MakePattern) -> Validator {
        let mut compiler = Compiler {
            document,
            schemas: vec![Schema::default()],
            known: HashMap::new(),
            is_remote: refers_elsewhere(document),
            make_pattern,
        };
        let root = compiler.create("#".into(), document);
        Validator {
            root,
            is_remote: compiler.is_remote,
            schemas: compiler.schemas,
        }
    }

    /// A document that is there as a tree
    pub fn validate_tree(&self, document: &Raw) -> Result<(), Report> {
        match self.check(self.root, document, "#") {
            Err(Stop::Invalid(report)) => Err(report),
            _ => Ok(()),
        }
    }

    /// `is_valid_json_schema`: `Ok(Err(report))` says what is wrong with the document.
    pub fn validate(&self, document: &[u8]) -> Result<Result<(), Report>, SchemaError> {
        let (builder, result) = read(document, RawBuilder::default());
        let too_deep = builder.too_deep;
        let value = builder.finish(result.is_ok());
        let checked = self.check(self.root, &value, "#");
        match (checked, result) {
            (Err(Stop::Text), _) if too_deep => Err(SchemaError::TooDeep),
            (Err(Stop::Text), Err(e)) => Err(SchemaError::Text(2, e)),
            // What follows the document is wrong.
            (Ok(()), Err(e)) => Err(SchemaError::Text(2, e)),
            _ if self.is_remote => Err(SchemaError::Reference),
            (Err(Stop::Invalid(report)), _) => Ok(Err(report)),
            _ => Ok(Ok(())),
        }
    }

    fn passes(&self, schema: usize, value: &Raw) -> bool {
        self.check(schema, value, "#").is_ok()
    }

    fn check(&self, id: usize, value: &Raw, at: &str) -> Checked {
        let s = &self.schemas[id];
        let invalid = |keyword| {
            Err(Stop::Invalid(Report {
                schema_location: s.pointer.clone(),
                schema_failed_keyword: keyword,
                document_location: at.into(),
            }))
        };
        if id == TYPELESS {
            return if value.is_broken() { Err(Stop::Text) } else { Ok(()) };
        }
        let types = match value {
            Raw::Broken => return Err(Stop::Text),
            Raw::Null => NULL,
            Raw::Bool(_) => BOOLEAN,
            Raw::Int(_) | Raw::Uint(_) => INTEGER,
            Raw::Double(_) => NUMBER,
            Raw::String(_) => STRING,
            Raw::Array(_) => ARRAY,
            Raw::Object(_) => OBJECT,
        };
        if s.types & types == 0 {
            return invalid("type");
        }
        match value {
            Raw::Int(_) | Raw::Uint(_) | Raw::Double(_) => {
                if let Some(keyword) = check_number(s, value) {
                    return invalid(keyword);
                }
            }
            Raw::String(text) => {
                if let Ok(text) = std::str::from_utf8(text) {
                    let count = text.chars().count();
                    if count < s.min_length {
                        return invalid("minLength");
                    }
                    if count > s.max_length {
                        return invalid("maxLength");
                    }
                }
                if s.pattern.as_ref().is_some_and(|matches| !matches(text)) {
                    return invalid("pattern");
                }
            }
            Raw::Array(array) => {
                self.check_array(s, array, at)?;
                if array.len() < s.min_items {
                    return invalid("minItems");
                }
                if array.len() > s.max_items {
                    return invalid("maxItems");
                }
            }
            Raw::Object(members) => {
                for (key, value) in members {
                    self.check_member(s, key, value, &append_token(at, key))?;
                }
                let has = |name: &[u8]| members.iter().any(|m| *m.0 == *name);
                let is_missing =
                    |p: &Property| p.required && !has(&p.name) && self.schemas[p.schema].default_length == 0;
                if s.properties.iter().any(is_missing) {
                    return invalid("required");
                }
                if members.len() < s.min_properties {
                    return invalid("minProperties");
                }
                if members.len() > s.max_properties {
                    return invalid("maxProperties");
                }
                let is_unmet = |p: &Property| {
                    has(&p.name)
                        && (p.dependencies.iter().any(|name| !has(name))
                            || p.dependencies_schema.is_some_and(|d| !self.passes(d, value)))
                };
                if s.has_dependencies && s.properties.iter().any(is_unmet) {
                    return invalid("dependencies");
                }
            }
            _ => {}
        }
        // `EndValue`
        if !s.values.is_empty() && !s.values.iter().any(|v| v.same(value)) {
            return invalid("enum");
        }
        if !s.all_of.iter().all(|&of| self.passes(of, value)) {
            return invalid("allOf");
        }
        if !s.any_of.is_empty() && !s.any_of.iter().any(|&of| self.passes(of, value)) {
            return invalid("anyOf");
        }
        if !s.one_of.is_empty() && s.one_of.iter().filter(|&&of| self.passes(of, value)).count() != 1 {
            return invalid("oneOf");
        }
        if s.not.is_some_and(|not| self.passes(not, value)) {
            return invalid("not");
        }
        Ok(())
    }

    fn check_array(&self, s: &Schema, array: &[Raw], at: &str) -> Checked {
        for (i, value) in array.iter().enumerate() {
            let at = format!("{at}/{i}");
            let invalid = |keyword| {
                Err(Stop::Invalid(Report {
                    schema_location: s.pointer.clone(),
                    schema_failed_keyword: keyword,
                    document_location: at.clone(),
                }))
            };
            let schema = match (s.items_list, &s.items_tuple) {
                (Some(list), _) => list,
                (None, Some(tuple)) => match tuple.get(i).copied().or(s.additional_items_schema) {
                    Some(schema) => schema,
                    None if s.additional_items || matches!(value, Raw::Broken) => TYPELESS,
                    None => return invalid("additionalItems"),
                },
                _ => TYPELESS,
            };
            self.check(schema, value, &at)?;
            if s.unique_items && array[..i].iter().any(|v| v.same(value)) {
                return invalid("uniqueItems");
            }
        }
        Ok(())
    }

    /// `Schema::Key`, and what `EndValue` says of the schemas whose patterns match the name.
    fn check_member(&self, s: &Schema, key: &[u8], value: &Raw, at: &str) -> Checked {
        let matching = |(pattern, _): &&(Option<Pattern>, usize)| pattern.as_ref().is_some_and(|m| m(key));
        let patterns: Vec<usize> = s.pattern_properties.iter().filter(matching).map(|p| p.1).collect();
        let property = s.properties.iter().find(|p| *p.name == *key);
        let own = property.map(|p| p.schema).or(s.additional_properties_schema);
        if patterns.is_empty() {
            let Some(own) = own.or(s.additional_properties.then_some(TYPELESS)) else {
                return Err(Stop::Invalid(Report {
                    schema_location: s.pointer.clone(),
                    schema_failed_keyword: "additionalProperties",
                    document_location: at.into(),
                }));
            };
            return self.check(own, value, at);
        }
        if value.is_broken() {
            return Err(Stop::Text);
        }
        let of_patterns = patterns.iter().all(|&p| self.passes(p, value));
        let good = match own {
            None => of_patterns,
            Some(own) if property.is_some() => of_patterns && self.passes(own, value),
            Some(own) => of_patterns || self.passes(own, value),
        };
        if good {
            return Ok(());
        }
        Err(Stop::Invalid(Report {
            // The schema that lets everything pass stands for the value then.
            schema_location: "#".into(),
            schema_failed_keyword: "patternProperties",
            document_location: at.into(),
        }))
    }
}

/// `CheckInt`, `CheckUint`, `CheckDoubleMinimum` and the others.
fn check_number(s: &Schema, value: &Raw) -> Option<&'static str> {
    let (integer, double) = value.number()?;
    let order = |limit: &Raw| {
        let (i, d) = limit.number()?;
        if value.is_integer() && limit.is_integer() {
            Some(integer.cmp(&i))
        } else {
            double.partial_cmp(&d)
        }
    };
    if let Some(order) = s.minimum.as_ref().and_then(order)
        && (order.is_lt() || s.exclusive_minimum && order.is_eq())
    {
        return Some("minimum");
    }
    if let Some(order) = s.maximum.as_ref().and_then(order)
        && (order.is_gt() || s.exclusive_maximum && order.is_eq())
    {
        return Some("maximum");
    }
    let of = s.multiple_of.as_ref()?;
    let (i, d) = of.number()?;
    let is_multiple = if value.is_integer() && of.is_integer() {
        integer % i == 0
    } else {
        let q = double.abs() / d.abs();
        let rounded = (q + 0.5).floor();
        let difference = (rounded - q).abs();
        difference <= (q + rounded) * f64::EPSILON || difference < f64::MIN_POSITIVE
    };
    (!is_multiple).then_some("multipleOf")
}

#[test]
fn a_tree_as_text() {
    let written = |text: &str| {
        let mut out = Vec::new();
        Raw::parse(text.as_bytes(), 3).map(|tree| tree.write(&mut out))?;
        String::from_utf8(out).ok()
    };
    for (text, expected) in [
        (
            r#" { "b" : [ 1 , -2, 1.50 ], "a":null,"b":true } "#,
            r#"{"b":[1,-2,1.5],"a":null,"b":true}"#,
        ),
        (
            r#"["\/\u0001\n\"é", 1e2, 1e20, 1e21, -0.0, 1e-7, 0.00001]"#,
            r#"["/\u0001\n\"é",100.0,100000000000000000000.0,1e21,-0.0,1e-7,0.00001]"#,
        ),
        ("[[[[1]]]]", "[[[[null]]]]"),
    ] {
        assert_eq!(written(text).as_deref(), Some(expected), "{text}");
    }
    assert!(Raw::parse(b"{", 3).is_none());
}

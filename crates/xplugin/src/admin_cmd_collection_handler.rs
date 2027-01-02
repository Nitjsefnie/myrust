// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/admin_cmd_collection_handler.cc, plugin/x/src/helper/generate_hash.cc, and list_objects of
// plugin/x/src/admin_cmd_handler.cc.

//! Collections: tables with a document in each row, and maybe a schema that the documents have to keep to.

use crate::admin_cmd_arguments::Arguments;
use crate::admin_cmd_handler::{end_result, send_columns};
use crate::client::Client;
use crate::command_delegate::CollectDelegate;
use crate::crud_cmd_handler::wrong_document;
use crate::encoder::ColumnType;
use crate::getter_any::{any_object, any_scalar, string_scalar};
use crate::messages::*;
use crate::meta_schema_validator::validate;
use crate::query_string_builder::QueryStringBuilder;
use crate::session::Session;
use crate::sql_commands::*;
use crate::streaming_command_delegate::{Kind, StreamingDelegate};
use crate::xpl_error::*;
use errors::*;
use session::GLOBAL;
use sha1::{Digest as _, Sha1};

/// `generate_hash`: SHA1(SHA1(text)) in capital digits
pub fn generate_hash(text: &[u8]) -> String {
    let digest = Sha1::digest(Sha1::digest(text));
    digest.iter().map(|byte| format!("{byte:02X}")).collect()
}

pub fn invalid_schema() -> ErrorCode {
    ErrorCode::new(ER_X_BAD_SCHEMA, "Invalid schema")
}

pub fn invalid_collection() -> ErrorCode {
    ErrorCode::new(ER_X_BAD_TABLE, "Invalid collection name")
}

fn default_schema() -> Any {
    any_object(vec![("type", any_scalar(string_scalar(b"object")))])
}

/// What `validation` says: the schema as a text, and whether it is enforced
struct Validation {
    schema: Any,
    is_enforced: bool,
}

impl Validation {
    /// `create_default_validation_obj`
    fn default_one() -> Validation {
        Validation {
            schema: default_schema(),
            is_enforced: false,
        }
    }

    /// `get_validation_info`
    fn read(fields: &[ObjectField]) -> Result<Validation> {
        let args = &mut Arguments::of_fields(fields);
        let schema = args.optional("schema").cloned().unwrap_or_else(default_schema);
        let level = args.optional_string("level")?;
        args.end()?;
        let is_enforced = match level.map(|level| level.to_ascii_uppercase()).as_deref() {
            None | Some(b"" | b"STRICT") => true,
            Some(b"OFF") => false,
            Some(_) => {
                let text = "Invalid \"validation.level\" argument. Allowed values are 'OFF' and 'STRICT'";
                return Err(ErrorCode::new(ER_X_CMD_ARGUMENT_VALUE, text));
            }
        };
        Ok(Validation { schema, is_enforced })
    }
}

fn enforced(is_enforced: bool) -> &'static str {
    match is_enforced {
        true => "ENFORCED",
        false => "NOT ENFORCED",
    }
}

fn not_a_collection(schema: &[u8], collection: &[u8]) -> ErrorCode {
    let schema = match schema.is_empty() {
        true => Vec::new(),
        false => [schema, b"."].concat(),
    };
    let text = [b"Table '", &schema[..], collection, b"' exists but is not a collection"];
    ErrorCode::new(ER_X_INVALID_COLLECTION, text.concat())
}

/// `generate_constraint_name`
fn constraint_name(collection: &[u8]) -> String {
    let name = match GLOBAL.lower_case_table_names.get() {
        0 => collection.to_vec(),
        _ => lossy(collection).to_lowercase().into_bytes(),
    };
    format!("$val_strict_{}", generate_hash(&name))
}

fn put_table<'b>(qb: &'b mut QueryStringBuilder, schema: &[u8], collection: &[u8]) -> &'b mut QueryStringBuilder {
    if !schema.is_empty() {
        qb.quote_identifier(schema).put(".");
    }
    qb.quote_identifier(collection)
}

/// The names of a collection, which both have to be there
fn names(args: &mut Arguments<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
    Ok((args.string("schema")?, args.string("name")?))
}

fn check_names(schema: &[u8], collection: &[u8]) -> Result {
    if schema.is_empty() {
        return Err(invalid_schema());
    }
    if collection.is_empty() {
        return Err(invalid_collection());
    }
    Ok(())
}

impl Session {
    pub fn create_collection(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_create_collection, 1);
        let (schema, collection) = names(args)?;
        let options = args.optional_object("options")?;
        args.end()?;
        let options = &mut Arguments::of_fields(options.unwrap_or_default());
        let validation = options.optional_object("validation")?;
        let reuse_existing = options.optional_bool("reuse_existing")?;
        options.end()?;
        check_names(&schema, &collection)?;
        let validation = match validation.filter(|fields| !fields.is_empty()) {
            Some(fields) => Validation::read(fields),
            None => Ok(Validation::default_one()),
        };
        match self.create_collection_impl(&schema, &collection, validation?) {
            Err(error) if reuse_existing && error.error == ER_TABLE_EXISTS_ERROR => {
                if !self.is_collection(&schema, &collection) {
                    return Err(not_a_collection(&schema, &collection));
                }
            }
            done => done?,
        }
        client.proto().send_exec_ok();
        Ok(())
    }

    fn create_collection_impl(&mut self, schema: &[u8], collection: &[u8], validation: Validation) -> Result {
        let schema_text = validate(&validation.schema)?;
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("CREATE TABLE ");
        put_table(qb, schema, collection)
            .put(
                " (doc JSON,_id VARBINARY(32) GENERATED ALWAYS AS (JSON_UNQUOTE(JSON_EXTRACT(doc, '$._id'))) STORED PRIMARY \
                 KEY, _json_schema JSON GENERATED ALWAYS AS (",
            )
            .quote_json_string(&schema_text)
            .put("), CONSTRAINT `")
            .put(constraint_name(collection))
            .put("` CHECK (JSON_SCHEMA_VALID(_json_schema, doc)) ")
            .put(enforced(validation.is_enforced))
            .put(") CHARSET utf8mb4 ENGINE=InnoDB");
        self.sql.execute_sql(qb.get(), Box::<CollectDelegate>::default()).0
    }

    pub fn drop_collection(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_drop_collection, 1);
        let (schema, collection) = names(args)?;
        args.end()?;
        check_names(&schema, &collection)?;
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("DROP TABLE ");
        put_table(qb, &schema, &collection);
        self.sql.execute_sql(qb.get(), Box::<CollectDelegate>::default()).0?;
        client.proto().send_exec_ok();
        Ok(())
    }

    pub fn ensure_collection(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_ensure_collection, 1);
        let schema = args.optional_string("schema")?.unwrap_or_default();
        let collection = args.string("name")?;
        let options = args.optional_object("options")?;
        args.end()?;
        let options = &mut Arguments::of_fields(options.unwrap_or_default());
        let fields = options.optional_object("validation")?;
        options.end()?;
        if collection.is_empty() {
            return Err(invalid_collection());
        }
        let validation = match fields {
            Some(fields) => Validation::read(fields)?,
            None => Validation::default_one(),
        };
        match self.create_collection_impl(&schema, &collection, validation) {
            Err(error) if error.error == ER_TABLE_EXISTS_ERROR => {
                if !self.is_collection(&schema, &collection) {
                    return Err(not_a_collection(&schema, &collection));
                }
                let whole = any_object(vec![
                    ("schema", default_schema()),
                    ("level", any_scalar(string_scalar(b"OFF"))),
                ]);
                let whole = whole.obj.as_ref().map_or(&[][..], |object| &object.fld);
                self.modify_collection_validation(&schema, &collection, fields.unwrap_or(whole))?;
            }
            done => done?,
        }
        client.proto().send_exec_ok();
        Ok(())
    }

    fn modify_collection_validation(&mut self, schema: &[u8], collection: &[u8], validation: &[ObjectField]) -> Result {
        if validation.is_empty() {
            let text = "Arguments value used under \"validation\" must be an object with at least one field";
            return Err(ErrorCode::new(ER_X_CMD_ARGUMENT_OBJECT_EMPTY, text));
        }
        let Validation {
            schema: wanted,
            is_enforced,
        } = Validation::read(validation)?;
        let schema_text = validate(&wanted)?;
        let constraint = constraint_name(collection);
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("ALTER TABLE ");
        put_table(qb, schema, collection);
        let is_both = validation.len() == 2;
        if is_both || validation[0].key == b"schema" {
            qb.put(" MODIFY COLUMN _json_schema JSON GENERATED ALWAYS AS (")
                .quote_json_string(&schema_text)
                .put(") VIRTUAL");
        }
        if is_both {
            qb.put(",");
        }
        if is_both || validation[0].key == b"level" {
            qb.put(" ALTER CHECK ")
                .quote_identifier(constraint.as_bytes())
                .put(" ")
                .put(enforced(is_enforced));
        }
        let changed = self.sql.execute(qb.get(), Box::<CollectDelegate>::default()).0;
        let changed = match changed {
            Err(error) if matches!(error.error, ER_CHECK_CONSTRAINT_NOT_FOUND | ER_BAD_FIELD_ERROR) => {
                // A collection of a version that knew no schemas
                let has_schema = validation.iter().any(|field| field.key == b"schema");
                let new_schema = if has_schema {
                    &schema_text[..]
                } else {
                    br#"{"type":"object"}"#
                };
                let qb = &mut QueryStringBuilder::new(false);
                qb.put("ALTER TABLE ")
                    .quote_identifier(schema)
                    .put(".")
                    .quote_identifier(collection)
                    .put(" ADD COLUMN _json_schema JSON GENERATED ALWAYS AS (")
                    .quote_json_string(new_schema)
                    .put(") VIRTUAL, ADD CONSTRAINT ")
                    .quote_identifier(constraint.as_bytes())
                    .put(" CHECK (JSON_SCHEMA_VALID(_json_schema, doc)) ")
                    .put(enforced(is_enforced));
                match self.sql.execute(qb.get(), Box::<CollectDelegate>::default()).0 {
                    Err(error) if error.error == ER_CHECK_CONSTRAINT_VIOLATED => Err(error),
                    // Another error is not told.
                    _ => Ok(()),
                }
            }
            changed => changed,
        };
        match changed {
            Err(error) if error.error == ER_CHECK_CONSTRAINT_VIOLATED => {
                Err(self.detailed_validation_error(wrong_document())?)
            }
            changed => changed,
        }
    }

    pub fn modify_collection_options(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_modify_collection_options, 1);
        let (schema, collection) = names(args)?;
        let options = args.object("options")?;
        args.end()?;
        let options = &mut Arguments::of_fields(options);
        let validation = options.optional_object("validation")?.unwrap_or_default();
        options.end()?;
        check_names(&schema, &collection)?;
        self.modify_collection_validation(&schema, &collection, validation)?;
        client.proto().send_exec_ok();
        Ok(())
    }

    pub fn get_collection_options(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_get_collection_options, 1);
        let (schema, collection) = names(args)?;
        let options = args.strings("options")?;
        args.end()?;
        check_names(&schema, &collection)?;
        if let Some(unknown) = options.iter().find(|option| **option != b"validation") {
            let text = format!("Requested collection option '{}' doesn't exist.", lossy(unknown));
            return Err(ErrorCode::new(ER_X_COLLECTION_OPTION_DOESNT_EXISTS, text));
        }
        // `check_if_collection_exists_and_is_accessible`
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("SELECT 1 FROM ")
            .quote_identifier(&schema)
            .put(".")
            .quote_identifier(&collection)
            .put(" LIMIT 1");
        self.sql.query(qb.get())?;
        for _ in options {
            self.send_validation_option(client, &schema, &collection)?;
        }
        Ok(())
    }

    /// `get_validation_option`
    fn send_validation_option(&mut self, client: &mut Client, schema: &[u8], collection: &[u8]) -> Result {
        let ask = &mut |query: &str, constraint: Option<String>, end: &str| -> Result<Vec<u8>> {
            let mut qb = self.sql.query_string_builder();
            qb.put(query)
                .quote_string(schema)
                .put(" AND TABLE_NAME=")
                .quote_string(collection);
            if let Some(constraint) = constraint {
                qb.put(" AND CONSTRAINT_NAME = ").quote_string(constraint.as_bytes());
            }
            qb.put(end);
            let result = self.sql.query(qb.get())?;
            if result.rows.is_empty() {
                return Ok(Vec::new());
            }
            Ok(result.row(0)?.string()?.unwrap_or_default().to_vec())
        };
        let found = ask(
            "SELECT GENERATION_EXPRESSION FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=",
            None,
            " AND COLUMN_NAME='_json_schema';",
        )?;
        let level = ask(
            "SELECT IF(COUNT(*),\"strict\",\"off\") FROM information_schema.TABLE_CONSTRAINTS WHERE TABLE_SCHEMA=",
            Some(constraint_name(collection)),
            " AND ENFORCED='YES';",
        )?;
        // `create_validation_json`
        let start = found.iter().position(|c| *c == b'{').unwrap_or(0);
        let end = found.iter().rposition(|c| *c == b'}').map_or(found.len(), |at| at + 1);
        let found = match found.is_empty() {
            true => br#"{"type": "object"}"#,
            false => &found[start..end.max(start)],
        };
        let level = if level.is_empty() { b"off" } else { &level[..] };
        let parts = [
            br#"{ "validation": { "level": ""#,
            level,
            br#"", "schema": "#,
            found,
            b" } }",
        ];
        let proto = client.proto();
        send_columns(proto, &[(ColumnType::Bytes, "Result")]);
        proto.start_row();
        proto.field_string(&parts.concat());
        proto.send_row();
        end_result(proto);
        Ok(())
    }

    fn is_collection(&mut self, schema: &[u8], name: &[u8]) -> bool {
        let mut qb = self.sql.query_string_builder();
        let plain = qb.no_backslash_escapes;
        qb.put(format!(
            "SELECT COUNT(*) AS cnt,{} AS doc,{} AS id,{} AS gen, {} AS validation_schema FROM information_schema.columns \
             WHERE table_name = ",
            count_doc(),
            count_id(plain),
            count_gen(plain),
            count_schema()
        ))
        .quote_string(name)
        .put(" AND table_schema = ");
        match schema.is_empty() {
            true => qb.put("schema()"),
            false => qb.quote_string(schema),
        };
        let Ok(result) = self.sql.query(qb.get()) else {
            return false;
        };
        let counts = result.row(0).and_then(|mut row| {
            let mut counts = [0; 5];
            for count in &mut counts {
                *count = row.integer()?;
            }
            Ok(counts)
        });
        matches!(counts, Ok([all, 1, 1, generated, schema]) if result.rows.len() == 1 && all == generated + 2 + schema)
    }

    pub fn list_objects(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_list_objects, 1);
        let is_case_sensitive = GLOBAL.lower_case_table_names.get() == 0;
        let binary = match is_case_sensitive && !GLOBAL.lower_case_file_system.get() {
            true => "BINARY ",
            false => "",
        };
        let mut schema = args.optional_string("schema")?.unwrap_or_default();
        let pattern = args.optional_string("pattern")?.unwrap_or_default();
        args.end()?;
        if !is_case_sensitive {
            schema = lossy(&schema).to_lowercase().into_bytes();
        }
        // `is_schema_selected_and_exists`
        let qb = &mut QueryStringBuilder::new(false);
        qb.put("SHOW TABLES");
        if !schema.is_empty() {
            qb.put(" FROM ").quote_identifier(&schema);
        }
        self.sql.execute_sql(qb.get(), Box::<CollectDelegate>::default()).0?;
        let mut qb = self.sql.query_string_builder();
        let plain = qb.no_backslash_escapes;
        let (doc, id) = (count_doc(), count_id(plain));
        qb.put(format!(
            "SELECT {binary}T.table_name AS name, IF(ANY_VALUE(T.table_type) LIKE '%VIEW', IF(COUNT(*)=1 AND {doc}=1, \
             'COLLECTION_VIEW', 'VIEW'), IF({}-2 = {} AND {doc}=1 AND {id}=1, 'COLLECTION', 'TABLE')) AS type FROM \
             information_schema.tables AS T LEFT JOIN information_schema.columns AS C ON ({binary}T.table_schema = \
             C.table_schema AND {binary}T.table_name = C.table_name) WHERE T.table_schema = ",
            count_without_schema(),
            count_gen(plain),
        ));
        match schema.is_empty() {
            true => qb.put("schema()"),
            false => qb.quote_string(&schema),
        };
        if !pattern.is_empty() {
            qb.put(" AND T.table_name LIKE ").quote_string(&pattern);
        }
        qb.put(" GROUP BY name ORDER BY name");
        let delegate = StreamingDelegate::new(Kind::Plain, client.take_encoder(), false);
        let (done, delegate) = self.sql.execute_sql(qb.get(), Box::new(delegate));
        self.finish(client, *delegate);
        done
    }
}

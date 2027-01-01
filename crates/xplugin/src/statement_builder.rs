// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/{statement,find_statement,insert_statement,update_statement,delete_statement,view_statement}_builder.cc.

//! The CRUD messages as statements.

use crate::document_id::{DocumentIdAggregator, DocumentIdGenerator};
use crate::expr_generator::*;
use crate::messages::*;
use crate::xpl_error::*;

const DERIVED_TABLE_NAME: &str = "`_DERIVED_TABLE_`";

fn bad(error: u32, message: &str) -> ErrorCode {
    ErrorCode::new(error, message)
}

/// `validate_limit_expr`
fn validate_limit_expr(expr: &Expr) -> Result {
    let invalid = |text: String| Err(bad(ER_X_INVALID_ARGUMENT, &text));
    let literal = match expr.type_ {
        ExprType::Placeholder => return Ok(()),
        ExprType::Literal => expr.literal.as_ref(),
        other => {
            return invalid(format!(
                "Invalid expression type used in limit field: {}, expected types PLACEHOLDER or LITERAL",
                other as u32
            ));
        }
    };
    match literal.map_or((ScalarType::VSint, None), |l| (l.type_, l.v_signed_int)) {
        (ScalarType::VSint, Some(..0)) => invalid("Invalid value, limit fields doesn't allow negative values.".into()),
        (ScalarType::VSint | ScalarType::VUint, _) => Ok(()),
        (other, _) => invalid(format!(
            "Invalid scalar type used in limit field: {}, expected types UINT, SINT",
            other as u32
        )),
    }
}

/// `is_id_in_json`: also of a text that is no JSON, which the server will say. Only an `_id` of the document itself counts.
fn is_id_in_json(text: &[u8]) -> bool {
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    let (mut level, mut i, mut is_key) = (0, 0, false);
    let text = &text[..end];
    while i < text.len() {
        match text[i] {
            b'{' => (level, is_key) = (level + 1, true),
            b'[' => (level, is_key) = (level + 1000, false),
            b']' => level -= 1000,
            b'}' => level -= 1,
            b',' => is_key = level % 1000 != 0,
            b':' => is_key = false,
            b'"' => {
                let start = i + 1;
                i = start;
                while i < text.len() && text[i] != b'"' {
                    i += if text[i] == b'\\' { 2 } else { 1 };
                }
                if i >= text.len() {
                    return true;
                }
                if is_key && level == 1 && &text[start..i] == b"_id" {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    level != 0
}

fn has_short_path(path: &[DocumentPathItem], value: &[u8]) -> bool {
    matches!(path, [item] if item.type_ == DocumentPathItemType::Member
        && item.value.as_deref().unwrap_or_default() == value)
}

impl Generator<'_> {
    fn collection(&mut self, collection: &Collection) -> Result {
        if collection.name.is_empty() {
            return Err(bad(ER_X_BAD_TABLE, "Invalid name of table/collection"));
        }
        if let Some(schema) = collection.schema.as_deref().filter(|schema| !schema.is_empty()) {
            self.qb.quote_identifier(schema).put(".");
        }
        self.qb.quote_identifier(&collection.name);
        Ok(())
    }

    fn filter(&mut self, before: &str, criteria: Option<&Expr>) -> Result {
        match criteria {
            Some(criteria) => self.put(before).expr(criteria),
            None => Ok(()),
        }
    }

    fn order(&mut self, order: &[Order]) -> Result {
        if order.is_empty() {
            return Ok(());
        }
        self.put(" ORDER BY ").list(order, |gen_, item| {
            gen_.expr(&item.expr)?;
            if item.direction == Some(Direction::Desc) {
                gen_.put(" DESC");
            }
            Ok(())
        })
    }

    fn limit(&mut self, limit: Option<&Limit>, limit_expr: Option<&LimitExpr>, disallow_offset: bool) -> Result {
        match (limit, limit_expr) {
            (None, None) => {}
            (Some(_), Some(_)) => {
                let text = "Invalid message, one of 'limit' and 'limit_expr' fields is allowed. Received both";
                return Err(bad(ER_X_BAD_MESSAGE, text));
            }
            (Some(limit), None) => {
                self.put(" LIMIT ");
                match limit.offset {
                    Some(1..) if disallow_offset => {
                        let text = "Invalid parameter: non-zero offset value is not allowed for this operation";
                        return Err(bad(ER_X_INVALID_ARGUMENT, text));
                    }
                    Some(offset) if !disallow_offset => {
                        self.put(format!("{offset}, "));
                    }
                    _ => {}
                }
                self.put(limit.row_count.to_string());
            }
            (None, Some(limit)) => {
                self.put(" LIMIT ");
                limit.offset.as_ref().map_or(Ok(()), validate_limit_expr)?;
                validate_limit_expr(&limit.row_count)?;
                if let Some(offset) = &limit.offset {
                    if disallow_offset {
                        let text = "Invalid parameter: offset value is not allowed for this operation";
                        return Err(bad(ER_X_INVALID_ARGUMENT, text));
                    }
                    self.expr(offset)?;
                    self.put(", ");
                }
                self.expr(&limit.row_count)?;
            }
        }
        Ok(())
    }

    pub fn find(&mut self, msg: &Find) -> Result {
        let is_table = document_model_is_table(msg.data_model);
        let is_derived = !is_table && !msg.grouping.is_empty();
        self.put("SELECT ");
        if is_derived {
            if msg.projection.is_empty() {
                let text = "Invalid empty projection list for grouping";
                return Err(bad(ER_X_BAD_PROJECTION, text));
            }
            self.document_object(&msg.projection, |gen_, _, alias| {
                gen_.put(DERIVED_TABLE_NAME).put(".").qb.quote_identifier(alias);
                Ok(())
            })?;
            self.put(" FROM (SELECT ");
        }
        if is_table || is_derived {
            self.table_projection(&msg.projection)?;
        } else {
            self.document_projection(&msg.projection)?;
        }
        self.put(" FROM ").collection(&msg.collection)?;
        self.filter(" WHERE ", msg.criteria.as_ref())?;
        if !msg.grouping.is_empty() {
            self.put(" GROUP BY ")
                .list(&msg.grouping, |gen_, expr| gen_.expr(expr))?;
        }
        self.filter(" HAVING ", msg.grouping_criteria.as_ref())?;
        self.order(&msg.order)?;
        self.limit(msg.limit.as_ref(), msg.limit_expr.as_ref(), false)?;
        if is_derived {
            self.put(") AS ").put(DERIVED_TABLE_NAME);
        }
        self.row_locking(msg)
    }

    fn table_projection(&mut self, projection: &[Projection]) -> Result {
        if projection.is_empty() {
            self.put("*");
        }
        self.list(projection, |gen_, item| {
            gen_.expr(&item.source)?;
            if let Some(alias) = &item.alias {
                gen_.put(" AS ").qb.quote_identifier(alias);
            }
            Ok(())
        })
    }

    fn document_projection(&mut self, projection: &[Projection]) -> Result {
        match projection {
            [] => {
                self.put("doc");
                Ok(())
            }
            [item] if item.alias.is_none() && item.source.type_ == ExprType::Object => {
                self.expr(&item.source)?;
                self.put(" AS doc");
                Ok(())
            }
            _ => self.document_object(projection, |gen_, item, _| gen_.expr(&item.source)),
        }
    }

    fn document_object(
        &mut self,
        projection: &[Projection],
        value: impl Fn(&mut Self, &Projection, &[u8]) -> Result,
    ) -> Result {
        self.put("JSON_OBJECT(").list(projection, |gen_, item| {
            let Some(alias) = &item.alias else {
                return Err(bad(ER_X_PROJ_BAD_KEY_NAME, "Invalid projection target name"));
            };
            gen_.qb.quote_string(alias).put(", ");
            value(gen_, item, alias)
        })?;
        self.put(") AS doc");
        Ok(())
    }

    fn row_locking(&mut self, msg: &Find) -> Result {
        let Some(locking) = msg.locking else {
            if msg.locking_options.is_none() {
                return Ok(());
            }
            let text = "Invalid \"find\" message, \"locking\" field is required when \"locking_options\" is set.";
            return Err(bad(ER_X_BAD_LOCKING, text));
        };
        self.put(match locking {
            RowLock::SharedLock => " FOR SHARE",
            RowLock::ExclusiveLock => " FOR UPDATE",
        });
        self.put(match msg.locking_options {
            Some(RowLockOptions::Nowait) => " NOWAIT",
            Some(RowLockOptions::SkipLocked) => " SKIP LOCKED",
            None => "",
        });
        Ok(())
    }

    pub fn insert(&mut self, msg: &Insert, ids: &mut DocumentIds<'_>) -> Result {
        let is_table = document_model_is_table(msg.data_model);
        self.put("INSERT INTO ").collection(&msg.collection)?;
        if is_table && !msg.projection.is_empty() {
            self.put(" (").list(&msg.projection, |gen_, column| {
                gen_.qb.quote_identifier(column.name.as_deref().unwrap_or_default());
                Ok(())
            })?;
            self.put(")");
        } else if !is_table {
            if !msg.projection.is_empty() {
                return Err(bad(ER_X_BAD_PROJECTION, "Invalid projection for document operation"));
            }
            self.put(" (doc)");
        }
        if msg.row.is_empty() {
            return Err(bad(ER_X_MISSING_ARGUMENT, "Missing row data for Insert"));
        }
        let columns = if is_table { msg.projection.len() } else { 1 };
        self.put(" VALUES ").list(&msg.row, |gen_, row| {
            if row.field.is_empty() || columns != 0 && row.field.len() != columns {
                let text = "Wrong number of fields in row being inserted";
                return Err(bad(ER_X_BAD_INSERT_DATA, text));
            }
            if !is_table {
                return gen_.document(&row.field[0], ids);
            }
            gen_.put("(").list(&row.field, |gen_, expr| gen_.expr(expr))?;
            gen_.put(")");
            Ok(())
        })?;
        if msg.upsert == Some(true) {
            if is_table {
                let text = "Unable update on duplicate key for TABLE data model";
                return Err(bad(ER_X_BAD_INSERT_DATA, text));
            }
            self.put(format!(
                " AS _UPSERT_NEW_VALUES_(_NEW_DOC_) ON DUPLICATE KEY UPDATE doc = IF(JSON_UNQUOTE(JSON_EXTRACT(doc, '$._id')) = \
                 JSON_UNQUOTE(JSON_EXTRACT(_UPSERT_NEW_VALUES_._NEW_DOC_, '$._id')), _UPSERT_NEW_VALUES_._NEW_DOC_, \
                 MYSQLX_ERROR({ER_X_BAD_UPSERT_DATA}))"
            ));
        }
        Ok(())
    }

    /// `add_document`: one without an `_id` gets one.
    fn document(&mut self, doc: &Expr, ids: &mut DocumentIds<'_>) -> Result {
        if self.placeholders.is_some() {
            self.put(
                "((SELECT JSON_INSERT(`_DERIVED_TABLE_`.`value`,'$._id',\
                 CONVERT(MYSQLX_GENERATE_DOCUMENT_ID(@@AUTO_INCREMENT_OFFSET,@@AUTO_INCREMENT_INCREMENT,\
                 JSON_CONTAINS_PATH(`_DERIVED_TABLE_`.`value`,'one','$._id')) USING utf8mb4)) FROM (SELECT ",
            )
            .expr(doc)?;
            self.put(" AS `value`) AS `_DERIVED_TABLE_`))");
            return Ok(());
        }
        let literal = match doc.type_ {
            ExprType::Literal => doc.literal.as_ref(),
            ExprType::Placeholder => self.args.get(doc.position.unwrap_or_default() as usize),
            ExprType::Object => {
                let fields = doc.object.as_ref().map_or(&[][..], |object| &object.fld);
                let has_id = fields.iter().any(|field| field.key == b"_id");
                self.put(if has_id { "(" } else { "(JSON_SET(" }).expr(doc)?;
                if !has_id {
                    self.put(", '$._id', ").qb.quote_string(ids.next().as_bytes()).put(")");
                }
                self.put(")");
                return Ok(());
            }
            _ => None,
        };
        let text = literal.and_then(|literal| match literal.type_ {
            ScalarType::VString => literal.v_string.as_ref().map(|s| &s.value),
            ScalarType::VOctets => {
                let octets = literal.v_octets.as_ref()?;
                let is_text = matches!(octets.content_type.unwrap_or_default(), CT_PLAIN | CT_JSON);
                is_text.then_some(&octets.value)
            }
            _ => None,
        });
        match text {
            None => {
                self.put("(").expr(doc)?;
                self.put(")");
            }
            Some(text) if is_id_in_json(text) => {
                self.qb.put("(").quote_string(text).put(")");
            }
            Some(text) => {
                let id = ids.next();
                let qb = self.qb.put("(JSON_SET(").quote_string(text);
                qb.put(", '$._id', ").quote_string(id.as_bytes()).put("))");
            }
        }
        Ok(())
    }

    pub fn delete(&mut self, msg: &Delete) -> Result {
        self.put("DELETE FROM ").collection(&msg.collection)?;
        self.filter(" WHERE ", msg.criteria.as_ref())?;
        self.order(&msg.order)?;
        self.limit(msg.limit.as_ref(), msg.limit_expr.as_ref(), true)
    }

    pub fn update(&mut self, msg: &Update) -> Result {
        self.put("UPDATE ").collection(&msg.collection)?;
        if msg.operation.is_empty() {
            return Err(bad(ER_X_BAD_UPDATE_DATA, "Invalid update expression list"));
        }
        self.put(" SET ");
        match document_model_is_table(msg.data_model) {
            true => self.table_operations(&msg.operation)?,
            false => self.document_operations(&msg.operation)?,
        }
        self.filter(" WHERE ", msg.criteria.as_ref())?;
        self.order(&msg.order)?;
        self.limit(msg.limit.as_ref(), msg.limit_expr.as_ref(), true)
    }

    fn operation_value(&mut self, item: &UpdateOperation) -> Result {
        self.put(",").expr(&item.value.clone().unwrap_or_default())
    }

    fn document_operations(&mut self, operations: &[UpdateOperation]) -> Result {
        self.put("doc=JSON_SET(");
        let mut previous = None;
        for item in operations.iter().rev() {
            if previous.replace(item.operation) == Some(item.operation) {
                continue;
            }
            let Some(function) = json_function(item.operation) else {
                let text = "Invalid type of update operation for document";
                return Err(bad(ER_X_BAD_TYPE_OF_UPDATE, text));
            };
            self.put(function).put("(");
        }
        self.put("doc");
        let mut current = operations[0].operation;
        for item in operations {
            if std::mem::replace(&mut current, item.operation) != item.operation {
                self.put(")");
            }
            self.document_operation(item)?;
        }
        self.put("),'$._id',JSON_EXTRACT(`doc`,'$._id'))");
        Ok(())
    }

    fn document_operation(&mut self, item: &UpdateOperation) -> Result {
        use DocumentPathItemType::{Member, MemberAsterisk};
        let (source, path) = (&item.source, &item.source.document_path[..]);
        if source.schema_name.is_some() || source.table_name.is_some() || source.name.is_some() {
            return Err(bad(ER_X_BAD_COLUMN_TO_UPDATE, "Invalid column name to update"));
        }
        if matches!(item.operation, UpdateType::ItemMerge | UpdateType::MergePatch) {
            if !path.is_empty() && !has_short_path(path, b"") {
                let text = "Unexpected source for ITEM_MERGE operation";
                return Err(bad(ER_X_BAD_UPDATE_DATA, text));
            }
            return self.operation_value(item);
        }
        if path
            .first()
            .is_some_and(|item| !matches!(item.type_, Member | MemberAsterisk))
        {
            return Err(bad(ER_X_BAD_MEMBER_TO_UPDATE, "Invalid document member location"));
        }
        if has_short_path(path, b"_id") {
            let text = "Forbidden update operation on '$._id' member";
            return Err(bad(ER_X_BAD_MEMBER_TO_UPDATE, text));
        }
        self.put(",").document_path(path)?;
        if item.operation != UpdateType::ItemRemove {
            return self.operation_value(item);
        }
        match item.value {
            None => Ok(()),
            Some(_) => {
                let text = "Unexpected value argument for ITEM_REMOVE operation";
                Err(bad(ER_X_BAD_UPDATE_DATA, text))
            }
        }
    }

    fn table_operations(&mut self, operations: &[UpdateOperation]) -> Result {
        let same = |a: &UpdateOperation, b: &UpdateOperation| {
            a.source.name.as_deref().unwrap_or_default() == b.source.name.as_deref().unwrap_or_default()
                && a.operation == b.operation
        };
        for (i, items) in operations.chunk_by(same).enumerate() {
            if i > 0 {
                self.put(",");
            }
            self.table_operation(items)?;
        }
        Ok(())
    }

    fn table_operation(&mut self, items: &[UpdateOperation]) -> Result {
        let wrong_column = || Err(bad(ER_X_BAD_COLUMN_TO_UPDATE, "Invalid column name to update"));
        let source = &items[0].source;
        let name = source.name.as_deref().unwrap_or_default();
        if source.schema_name.is_some() || source.table_name.is_some() || name.is_empty() {
            return wrong_column();
        }
        let operation = items[0].operation;
        let Some(function) = json_function(operation) else {
            if !source.document_path.is_empty() {
                return wrong_column();
            }
            return self.list(items, |gen_, item| {
                gen_.column(&item.source)?;
                gen_.put("=").expr(&item.value.clone().unwrap_or_default())
            });
        };
        let qb = self.qb.quote_identifier(name).put("=").put(function).put("(");
        qb.quote_identifier(name);
        for item in items {
            if !matches!(operation, UpdateType::ItemMerge | UpdateType::MergePatch) {
                if item.source.document_path.is_empty() {
                    return Err(bad(ER_X_BAD_MEMBER_TO_UPDATE, "Invalid member location"));
                }
                self.put(",").document_path(&item.source.document_path)?;
            }
            if operation != UpdateType::ItemRemove {
                self.operation_value(item)?;
            }
        }
        self.put(")");
        Ok(())
    }

    /// `View_statement_builder::build_common`
    pub fn view(&mut self, view: &CreateView) -> Result {
        if let Some(algorithm) = view.algorithm {
            self.put("ALGORITHM=").put(match algorithm {
                ViewAlgorithm::Undefined => "UNDEFINED ",
                ViewAlgorithm::Merge => "MERGE ",
                ViewAlgorithm::Temptable => "TEMPTABLE ",
            });
        }
        if let Some(definer) = view.definer.as_deref().filter(|definer| !definer.is_empty()) {
            self.put("DEFINER=");
            let mut parts = definer.splitn(2, |c| *c == b'@');
            self.qb.quote_string(parts.next().unwrap_or_default());
            if let Some(host) = parts.next() {
                self.put("@").qb.quote_string(host);
            }
            self.put(" ");
        }
        if let Some(security) = view.security {
            self.put(match security {
                ViewSqlSecurity::Definer => "SQL SECURITY DEFINER ",
                ViewSqlSecurity::Invoker => "SQL SECURITY INVOKER ",
            });
        }
        self.put("VIEW ").collection(&view.collection)?;
        if !view.column.is_empty() {
            self.put(" (").list(&view.column, |gen_, column| {
                gen_.qb.quote_identifier(column);
                Ok(())
            })?;
            self.put(")");
        }
        self.put(" AS ");
        let find = &view.stmt;
        let is_table = document_model_is_table(find.data_model);
        Generator::new(self.qb, &find.args, &find.collection, is_table).find(find)?;
        if let Some(check) = view.check {
            self.put(match check {
                ViewCheckOption::Cascaded => " WITH CASCADED CHECK OPTION",
                ViewCheckOption::Local => " WITH LOCAL CHECK OPTION",
            });
        }
        Ok(())
    }

    pub fn drop_view(&mut self, view: &DropView) -> Result {
        self.put("DROP VIEW ");
        if view.if_exists == Some(true) {
            self.put("IF EXISTS ");
        }
        self.collection(&view.collection)
    }
}

fn json_function(operation: UpdateType) -> Option<&'static str> {
    Some(match operation {
        UpdateType::Set => return None,
        UpdateType::ItemRemove => "JSON_REMOVE",
        UpdateType::ItemSet => "JSON_SET",
        UpdateType::ItemReplace => "JSON_REPLACE",
        UpdateType::ItemMerge => "JSON_MERGE_PRESERVE",
        UpdateType::ArrayInsert => "JSON_ARRAY_INSERT",
        UpdateType::ArrayAppend => "JSON_ARRAY_APPEND",
        UpdateType::MergePatch => "JSON_MERGE_PATCH",
    })
}

/// `Document_id_aggregator::generate_id`
pub struct DocumentIds<'a> {
    pub generator: &'a DocumentIdGenerator,
    pub made: &'a mut DocumentIdAggregator,
}

impl DocumentIds<'_> {
    pub fn next(&mut self) -> String {
        let id = self.generator.generate(&self.made.variables);
        if self.made.is_kept {
            self.made.ids.push(id.clone());
        }
        id
    }
}

#[test]
fn an_id_of_the_document_itself() {
    for (text, has_id) in [
        ("{\"_id\": 1}", true),
        ("{\"a\": {\"_id\": 1}}", false),
        ("{\"a\": \"_id\", \"b\": [\"_id\"]}", false),
        ("{\"a\": [{\"_id\": 2}], \"_id\": 1}", true),
        ("{}", false),
        // What is no JSON is left to the server.
        ("{\"a\": 1", true),
    ] {
        assert_eq!(is_id_in_json(text.as_bytes()), has_id, "{text}");
    }
}

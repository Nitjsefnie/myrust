// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/cache/storage_adapter.cc, sql/dd/impl/types/*_impl.cc (store_children, restore_children,
// drop_children), sql/dd/impl/tables/dd_properties.cc, sql/dd/impl/sdi.cc (store, drop).

//! The dictionary in its tables in `mysql.ibd`, and beside each table and tablespace its serialized form in its own file.
//!
//! What a session changes is written when it commits, in one transaction of the dictionary's own: the caller's transaction never touches
//! these tables.

use super::storage_adapter::*;
use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::raw_table::{Exchange, OpenTables};
use crate::sdi::{SdiContext, serialize};
use crate::tables::{TABLES, rows, rows::Part};
use crate::types::*;
use handler::{ExternalLock, Handlerton, Table as OpenTable, TableShare, ha_close_connection};
use parking_lot::{Mutex, RwLock};
use session::query_options::OPTION_NOT_AUTOCOMMIT;
use session::{InternalErrorHandler, Reported, Severity, SqlCondition, Thd, ThdShared, ThreadType};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// `Open_dictionary_tables_error_handler`: what cannot be stored is not the fault of one of the dictionary's tables.
struct OpenDictionaryTablesErrorHandler;

impl InternalErrorHandler for OpenDictionaryTablesErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if condition.mysql_errno == errors::ER_OPEN_AS_READONLY {
            let text = session::message(errors::ER_READ_ONLY_MODE, "eng", &[]);
            *condition = SqlCondition::new(errors::ER_READ_ONLY_MODE, Severity::Error, text);
        }
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

pub struct DictionaryTables {
    /// The objects of the dictionary's own tables while these are made or not yet read: `Object_registry` of the storage
    /// adapter, the "core" one.
    core: Mutex<Option<Vec<Object>>>,
    /// The tables of `TABLES`
    shares: RwLock<Vec<Arc<TableShare>>>,
    schemas: RwLock<HashMap<ObjectId, String>>,
    views: RwLock<HashSet<ObjectId>>,
    tablespaces: RwLock<HashMap<ObjectId, Arc<Tablespace>>>,
    engine: Arc<dyn Handlerton>,
}

impl SdiContext for DictionaryTables {
    fn tablespace_name(&self, id: ObjectId) -> Option<String> {
        self.tablespaces.read().get(&id).map(|t| t.name.clone())
    }
    fn tablespace_id(&self, name: &str) -> Option<ObjectId> {
        let all = self.tablespaces.read();
        all.iter().find(|(_, t)| t.name == name).map(|(id, _)| *id)
    }
}

/// `Sdi_type`
const SDI_TYPE_TABLE: u32 = 1;
const SDI_TYPE_TABLESPACE: u32 = 2;

/// `Entry` of a row of `tables`
fn table_entry(e: &mut EntryRow, x: &mut Exchange) {
    x.id("id", &mut e.id);
    x.number("schema_id", &mut e.schema_id);
    x.text("name", &mut e.name);
    x.enumeration("type", &mut e.type_);
    x.text("engine", &mut e.engine);
    x.skip(4);
    x.enumeration("hidden", &mut e.hidden);
    x.skip(2);
    x.ref_id("se_private_id", &mut e.se_private_id);
    x.ref_id("tablespace_id", &mut e.tablespace_id);
    x.rest();
}

fn definer(definer: &mut String, x: &mut Exchange) {
    x.seek("definer");
    x.text("definer", definer);
    x.rest();
}

fn view_definer(definer: &mut String, x: &mut Exchange) {
    x.seek("view_definer");
    x.text_or_null("view_definer", definer);
    x.rest();
}

#[derive(Default)]
struct EntryRow {
    id: ObjectId,
    schema_id: ObjectId,
    name: String,
    type_: EnumTableType,
    engine: String,
    hidden: TableHidden,
    se_private_id: ObjectId,
    tablespace_id: ObjectId,
}

fn has_elements(c: &Column) -> bool {
    matches!(c.type_, EnumColumnTypes::Enum | EnumColumnTypes::Set)
}

/// The rows of parts of `parent`, each with the number that it gets.
fn insert_parts<T: Clone + Default>(
    o: &mut OpenTables,
    table: &str,
    columns: fn(&mut Part<T>, &mut Exchange),
    parent: ObjectId,
    parts: impl Iterator<Item = (T, ObjectId)>,
) -> Result<Vec<ObjectId>, Reported> {
    let mut ids = Vec::new();
    for (object, other) in parts {
        let mut row = Part {
            id: INVALID_OBJECT_ID,
            parent,
            object,
            other,
        };
        ids.push(o.insert(table, &mut |x| columns(&mut row, x))?);
    }
    Ok(ids)
}

/// `Collection::store_items` for the columns of a table or a view
fn insert_columns(o: &mut OpenTables, id: ObjectId, columns: &[Column]) -> Result<Vec<ObjectId>, Reported> {
    let rows = columns.iter().map(|c| (c.clone(), 0));
    let ids = insert_parts(o, "columns", rows::columns, id, rows)?;
    for (c, &id) in columns.iter().zip(&ids) {
        let elements = c.elements.iter().map(|e| (e.clone(), 0));
        insert_parts(o, "column_type_elements", rows::column_type_elements, id, elements)?;
    }
    Ok(ids)
}

fn insert_partitions(
    o: &mut OpenTables,
    table: ObjectId,
    parent: ObjectId,
    partitions: &[Partition],
    indexes: &[ObjectId],
) -> Result<(), Reported> {
    for p in partitions {
        let row = Partition {
            parent_partition_id: parent,
            ..p.clone()
        };
        let one = std::iter::once((row, 0));
        let id = insert_parts(o, "table_partitions", rows::table_partitions, table, one)?[0];
        let values = p.values.iter().map(|v| (v.clone(), 0));
        insert_parts(o, "table_partition_values", rows::table_partition_values, id, values)?;
        let of_indexes = p.indexes.iter().map(|i| (i.clone(), indexes[i.index_opx as usize]));
        insert_parts(o, "index_partitions", rows::index_partitions, id, of_indexes)?;
        insert_partitions(o, table, id, &p.subpartitions, indexes)?;
    }
    Ok(())
}

fn insert_table(o: &mut OpenTables, t: &Table) -> Result<(), Reported> {
    let mut row = t.clone();
    o.insert("tables", &mut |x| rows::table(&mut row, x))?;
    let columns = insert_columns(o, t.id, &t.columns)?;
    let indexes = t.indexes.iter().map(|i| (i.clone(), 0));
    let indexes = insert_parts(o, "indexes", rows::indexes, t.id, indexes)?;
    for (i, &id) in t.indexes.iter().zip(&indexes) {
        let elements = i.elements.iter().map(|e| (e.clone(), columns[e.column_opx as usize]));
        insert_parts(o, "index_column_usage", rows::index_column_usage, id, elements)?;
    }
    let keys = t.foreign_keys.iter().map(|f| (f.clone(), t.schema_id));
    let keys = insert_parts(o, "foreign_keys", rows::foreign_keys, t.id, keys)?;
    for (f, &id) in t.foreign_keys.iter().zip(&keys) {
        let elements = f.elements.iter().map(|e| (e.clone(), columns[e.column_opx as usize]));
        insert_parts(
            o,
            "foreign_key_column_usage",
            rows::foreign_key_column_usage,
            id,
            elements,
        )?;
    }
    insert_partitions(o, t.id, INVALID_OBJECT_ID, &t.partitions, &indexes)?;
    let triggers = t.triggers.iter().map(|g| (g.clone(), t.schema_id));
    insert_parts(o, "triggers", rows::triggers, t.id, triggers)?;
    let checks = t.check_constraints.iter().map(|c| (c.clone(), t.schema_id));
    insert_parts(o, "check_constraints", rows::check_constraints, t.id, checks)?;
    Ok(())
}

fn insert(o: &mut OpenTables, object: &Object) -> Result<(), Reported> {
    match object {
        Object::Schema(s) => {
            let mut row = (**s).clone();
            o.insert("schemata", &mut |x| rows::schemata(&mut row, x))?;
        }
        Object::Table(t) => insert_table(o, t)?,
        Object::View(v) => {
            let mut row = (**v).clone();
            o.insert("tables", &mut |x| rows::view(&mut row, x))?;
            insert_columns(o, v.id, &v.columns)?;
            let tables = v.tables.iter().map(|t| (t.clone(), 0));
            insert_parts(o, "view_table_usage", rows::view_table_usage, v.id, tables)?;
            let routines = v.routines.iter().map(|r| (r.clone(), 0));
            insert_parts(o, "view_routine_usage", rows::view_routine_usage, v.id, routines)?;
        }
        Object::Tablespace(t) => {
            let mut row = (**t).clone();
            o.insert("tablespaces", &mut |x| rows::tablespaces(&mut row, x))?;
            let files = t.files.iter().map(|f| (f.clone(), 0));
            insert_parts(o, "tablespace_files", rows::tablespace_files, t.id, files)?;
        }
        Object::Routine(r) => {
            let mut row = (**r).clone();
            o.insert("routines", &mut |x| rows::routines(&mut row, x))?;
            let parameters = r.parameters.iter().map(|p| (p.clone(), 0));
            let ids = insert_parts(o, "parameters", rows::parameters, r.id, parameters)?;
            for (p, &id) in r.parameters.iter().zip(&ids) {
                let elements = p.elements.iter().map(|e| (e.clone(), 0));
                insert_parts(
                    o,
                    "parameter_type_elements",
                    rows::parameter_type_elements,
                    id,
                    elements,
                )?;
            }
        }
        Object::Event(e) => {
            let mut row = (**e).clone();
            o.insert("events", &mut |x| rows::events(&mut row, x))?;
        }
    }
    Ok(())
}

/// `drop`, with the children first; nothing where there is no such object
fn delete(o: &mut OpenTables, kind: Kind, id: ObjectId) -> Result<(), Reported> {
    match kind {
        Kind::Schema => o.delete("schemata", "id", id),
        Kind::Event => o.delete("events", "id", id),
        Kind::Tablespace => {
            o.delete("tablespace_files", "tablespace_id", id)?;
            o.delete("tablespaces", "id", id)
        }
        Kind::Routine => {
            for p in o.read("parameters", "routine_id", id, rows::parameters)? {
                o.delete("parameter_type_elements", "parameter_id", p.id)?;
            }
            o.delete("parameters", "routine_id", id)?;
            o.delete("routines", "id", id)
        }
        Kind::AbstractTable => {
            o.delete("view_routine_usage", "view_id", id)?;
            o.delete("view_table_usage", "view_id", id)?;
            o.delete("check_constraints", "table_id", id)?;
            o.delete("triggers", "table_id", id)?;
            for p in o.read("table_partitions", "table_id", id, rows::table_partitions)? {
                o.delete("index_partitions", "partition_id", p.id)?;
                o.delete("table_partition_values", "partition_id", p.id)?;
            }
            o.delete("table_partitions", "table_id", id)?;
            for f in o.read("foreign_keys", "table_id", id, rows::foreign_keys)? {
                o.delete("foreign_key_column_usage", "foreign_key_id", f.id)?;
            }
            o.delete("foreign_keys", "table_id", id)?;
            for i in o.read("indexes", "table_id", id, rows::indexes)? {
                o.delete("index_column_usage", "index_id", i.id)?;
            }
            o.delete("indexes", "table_id", id)?;
            for c in o.read("columns", "table_id", id, rows::columns)? {
                if has_elements(&c.object) {
                    o.delete("column_type_elements", "column_id", c.id)?;
                }
            }
            o.delete("columns", "table_id", id)?;
            o.delete("tables", "id", id)
        }
    }
}

fn objects<T>(parts: Vec<Part<T>>) -> Vec<T> {
    parts.into_iter().map(|p| p.object).collect()
}

/// The place of the column or index with this number
fn place<T>(parts: &[Part<T>], id: ObjectId) -> u32 {
    parts.iter().position(|p| p.id == id).map_or(u32::MAX, |i| i as u32)
}

fn read_columns(o: &mut OpenTables, id: ObjectId) -> Result<Vec<Part<Column>>, Reported> {
    let mut columns = o.read("columns", "table_id", id, rows::columns)?;
    columns.sort_by_key(|c| c.object.ordinal_position);
    for c in columns.iter_mut().filter(|c| has_elements(&c.object)) {
        c.object.elements = objects(o.read("column_type_elements", "column_id", c.id, rows::column_type_elements)?);
    }
    Ok(columns)
}

fn read_partitions(
    o: &mut OpenTables,
    all: &[Part<Partition>],
    parent: ObjectId,
    indexes: &[Part<Index>],
) -> Result<Vec<Partition>, Reported> {
    let mut found = Vec::new();
    for p in all.iter().filter(|p| p.object.parent_partition_id == parent) {
        let mut partition = p.object.clone();
        partition.values = objects(o.read(
            "table_partition_values",
            "partition_id",
            p.id,
            rows::table_partition_values,
        )?);
        let mut of_indexes = o.read("index_partitions", "partition_id", p.id, rows::index_partitions)?;
        for i in &mut of_indexes {
            i.object.index_opx = place(indexes, i.other);
        }
        of_indexes.sort_by_key(|i| i.object.index_opx);
        partition.indexes = objects(of_indexes);
        partition.subpartitions = read_partitions(o, all, p.id, indexes)?;
        found.push(partition);
    }
    found.sort_by_key(|p| p.number);
    Ok(found)
}

fn read_table(o: &mut OpenTables, id: ObjectId) -> Result<Option<Table>, Reported> {
    let Some(mut t) = o.read("tables", "id", id, rows::table)?.pop() else {
        return Ok(None);
    };
    let columns = read_columns(o, id)?;
    let mut indexes = o.read("indexes", "table_id", id, rows::indexes)?;
    indexes.sort_by_key(|i| i.object.ordinal_position);
    for i in &mut indexes {
        let mut elements = o.read("index_column_usage", "index_id", i.id, rows::index_column_usage)?;
        for e in &mut elements {
            e.object.column_opx = place(&columns, e.other);
        }
        i.object.elements = objects(elements);
    }
    let mut keys = o.read("foreign_keys", "table_id", id, rows::foreign_keys)?;
    for f in &mut keys {
        let table = "foreign_key_column_usage";
        let mut elements = o.read(table, "foreign_key_id", f.id, rows::foreign_key_column_usage)?;
        for e in &mut elements {
            e.object.column_opx = place(&columns, e.other);
        }
        f.object.elements = objects(elements);
    }
    let partitions = o.read("table_partitions", "table_id", id, rows::table_partitions)?;
    t.partitions = read_partitions(o, &partitions, INVALID_OBJECT_ID, &indexes)?;
    t.triggers = objects(o.read("triggers", "table_id", id, rows::triggers)?);
    t.triggers
        .sort_by_key(|g| (g.event_type, g.action_timing, g.action_order));
    t.check_constraints = objects(o.read("check_constraints", "table_id", id, rows::check_constraints)?);
    t.foreign_keys = objects(keys);
    t.columns = objects(columns);
    t.indexes = objects(indexes);
    t.sort_constraints();
    Ok(Some(t))
}

fn read_view(o: &mut OpenTables, id: ObjectId) -> Result<Option<View>, Reported> {
    let Some(mut v) = o.read("tables", "id", id, rows::view)?.pop() else {
        return Ok(None);
    };
    v.columns = objects(read_columns(o, id)?);
    v.tables = objects(o.read("view_table_usage", "view_id", id, rows::view_table_usage)?);
    v.routines = objects(o.read("view_routine_usage", "view_id", id, rows::view_routine_usage)?);
    Ok(Some(v))
}

fn read_tablespace(o: &mut OpenTables, id: ObjectId) -> Result<Option<Tablespace>, Reported> {
    let Some(mut t) = o.read("tablespaces", "id", id, rows::tablespaces)?.pop() else {
        return Ok(None);
    };
    t.files = objects(o.read("tablespace_files", "tablespace_id", id, rows::tablespace_files)?);
    Ok(Some(t))
}

fn read_routine(o: &mut OpenTables, id: ObjectId) -> Result<Option<Routine>, Reported> {
    let Some(mut r) = o.read("routines", "id", id, rows::routines)?.pop() else {
        return Ok(None);
    };
    let mut parameters = o.read("parameters", "routine_id", id, rows::parameters)?;
    parameters.sort_by_key(|p| p.object.ordinal_position);
    for p in &mut parameters {
        p.object.elements = objects(o.read(
            "parameter_type_elements",
            "parameter_id",
            p.id,
            rows::parameter_type_elements,
        )?);
    }
    r.parameters = objects(parameters);
    Ok(Some(r))
}

impl DictionaryTables {
    /// Before the tables are there: what is stored stays in memory until `tables_are_there`.
    pub fn new(engine: Arc<dyn Handlerton>) -> DictionaryTables {
        DictionaryTables {
            core: Mutex::new(Some(Vec::new())),
            shares: RwLock::default(),
            schemas: RwLock::default(),
            views: RwLock::default(),
            tablespaces: RwLock::default(),
            engine,
        }
    }

    /// The tables can be used from now on. Gives the objects that were kept in memory, in the order in which they came.
    pub fn tables_are_there(&self, shares: Vec<Arc<TableShare>>) -> Vec<Object> {
        assert_eq!(shares.len(), TABLES.len());
        *self.shares.write() = shares;
        self.core.lock().take().unwrap_or_default()
    }

    /// Whether the engine takes changes; before the tables are there nobody asks it.
    pub(super) fn can_be_changed(&self) -> bool {
        self.core.lock().is_some() || !self.engine.is_high_level_read_only()
    }

    /// Runs `f` in a transaction of its own. An error of it is told as the storage's.
    pub fn with_tables<T>(
        &self,
        lock: ExternalLock,
        f: impl FnOnce(&mut OpenTables) -> Result<T, Reported>,
    ) -> Result<T, StorageError> {
        self.in_transaction(lock, None, f).map(|(value, _)| value)
    }

    /// With `xid` the transaction is prepared under this number, and not at its end.
    fn in_transaction<T>(
        &self,
        lock: ExternalLock,
        xid: Option<u64>,
        f: impl FnOnce(&mut OpenTables) -> Result<T, Reported>,
    ) -> Result<(T, Option<Prepared>), StorageError> {
        let thread_id = error_log::thread_id();
        let mut thd = Box::new(Thd::from_shared(Arc::new(ThdShared::new_system(thread_id))));
        thd.query_id = xid.unwrap_or(thd.query_id);
        thd.system_thread = ThreadType::Background;
        thd.variables.option_bits |= OPTION_NOT_AUTOCOMMIT;
        thd.variables.sql_mode = 0;
        thd.variables.time_zone = Some(session::Str::Static("+00:00"));
        // ISO_READ_COMMITTED
        thd.tx_isolation = 1;
        let shares = self.shares.read().clone();
        let open = |thd: &mut Thd, n: usize| OpenTable::open(thd, shares[n].clone(), 0).map(Box::new);
        let mut tables = OpenTables {
            thd: &mut thd,
            tables: TABLES.iter().map(|_| None).collect(),
            lock,
            open: &open,
        };
        let result = f(&mut tables);
        match tables.end(result, xid.is_some()) {
            Ok(value) if xid.is_some() => Ok((value, Some(Prepared(thd)))),
            result => {
                let result = result.map_err(|_| ());
                ha_close_connection(&mut thd);
                result
                    .map(|value| (value, None))
                    .map_err(|()| StorageError::Tables(thd.raised()))
            }
        }
    }

    /// `DD_properties`: the one row, which every version can read
    pub fn properties(&self) -> Result<Properties, StorageError> {
        let all = self.with_tables(ExternalLock::Read, |o| o.scan("dd_properties", rows::dd_properties))?;
        Ok(all.into_iter().next().unwrap_or_default())
    }

    pub fn set_properties(&self, properties: &Properties) -> Result<(), StorageError> {
        let mut row = properties.clone();
        self.with_tables(ExternalLock::Write, |o| {
            o.replace_all("dd_properties", &mut |x| rows::dd_properties(&mut row, x))
        })
    }

    /// `sdi::store`
    fn store_sdi(&self, o: &mut OpenTables, object: &Object) -> Result<(), Reported> {
        let (space, type_, id, text) = match object {
            Object::Table(t) if t.engine == self.engine.name() => {
                let Some(space) = self.tablespaces.read().get(&t.first_tablespace_id()).cloned() else {
                    return Ok(());
                };
                (space, SDI_TYPE_TABLE, t.id, serialize("Table", &**t, self))
            }
            // `flush_meta_data` stores none for it, and nothing changes it later.
            Object::Tablespace(t) if t.name == "innodb_system" => return Ok(()),
            Object::Tablespace(t) => {
                let text = serialize("Tablespace", &**t, self);
                (t.clone(), SDI_TYPE_TABLESPACE, t.id, text)
            }
            _ => return Ok(()),
        };
        self.sdi_set(o, &space, (type_, id), Some(&text))
    }

    fn sdi_set(
        &self,
        o: &mut OpenTables,
        space: &Tablespace,
        key: (u32, u64),
        text: Option<&[u8]>,
    ) -> Result<(), Reported> {
        self.engine.sdi_set(o.thd, space, key, text).map_err(|_| {
            let what = if text.is_some() { "store" } else { "delete" };
            let name = key.1.to_string();
            let args = [what.into(), "mysql".into(), (&name).into(), (&space.name).into()];
            o.thd.my_error(errors::ER_SDI_OPERATION_FAILED, &args)
        })
    }

    /// `sdi::drop`, and `drop_all_for_table` after EXCHANGE PARTITION: the text stays only where `changes` leave it. A tablespace
    /// that they drop takes it along.
    fn drop_sdi(&self, o: &mut OpenTables, id: ObjectId, changes: &[Change]) -> Result<(), Reported> {
        let Some(space) = read_table(o, id)?.map(|t| t.first_tablespace_id()) else {
            return Ok(());
        };
        let keeps = |c: &Change| match c {
            Change::Store(Object::Table(t)) => t.id == id && t.first_tablespace_id() == space,
            Change::Drop(Kind::Tablespace, dropped) => *dropped == space,
            _ => false,
        };
        if changes.iter().any(keeps) {
            return Ok(());
        }
        let space = self.tablespaces.read().get(&space).cloned();
        space.map_or(Ok(()), |s| self.sdi_set(o, &s, (SDI_TYPE_TABLE, id), None))
    }

    fn note(&self, change: &Change) {
        match change {
            Change::Store(Object::Schema(s)) => drop(self.schemas.write().insert(s.id, s.name.clone())),
            Change::Store(Object::View(v)) => drop(self.views.write().insert(v.id)),
            Change::Store(Object::Tablespace(t)) => drop(self.tablespaces.write().insert(t.id, t.clone())),
            Change::Drop(Kind::Schema, id) => drop(self.schemas.write().remove(id)),
            Change::Drop(Kind::AbstractTable, id) => drop(self.views.write().remove(id)),
            Change::Drop(Kind::Tablespace, id) => drop(self.tablespaces.write().remove(id)),
            _ => {}
        }
    }

    fn schema_name(&self, id: ObjectId) -> String {
        self.schemas.read().get(&id).cloned().unwrap_or_default()
    }
}

impl StorageAdapter for Arc<DictionaryTables> {
    fn tables(&self) -> Option<&DictionaryTables> {
        Some(self)
    }

    fn entries(&self) -> Result<Vec<(Kind, Entry)>, StorageError> {
        if self.core.lock().is_some() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        self.with_tables(ExternalLock::Read, |o| {
            for s in o.scan("schemata", rows::schemata)? {
                found.push((Kind::Schema, Object::Schema(Arc::new(s))));
            }
            for t in o.scan("tablespaces", rows::tablespaces)? {
                let whole = read_tablespace(o, t.id)?.unwrap_or(t);
                found.push((Kind::Tablespace, Object::Tablespace(Arc::new(whole))));
            }
            for r in o.scan("routines", rows::routines)? {
                found.push((Kind::Routine, Object::Routine(Arc::new(r))));
            }
            for e in o.scan("events", rows::events)? {
                found.push((Kind::Event, Object::Event(Arc::new(e))));
            }
            Ok(())
        })?;
        for (_, object) in &found {
            self.note(&Change::Store(object.clone()));
        }
        let mut entries: Vec<(Kind, Entry)> = found.iter().map(|(kind, o)| (*kind, Entry::of(o))).collect();
        self.with_tables(ExternalLock::Read, |o| {
            let mut references: HashMap<ObjectId, Vec<(String, String)>> = HashMap::new();
            for f in o.scan("foreign_keys", rows::foreign_keys)? {
                let to = (f.object.referenced_table_schema_name, f.object.referenced_table_name);
                references.entry(f.parent).or_default().push(to);
            }
            let mut partitions: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
            for p in o.scan("table_partitions", rows::table_partitions)? {
                partitions.entry(p.parent).or_default().push(p.object.se_private_id);
            }
            for t in o.scan("tables", table_entry)? {
                let is_view = t.type_ != EnumTableType::BaseTable;
                if is_view {
                    self.views.write().insert(t.id);
                }
                let entry = Entry {
                    id: t.id,
                    name: t.name,
                    schema_id: t.schema_id,
                    routine_type: None,
                    is_view,
                    hidden: t.hidden,
                    engine: t.engine,
                    se_private_id: t.se_private_id,
                    partition_ids: partitions.remove(&t.id).unwrap_or_default(),
                    tablespace_id: t.tablespace_id,
                    references: references.remove(&t.id).unwrap_or_default(),
                };
                entries.push((Kind::AbstractTable, entry));
            }
            Ok(())
        })?;
        Ok(entries)
    }

    fn is_user_definer(&self, of: &str) -> Result<[bool; 4], StorageError> {
        self.with_tables(ExternalLock::Read, |o| {
            let mut found = [false; 4];
            let tables = [
                ("events", definer as fn(&mut String, &mut Exchange)),
                ("tables", view_definer),
                ("routines", definer),
                ("triggers", definer),
            ];
            for (found, (table, row)) in found.iter_mut().zip(tables) {
                *found = o.scan(table, row)?.iter().any(|d| d == of);
            }
            Ok(found)
        })
    }

    fn read(&self, kind: Kind, id: ObjectId) -> Result<Object, StorageError> {
        if let Some(core) = &*self.core.lock() {
            let found = core.iter().find(|o| (o.kind(), o.id()) == (kind, id));
            return Ok(found.expect("it was stored").clone());
        }
        let is_view = self.views.read().contains(&id);
        let found = self.with_tables(ExternalLock::Read, |o| {
            Ok(match kind {
                Kind::Schema => {
                    let found = o.read("schemata", "id", id, rows::schemata)?.pop();
                    found.map(|s| Object::Schema(Arc::new(s)))
                }
                Kind::AbstractTable if is_view => read_view(o, id)?.map(|mut v| {
                    v.schema_ref = self.schema_name(v.schema_id);
                    Object::View(Arc::new(v))
                }),
                Kind::AbstractTable => read_table(o, id)?.map(|mut t| {
                    t.schema_ref = self.schema_name(t.schema_id);
                    Object::Table(Arc::new(t))
                }),
                Kind::Tablespace => read_tablespace(o, id)?.map(|t| Object::Tablespace(Arc::new(t))),
                Kind::Routine => read_routine(o, id)?.map(|mut r| {
                    r.schema_ref = self.schema_name(r.schema_id);
                    Object::Routine(Arc::new(r))
                }),
                Kind::Event => {
                    let found = o.read("events", "id", id, rows::events)?.pop();
                    found.map(|mut e| {
                        e.schema_ref = self.schema_name(e.schema_id);
                        Object::Event(Arc::new(e))
                    })
                }
            })
        })?;
        found.ok_or_else(|| {
            let text = format!("The dictionary has no {kind:?} with the number {id}.");
            StorageError::of_tables(errors::ER_UNKNOWN_ERROR, text.into_bytes())
        })
    }

    fn commit(&self, changes: &[Change], of: u32, xid: Option<u64>) -> Result<Option<Prepared>, StorageError> {
        if let Some(core) = &mut *self.core.lock() {
            for change in changes {
                let target = change.target();
                let place = core.iter().position(|o| (o.kind(), o.id()) == target);
                match (change, place) {
                    (Change::Store(object), Some(i)) => core[i] = object.clone(),
                    (Change::Store(object), None) => core.push(object.clone()),
                    (Change::Drop(..), Some(i)) => drop(core.remove(i)),
                    (Change::Drop(..), None) => {}
                }
                self.note(change);
            }
            return Ok(None);
        }
        // The text of a table names its tablespace, which may come with it.
        let is_space = |c: &&Change| matches!(c, Change::Store(Object::Tablespace(_)));
        changes.iter().filter(is_space).for_each(|c| self.note(c));
        let ((), prepared) = self.in_transaction(ExternalLock::Write, xid, |o| {
            for change in changes {
                let (kind, id) = change.target();
                // `update` changes the rows, here they go and come: only an object that is dropped is asked for as such.
                let stores = matches!(change, Change::Store(_));
                if stores {
                    o.thd.push_internal_handler(Box::new(OpenDictionaryTablesErrorHandler));
                }
                // A view lies in no tablespace.
                if kind == Kind::AbstractTable && !self.views.read().contains(&id) {
                    self.drop_sdi(o, id, changes)?;
                }
                delete(o, kind, id)?;
                if stores {
                    o.thd.pop_internal_handler();
                }
            }
            // Only now: a name may go from one object to another.
            o.thd.push_internal_handler(Box::new(OpenDictionaryTablesErrorHandler));
            for change in changes {
                if let Change::Store(object) = change {
                    insert(o, object)?;
                }
            }
            o.thd.pop_internal_handler();
            changes.iter().try_for_each(|change| match change {
                Change::Store(object) => self.store_sdi(o, object),
                Change::Drop(..) => Ok(()),
            })?;
            let engine = self.engine.ddl_commits(o.thd, of);
            engine.map_err(|e| o.thd.my_error(errors::ER_GET_ERRNO, &[e.0.into(), (&e.text()).into()]))
        })?;
        changes.iter().for_each(|c| self.note(c));
        Ok(prepared)
    }

    fn forget(&self, kind: Kind, id: ObjectId) {
        self.note(&Change::Drop(kind, id));
    }
}

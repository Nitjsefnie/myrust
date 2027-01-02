// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/cache/storage_adapter.h, sql/dd/cache/object_registry.h.

//! What the caches need of the storage: the tables of `mysql.ibd` ([`super::DictionaryTables`]), or a file for each object
//! ([`super::SdiFiles`]), which serves tests without InnoDB.

use crate::object_id::ObjectId;
use crate::sdi::SdiError;
use crate::types::*;
use handler::{ha_close_connection, ha_commit_low, ha_rollback_low};
use session::{Severity, SqlCondition, Thd};
use std::path::PathBuf;
use std::sync::Arc;

/// The kinds of objects, each with its own numbers. A table and a view share numbers and names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Schema,
    AbstractTable,
    Tablespace,
    Routine,
    Event,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Tablespace,
        Kind::Schema,
        Kind::AbstractTable,
        Kind::Routine,
        Kind::Event,
    ];
}

/// `Abstract_table`
#[derive(Clone, Debug)]
pub enum AbstractTable {
    Table(Arc<Table>),
    View(Arc<View>),
}

/// Any object of the dictionary, shared by all that read it.
#[derive(Clone, Debug)]
pub enum Object {
    Schema(Arc<Schema>),
    Table(Arc<Table>),
    View(Arc<View>),
    Tablespace(Arc<Tablespace>),
    Routine(Arc<Routine>),
    Event(Arc<Event>),
}

macro_rules! of_object {
    ($object:expr, $o:ident => $e:expr) => {
        match $object {
            Object::Schema($o) => $e,
            Object::Table($o) => $e,
            Object::View($o) => $e,
            Object::Tablespace($o) => $e,
            Object::Routine($o) => $e,
            Object::Event($o) => $e,
        }
    };
}

impl Object {
    pub fn kind(&self) -> Kind {
        match self {
            Object::Schema(_) => Kind::Schema,
            Object::Table(_) | Object::View(_) => Kind::AbstractTable,
            Object::Tablespace(_) => Kind::Tablespace,
            Object::Routine(_) => Kind::Routine,
            Object::Event(_) => Kind::Event,
        }
    }

    pub fn id(&self) -> ObjectId {
        of_object!(self, o => o.id)
    }

    pub fn name(&self) -> &str {
        of_object!(self, o => &o.name)
    }

    /// The schema it is in; 0 for what is in none.
    pub fn schema_id(&self) -> ObjectId {
        match self {
            Object::Schema(_) | Object::Tablespace(_) => 0,
            Object::Table(o) => o.schema_id,
            Object::View(o) => o.schema_id,
            Object::Routine(o) => o.schema_id,
            Object::Event(o) => o.schema_id,
        }
    }

    pub(crate) fn set_id(&mut self, id: ObjectId) {
        of_object!(self, o => Arc::make_mut(o).id = id)
    }
}

/// `Object_key`: how an object is found by its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NameKey {
    pub kind: Kind,
    pub schema_id: ObjectId,
    /// A function, a procedure and a library may have the same name.
    pub routine_type: Option<EnumRoutineType>,
    /// As it is compared: `name_for_key`.
    pub name: Vec<u8>,
}

/// What of an object is known without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: ObjectId,
    pub name: String,
    pub schema_id: ObjectId,
    pub routine_type: Option<EnumRoutineType>,
    pub is_view: bool,
    pub hidden: TableHidden,
    pub engine: String,
    pub se_private_id: ObjectId,
    /// The same of its partitions and their parts
    pub partition_ids: Vec<ObjectId>,
    /// The tablespace that the table names
    pub tablespace_id: ObjectId,
    /// The schemas and tables that the foreign keys name, or those that a view reads.
    pub references: Vec<(String, String)>,
}

impl Entry {
    pub fn of(object: &Object) -> Entry {
        let mut entry = Entry {
            id: object.id(),
            name: object.name().into(),
            schema_id: object.schema_id(),
            routine_type: None,
            is_view: matches!(object, Object::View(_)),
            hidden: TableHidden::Visible,
            engine: String::new(),
            se_private_id: crate::INVALID_OBJECT_ID,
            partition_ids: Vec::new(),
            tablespace_id: crate::INVALID_OBJECT_ID,
            references: Vec::new(),
        };
        match object {
            Object::Table(t) => {
                entry.hidden = t.hidden;
                entry.engine.clone_from(&t.engine);
                entry.se_private_id = t.se_private_id;
                entry.tablespace_id = t.tablespace_id.0;
                let all = t
                    .partitions
                    .iter()
                    .flat_map(|p| std::iter::once(p).chain(&p.subpartitions));
                entry.partition_ids = all.map(|p| p.se_private_id).collect();
                let parent = |f: &ForeignKey| (f.referenced_table_schema_name.clone(), f.referenced_table_name.clone());
                entry.references = t.foreign_keys.iter().map(parent).collect();
            }
            Object::View(v) => {
                let table = |t: &ViewTable| (t.table_schema.clone(), t.table_name.clone());
                entry.hidden = v.hidden;
                entry.references = v.tables.iter().map(table).collect();
            }
            Object::Routine(r) => entry.routine_type = Some(r.routine_type),
            _ => {}
        }
        entry
    }
}

/// One change of a transaction.
#[derive(Clone, Debug)]
pub enum Change {
    /// The object is new or replaces the one with its number.
    Store(Object),
    Drop(Kind, ObjectId),
}

impl Change {
    pub fn target(&self) -> (Kind, ObjectId) {
        match self {
            Change::Store(object) => (object.kind(), object.id()),
            Change::Drop(kind, id) => (*kind, *id),
        }
    }
}

#[derive(Debug)]
pub enum StorageError {
    /// The file, what was done to it, and why it failed.
    Read(PathBuf, std::io::Error),
    Write(PathBuf, std::io::Error),
    /// It is not one of ours, or is damaged.
    Invalid(PathBuf, SdiError),
    /// What the tables have raised, the error last.
    Tables(Vec<SqlCondition>),
}

impl StorageError {
    /// An error of the tables that they have not raised themselves
    pub(crate) fn of_tables(code: u32, text: Vec<u8>) -> StorageError {
        StorageError::Tables(vec![SqlCondition::new(code, Severity::Error, text)])
    }
}

/// The transaction of the dictionary's tables, which is prepared
pub struct Prepared(pub(crate) Box<Thd>);

impl Prepared {
    pub(crate) fn end(mut self, commits: bool) -> Result<(), StorageError> {
        let thd = &mut *self.0;
        let ended = match commits {
            true => ha_commit_low(thd, true),
            false => ha_rollback_low(thd, true),
        };
        ha_close_connection(thd);
        ended.map_err(|_| StorageError::Tables(thd.raised()))
    }
}

/// `Storage_adapter`
pub trait StorageAdapter: Send + Sync {
    /// All objects, at the start.
    fn entries(&self) -> Result<Vec<(Kind, Entry)>, StorageError>;
    /// `get`: one object, which `entries` has named or `commit` has stored.
    fn read(&self, kind: Kind, id: ObjectId) -> Result<Object, StorageError>;
    /// All of the changes of a session, whose number is `of`, or, after a crash or an error, none. With `xid` the storage may leave the end to the
    /// caller: after a crash the binary log decides by this number.
    fn commit(&self, changes: &[Change], of: u32, xid: Option<u64>) -> Result<Option<Prepared>, StorageError>;
    /// The object was not there before, and its transaction is rolled back.
    fn forget(&self, _kind: Kind, _id: ObjectId) {}
    /// `is_user_definer`: whether `USER@HOST` is the definer of an event, a view, a stored program, a trigger.
    fn is_user_definer(&self, _definer: &str) -> Result<[bool; 4], StorageError> {
        Ok([false; 4])
    }
    fn tables(&self) -> Option<&super::DictionaryTables> {
        None
    }
}

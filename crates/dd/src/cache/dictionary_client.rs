// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/cache/dictionary_client.cc.

//! What a session does with the dictionary. It sees the committed objects, and its own changes before they are; those
//! end with `commit_modified_objects` or `rollback_modified_objects`, which the owner of the transaction calls.
//!
//! An object that a session has got does not change: to change one, clone it (`acquire_for_modification`), and give the
//! copy to `update`. The caller holds the lock on the name (MDL), as in MySQL.

use super::dictionary::*;
use super::storage_adapter::*;
use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::types::*;
use errors::*;
use handler::ha_post_ddl;
use session::{Reported, Severity, Slot, Thd};
use std::sync::Arc;

/// The changes of a session that are not committed (`m_registry_uncommitted`, `m_registry_dropped`), one for each object.
#[derive(Default)]
pub struct DictionaryClient {
    uncommitted: Vec<Change>,
    prepared: Option<PreparedChanges>,
}

/// What `prepare_modified_objects` has left to be committed
struct PreparedChanges {
    transaction: Prepared,
    objects: Vec<(Kind, ObjectId)>,
    /// None of them was there before.
    all_new: bool,
}

impl Slot for DictionaryClient {}

/// Tells the session why the storage failed.
pub(crate) fn report(thd: &mut Thd, error: StorageError) -> Reported {
    let (code, path, e) = match error {
        StorageError::Read(path, e) => (ER_ERROR_ON_READ, path, e),
        StorageError::Write(path, e) => (ER_ERROR_ON_WRITE, path, e),
        StorageError::Invalid(path, reason) => {
            let text = format!("{}: {reason:?}", path.display());
            return thd.my_error(ER_INVALID_JSON_DATA, &["deserialize()".into(), (&text).into()]);
        }
        StorageError::Tables(raised) => return thd.raise_all(raised),
    };
    let path = path.display().to_string();
    let errno = e.raw_os_error().unwrap_or(0);
    let text = error_log::my_strerror(&e);
    thd.my_error(code, &[(&path).into(), errno.into(), (&text).into()])
}

/// One `acquire` for each kind of object.
macro_rules! typed {
    ($variant:ident, $t:ty) => {
        impl TryFrom<Object> for Arc<$t> {
            type Error = ();
            fn try_from(object: Object) -> Result<Arc<$t>, ()> {
                match object {
                    Object::$variant(o) => Ok(o),
                    _ => Err(()),
                }
            }
        }
        impl From<Arc<$t>> for Object {
            fn from(object: Arc<$t>) -> Object {
                Object::$variant(object)
            }
        }
    };
}
typed!(Schema, Schema);
typed!(Table, Table);
typed!(View, View);
typed!(Tablespace, Tablespace);
typed!(Routine, Routine);
typed!(Event, Event);

impl DictionaryClient {
    /// The session's own change of the object, if there is one.
    fn uncommitted(thd: &mut Thd, kind: Kind, id: ObjectId) -> Option<Change> {
        let changes = &thd.slot::<DictionaryClient>().uncommitted;
        changes.iter().find(|c| c.target() == (kind, id)).cloned()
    }

    /// `acquire(id)`: the object as this session sees it.
    pub fn acquire_by_id(thd: &mut Thd, kind: Kind, id: ObjectId) -> Result<Option<Object>, Reported> {
        match Self::uncommitted(thd, kind, id) {
            Some(Change::Store(object)) => Ok(Some(object)),
            Some(Change::Drop(..)) => Ok(None),
            None => dictionary().get(kind, id).map_err(|e| report(thd, e)),
        }
    }

    fn find_id(thd: &mut Thd, key: &NameKey) -> Option<ObjectId> {
        let changes = &thd.slot::<DictionaryClient>().uncommitted;
        let own = changes.iter().find_map(|c| match c {
            Change::Store(o) => (entry_key(o.kind(), &Entry::of(o)) == *key).then(|| o.id()),
            Change::Drop(..) => None,
        });
        if own.is_some() {
            return own;
        }
        let id = dictionary().find_id(key)?;
        // The session has dropped it or given it another name.
        let changed = changes.iter().any(|c| c.target() == (key.kind, id));
        (!changed).then_some(id)
    }

    fn acquire(thd: &mut Thd, key: &NameKey) -> Result<Option<Object>, Reported> {
        match Self::find_id(thd, key) {
            Some(id) => Self::acquire_by_id(thd, key.kind, id),
            None => Ok(None),
        }
    }

    fn acquire_in_schema(
        thd: &mut Thd,
        schema: &str,
        kind: Kind,
        routine: Option<EnumRoutineType>,
        name: &str,
    ) -> Result<Option<Object>, Reported> {
        let key = name_key(Kind::Schema, 0, None, schema);
        match Self::find_id(thd, &key) {
            Some(schema_id) => Self::acquire(thd, &name_key(kind, schema_id, routine, name)),
            None => Ok(None),
        }
    }

    pub fn acquire_schema(thd: &mut Thd, name: &str) -> Result<Option<Arc<Schema>>, Reported> {
        let object = Self::acquire(thd, &name_key(Kind::Schema, 0, None, name))?;
        Ok(object.and_then(|o| o.try_into().ok()))
    }

    pub fn acquire_tablespace(thd: &mut Thd, name: &str) -> Result<Option<Arc<Tablespace>>, Reported> {
        let object = Self::acquire(thd, &name_key(Kind::Tablespace, 0, None, name))?;
        Ok(object.and_then(|o| o.try_into().ok()))
    }

    /// A table or a view.
    pub fn acquire_abstract_table(thd: &mut Thd, schema: &str, name: &str) -> Result<Option<AbstractTable>, Reported> {
        let object = Self::acquire_in_schema(thd, schema, Kind::AbstractTable, None, name)?;
        Ok(match object {
            Some(Object::Table(t)) => Some(AbstractTable::Table(t)),
            Some(Object::View(v)) => Some(AbstractTable::View(v)),
            _ => None,
        })
    }

    /// `None` for a view, too.
    pub fn acquire_table(thd: &mut Thd, schema: &str, name: &str) -> Result<Option<Arc<Table>>, Reported> {
        match Self::acquire_abstract_table(thd, schema, name)? {
            Some(AbstractTable::Table(t)) => Ok(Some(t)),
            _ => Ok(None),
        }
    }

    pub fn acquire_view(thd: &mut Thd, schema: &str, name: &str) -> Result<Option<Arc<View>>, Reported> {
        match Self::acquire_abstract_table(thd, schema, name)? {
            Some(AbstractTable::View(v)) => Ok(Some(v)),
            _ => Ok(None),
        }
    }

    pub fn acquire_routine(
        thd: &mut Thd,
        schema: &str,
        routine_type: EnumRoutineType,
        name: &str,
    ) -> Result<Option<Arc<Routine>>, Reported> {
        let object = Self::acquire_in_schema(thd, schema, Kind::Routine, Some(routine_type), name)?;
        Ok(object.and_then(|o| o.try_into().ok()))
    }

    pub fn acquire_event(thd: &mut Thd, schema: &str, name: &str) -> Result<Option<Arc<Event>>, Reported> {
        let object = Self::acquire_in_schema(thd, schema, Kind::Event, None, name)?;
        Ok(object.and_then(|o| o.try_into().ok()))
    }

    /// `store`: a new object, which gets its number. The caller has seen that the name is free.
    pub fn store(thd: &mut Thd, object: impl Into<Object>) -> Result<ObjectId, Reported> {
        let mut object = object.into();
        assert_eq!(object.id(), INVALID_OBJECT_ID, "a stored object is changed by `update`");
        let entry = Entry::of(&object);
        if Self::find_id(thd, &entry_key(object.kind(), &entry)).is_some() {
            let name = format!("{}-{}", entry.schema_id, entry.name);
            let args = [(&name).into(), "name".into()];
            return Err(thd.my_error(ER_DUP_ENTRY, &args));
        }
        Self::check_can_store(thd)?;
        let id = dictionary().new_id(object.kind());
        object.set_id(id);
        thd.slot::<DictionaryClient>().uncommitted.push(Change::Store(object));
        Ok(id)
    }

    /// The error that storing an object would give where the engine changes nothing. The rows are written at the commit, which is too late
    /// for what an engine would have to undo.
    pub fn check_can_store(thd: &mut Thd) -> Result<(), Reported> {
        if dictionary().tables().is_some_and(|t| !t.can_be_changed()) {
            let text = "InnoDB: Running in read-only mode";
            thd.push_warning_text(Severity::Warning, ER_READ_ONLY_MODE, text.into());
            return Err(thd.my_error(ER_READ_ONLY_MODE, &[]));
        }
        Ok(())
    }

    /// `update`: the object takes the place of the one with its number; the name may be another.
    pub fn update(thd: &mut Thd, object: impl Into<Object>) {
        let object = object.into();
        assert_ne!(object.id(), INVALID_OBJECT_ID, "a new object is stored by `store`");
        Self::register(thd, Change::Store(object));
    }

    pub fn drop(thd: &mut Thd, kind: Kind, id: ObjectId) {
        Self::register(thd, Change::Drop(kind, id));
    }

    fn register(thd: &mut Thd, change: Change) {
        let changes = &mut thd.slot::<DictionaryClient>().uncommitted;
        match changes.iter_mut().find(|c| c.target() == change.target()) {
            Some(old) => *old = change,
            None => changes.push(change),
        }
    }

    /// `commit_modified_objects`, and in MySQL's place of it the commit of the dictionary's tables: from now on all
    /// sessions see the changes, and they outlast a crash.
    pub fn commit_modified_objects(thd: &mut Thd) -> Result<(), Reported> {
        Self::end_prepared(thd, true)?;
        Self::store_modified_objects(thd, None)?;
        ha_post_ddl(thd, true);
        Ok(())
    }

    /// As `commit_modified_objects`, for a statement that the binary log gets with its `query_id` as xid: after a crash the changes are there if the
    /// log has it. The commit is that of the log, `end_prepared`, or the end of the statement.
    pub fn prepare_modified_objects(thd: &mut Thd) -> Result<(), Reported> {
        Self::end_prepared(thd, true)?;
        let xid = thd.query_id;
        Self::store_modified_objects(thd, Some(xid))?;
        if !Self::is_prepared(thd) {
            ha_post_ddl(thd, true);
        }
        Ok(())
    }

    fn store_modified_objects(thd: &mut Thd, xid: Option<u64>) -> Result<(), Reported> {
        let changes = std::mem::take(&mut thd.slot::<DictionaryClient>().uncommitted);
        if changes.is_empty() {
            return Ok(());
        }
        let of = thd.shared.thread_id;
        let objects = changes.iter().map(Change::target).collect();
        let all_new = changes.iter().all(|c| dictionary().is_new(c));
        let prepared = dictionary().commit(changes, of, xid).map_err(|e| report(thd, e))?;
        thd.slot::<DictionaryClient>().prepared = prepared.map(|transaction| PreparedChanges {
            transaction,
            objects,
            all_new,
        });
        Ok(())
    }

    pub fn is_prepared(thd: &mut Thd) -> bool {
        thd.slot::<DictionaryClient>().prepared.is_some()
    }

    /// The end of what `prepare_modified_objects` has begun, if there is something
    pub fn end_prepared(thd: &mut Thd, commits: bool) -> Result<(), Reported> {
        let Some(prepared) = thd.slot::<DictionaryClient>().prepared.take() else {
            return Ok(());
        };
        let commits = commits || !prepared.all_new;
        let ended = prepared.transaction.end(commits);
        dictionary().end_prepared(&prepared.objects, commits);
        ha_post_ddl(thd, commits);
        ended.map_err(|e| report(thd, e))
    }

    /// `rollback_modified_objects`
    pub fn rollback_modified_objects(thd: &mut Thd) {
        let _ = Self::end_prepared(thd, false);
        thd.slot::<DictionaryClient>().uncommitted.clear();
        ha_post_ddl(thd, false);
    }

    pub fn has_modified_objects(thd: &mut Thd) -> bool {
        !thd.slot::<DictionaryClient>().uncommitted.is_empty()
    }

    /// The names and numbers of the objects that fit, as this session sees them, in the order of the numbers.
    fn entries(thd: &mut Thd, kind: Kind, fits: impl Fn(&Entry) -> bool) -> Vec<Entry> {
        let changes = &thd.slot::<DictionaryClient>().uncommitted;
        let changed = |e: &Entry| changes.iter().any(|c| c.target() == (kind, e.id));
        let mut found = dictionary().entries(kind, |e| fits(e) && !changed(e));
        let own = changes.iter().filter_map(|c| match c {
            Change::Store(o) if o.kind() == kind => Some(Entry::of(o)),
            _ => None,
        });
        found.extend(own.filter(|e| fits(e)));
        found.sort_by_key(|e| e.id);
        found
    }

    /// `fetch_global_component_names`: all schemas or tablespaces.
    pub fn fetch_global_component_names(thd: &mut Thd, kind: Kind) -> Vec<String> {
        Self::entries(thd, kind, |_| true).into_iter().map(|e| e.name).collect()
    }

    /// `fetch_schema_component_names`; of the tables those that a user may see.
    pub fn fetch_schema_component_names(thd: &mut Thd, schema_id: ObjectId, kind: Kind) -> Vec<String> {
        let fits = |e: &Entry| e.schema_id == schema_id && e.hidden == TableHidden::Visible;
        Self::entries(thd, kind, fits).into_iter().map(|e| e.name).collect()
    }

    /// The tables of a schema that only the engine sees and whose names begin so
    pub fn fetch_tables_hidden_by_se(
        thd: &mut Thd,
        schema_id: ObjectId,
        prefix: &str,
    ) -> Result<Vec<Arc<Table>>, Reported> {
        let fits =
            |e: &Entry| e.schema_id == schema_id && e.hidden == TableHidden::HiddenSe && e.name.starts_with(prefix);
        let found = Self::entries(thd, Kind::AbstractTable, fits);
        let mut tables = Vec::with_capacity(found.len());
        for entry in found {
            if let Some(Object::Table(table)) = Self::acquire_by_id(thd, Kind::AbstractTable, entry.id)? {
                tables.push(table);
            }
        }
        Ok(tables)
    }

    /// `fetch_schema_table_names_not_hidden_by_se`, with whether it is a view.
    pub fn fetch_schema_table_names_not_hidden_by_se(thd: &mut Thd, schema_id: ObjectId) -> Vec<(String, bool)> {
        let fits = |e: &Entry| e.schema_id == schema_id && e.hidden != TableHidden::HiddenSe;
        let found = Self::entries(thd, Kind::AbstractTable, fits).into_iter();
        found.map(|e| (e.name, e.is_view)).collect()
    }

    /// `fetch_global_components`: all objects of a kind, of all schemas.
    pub fn fetch_components(thd: &mut Thd, kind: Kind) -> Result<Vec<Object>, Reported> {
        let found = Self::entries(thd, kind, |_| true);
        let mut objects = Vec::with_capacity(found.len());
        for entry in found {
            objects.extend(Self::acquire_by_id(thd, kind, entry.id)?);
        }
        Ok(objects)
    }

    /// `fetch_schema_components`: the objects themselves, hidden ones too.
    pub fn fetch_schema_components(thd: &mut Thd, schema_id: ObjectId, kind: Kind) -> Result<Vec<Object>, Reported> {
        let found = Self::entries(thd, kind, |e| e.schema_id == schema_id);
        let mut objects = Vec::with_capacity(found.len());
        for entry in found {
            objects.extend(Self::acquire_by_id(thd, kind, entry.id)?);
        }
        Ok(objects)
    }

    /// `fetch_tablespace_table_refs`: the schemas' numbers and the names of the tables in a tablespace that tables share. Those
    /// that only the engine sees are among them only for `Tablespace::is_empty` (`hidden`).
    pub fn fetch_tablespace_table_refs(
        thd: &mut Thd,
        tablespace_id: ObjectId,
        hidden: bool,
    ) -> Vec<(ObjectId, String)> {
        let fits = |e: &Entry| e.tablespace_id == tablespace_id && (hidden || e.hidden != TableHidden::HiddenSe);
        let found = Self::entries(thd, Kind::AbstractTable, fits).into_iter();
        found.map(|e| (e.schema_id, e.name)).collect()
    }

    /// `get_table_name_by_se_private_id`: the schema's number and the name of the table.
    pub fn get_table_name_by_se_private_id(
        thd: &mut Thd,
        engine: &str,
        se_private_id: ObjectId,
    ) -> Option<(ObjectId, String)> {
        let fits = |e: &Entry| e.se_private_id == se_private_id && e.engine == engine;
        let found = Self::entries(thd, Kind::AbstractTable, fits);
        found.into_iter().next().map(|e| (e.schema_id, e.name))
    }

    /// `fetch_fk_children_uncached`, and what `Table::reload_foreign_key_parents` adds to it: the foreign keys that refer
    /// to this table, of all tables and by the names of these.
    pub fn fetch_foreign_key_parents(
        thd: &mut Thd,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ForeignKeyParent>, Reported> {
        let same = |a: &str, b: &str| name_for_key(Kind::AbstractTable, a) == name_for_key(Kind::AbstractTable, b);
        let fits = |e: &Entry| e.references.iter().any(|(s, t)| same(s, schema) && same(t, table));
        let mut parents = Vec::new();
        for entry in Self::entries(thd, Kind::AbstractTable, |e| !e.is_view && fits(e)) {
            let Some(Object::Table(child)) = Self::acquire_by_id(thd, Kind::AbstractTable, entry.id)? else {
                continue;
            };
            let to_this = |f: &&ForeignKey| {
                same(&f.referenced_table_schema_name, schema) && same(&f.referenced_table_name, table)
            };
            parents.extend(child.foreign_keys.iter().filter(to_this).map(|f| ForeignKeyParent {
                child_schema_name: child.schema_ref.clone(),
                child_table_name: child.name.clone(),
                fk_name: f.name.clone(),
                unique_constraint_name: f.unique_constraint_name.clone(),
                update_rule: f.update_rule,
                delete_rule: f.delete_rule,
            }));
        }
        parents.sort_by(|a, b| {
            let key = |p: &ForeignKeyParent| {
                (
                    p.child_schema_name.clone(),
                    p.child_table_name.clone(),
                    p.fk_name.clone(),
                )
            };
            key(a).cmp(&key(b))
        });
        Ok(parents)
    }

    /// `fetch_referencing_views_object_id`: the numbers of the views that read this table or view.
    pub fn fetch_referencing_views_object_id(thd: &mut Thd, schema: &str, table: &str) -> Vec<ObjectId> {
        let same = |a: &str, b: &str| name_for_key(Kind::AbstractTable, a) == name_for_key(Kind::AbstractTable, b);
        let fits = |e: &Entry| e.is_view && e.references.iter().any(|(s, t)| same(s, schema) && same(t, table));
        Self::entries(thd, Kind::AbstractTable, fits)
            .into_iter()
            .map(|e| e.id)
            .collect()
    }

    /// `check_foreign_key_exists`, `check_constraint_exists`: a name of a constraint is used once in a schema.
    pub fn constraint_exists(
        thd: &mut Thd,
        schema_id: ObjectId,
        has: impl Fn(&Table) -> bool,
    ) -> Result<bool, Reported> {
        let tables = Self::fetch_schema_components(thd, schema_id, Kind::AbstractTable)?;
        Ok(tables.iter().any(|o| matches!(o, Object::Table(t) if has(t))))
    }

    /// `is_user_definer<Event>`, `<View>`, `<Routine>`, `<Trigger>`
    pub fn is_user_definer(thd: &mut Thd, user: &str, host: &str) -> Result<[bool; 4], Reported> {
        dictionary().is_user_definer(user, host).map_err(|e| report(thd, e))
    }

    /// `get_table_name_by_trigger_name`
    pub fn get_table_name_by_trigger_name(
        thd: &mut Thd,
        schema_id: ObjectId,
        trigger: &str,
    ) -> Result<Option<String>, Reported> {
        let same =
            |t: &Trigger| name_for_key(Kind::AbstractTable, &t.name) == name_for_key(Kind::AbstractTable, trigger);
        let tables = Self::fetch_schema_components(thd, schema_id, Kind::AbstractTable)?;
        Ok(tables.into_iter().find_map(|o| match o {
            Object::Table(t) if t.triggers.iter().any(same) => Some(t.name.clone()),
            _ => None,
        }))
    }
}

// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/cache/shared_dictionary_cache.cc, sql/dd/impl/cache/shared_multi_map.cc,
// sql/dd/impl/tables/…_table.cc (update_object_key).

//! The dictionary of the server: the names and numbers of all committed objects, and the objects that were asked for
//! last. Locks on names (MDL) keep two sessions from changing the same object; this only keeps the maps whole.

use super::storage_adapter::*;
use crate::object_id::ObjectId;
use crate::types::{EnumRoutineType, Table};
use parking_lot::{Mutex, RwLock};
use session::GLOBAL;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// Each kind has its limit (`Shared_dictionary_cache::init`); an object that somebody holds stays alive beyond it.
struct Cached {
    objects: HashMap<ObjectId, (Object, u64)>,
    capacity: usize,
}

#[derive(Default)]
struct Names {
    by_name: HashMap<NameKey, ObjectId>,
    /// In the order of the numbers.
    entries: BTreeMap<(Kind, ObjectId), Entry>,
}

pub struct Dictionary {
    storage: Box<dyn StorageAdapter>,
    names: RwLock<Names>,
    cached: [Mutex<Cached>; Kind::ALL.len()],
    /// Counts the uses, so that the object not used for the longest time goes first.
    clock: AtomicU64,
    next_id: [AtomicU64; Kind::ALL.len()],
    /// What transactions that are not yet committed have stored
    prepared: Mutex<Vec<Object>>,
}

static DICTIONARY: OnceLock<Dictionary> = OnceLock::new();

/// `Dictionary_impl::instance`. There is one from `dd::init` on.
pub fn dictionary() -> &'static Dictionary {
    DICTIONARY.get().expect("dd::init has been called")
}

/// Makes this the dictionary of the server; the one there is stays, if there is one.
pub fn set_dictionary(dictionary: Dictionary) {
    let _ = DICTIONARY.set(dictionary);
}

/// Counts the changes that were committed: what was read from the dictionary before is still true while this is the same.
pub fn version() -> u64 {
    VERSION.load(Relaxed)
}

static VERSION: AtomicU64 = AtomicU64::new(0);

/// `name.casedn` of the collation that the names of these objects are compared in: file names as the file system tells
/// them apart, tablespaces exactly, routines and events in any case.
pub fn name_for_key(kind: Kind, name: &str) -> Vec<u8> {
    let exact = match kind {
        Kind::Schema | Kind::AbstractTable => GLOBAL.lower_case_table_names.get() == 0,
        Kind::Tablespace => true,
        Kind::Routine | Kind::Event => false,
    };
    if exact {
        return name.into();
    }
    // Two names are the same when their weights are.
    let mut weights =
        vec![0; system_charset_info.strnxfrmlen(name.chars().count() * system_charset_info.mbmaxlen as usize)];
    let len = system_charset_info.strnxfrm(&mut weights, name.chars().count() as u32, name.as_bytes(), 0);
    weights.truncate(len);
    weights
}

impl Dictionary {
    /// The tables that it lies in, if it does.
    pub(crate) fn tables(&self) -> Option<&super::DictionaryTables> {
        self.storage.tables()
    }

    /// Reads the names of all objects.
    pub fn new(storage: Box<dyn StorageAdapter>) -> Result<Dictionary, StorageError> {
        let entries = storage.entries()?;
        let capacity = |kind| match kind {
            Kind::Schema => GLOBAL.schema_definition_cache.get(),
            // shortcut: all of them, since `information_schema` reads every one and a file is slow; `max_connections` once they lie in InnoDB.
            Kind::AbstractTable => u32::MAX.into(),
            Kind::Tablespace => GLOBAL.tablespace_definition_cache.get(),
            Kind::Routine => GLOBAL.stored_program_definition_cache.get(),
            // STORED_PROGRAM_DEF_CACHE_DEFAULT
            Kind::Event => 256,
        };
        let cached = |kind| {
            Mutex::new(Cached {
                objects: HashMap::new(),
                capacity: capacity(kind) as usize,
            })
        };
        let dictionary = Dictionary {
            storage,
            names: RwLock::default(),
            cached: Kind::ALL.map(cached),
            clock: AtomicU64::new(0),
            next_id: Kind::ALL.map(|_| AtomicU64::new(1)),
            prepared: Mutex::default(),
        };
        for (kind, entry) in entries {
            dictionary.next_id(kind).fetch_max(entry.id + 1, Relaxed);
            dictionary.names.write().insert(kind, entry);
        }
        Ok(dictionary)
    }

    /// What the storage has now, and nothing else: it had only the dictionary's own tables before.
    pub(crate) fn reload(&self) -> Result<(), StorageError> {
        let entries = self.storage.entries()?;
        *self.names.write() = Names::default();
        self.reset_cache();
        for (kind, entry) in entries {
            self.next_id(kind).fetch_max(entry.id + 1, Relaxed);
            self.names.write().insert(kind, entry);
        }
        Ok(())
    }

    fn place(kind: Kind) -> usize {
        Kind::ALL.iter().position(|k| *k == kind).expect("it is one of all")
    }

    fn next_id(&self, kind: Kind) -> &AtomicU64 {
        &self.next_id[Self::place(kind)]
    }

    /// shortcut: a number that a dropped object had may come again after a restart; MySQL's tables count on. Good until
    /// something keeps a number beyond a restart.
    pub(crate) fn new_id(&self, kind: Kind) -> ObjectId {
        self.next_id(kind).fetch_add(1, Relaxed)
    }

    pub(crate) fn find_id(&self, key: &NameKey) -> Option<ObjectId> {
        self.names.read().by_name.get(key).copied()
    }

    /// Reads one committed object, from memory if it is there.
    pub fn get(&self, kind: Kind, id: ObjectId) -> Result<Option<Object>, StorageError> {
        if !self.names.read().entries.contains_key(&(kind, id)) {
            return Ok(None);
        }
        let now = self.clock.fetch_add(1, Relaxed);
        if let Some((object, used)) = self.cached[Self::place(kind)].lock().objects.get_mut(&id) {
            *used = now;
            return Ok(Some(object.clone()));
        }
        let prepared = self.prepared.lock();
        let found = prepared.iter().find(|o| (o.kind(), o.id()) == (kind, id)).cloned();
        drop(prepared);
        let object = match found {
            Some(object) => object,
            None => self.storage.read(kind, id)?,
        };
        self.keep(&object);
        Ok(Some(object))
    }

    fn keep(&self, object: &Object) {
        let mut cached = self.cached[Self::place(object.kind())].lock();
        if cached.objects.len() >= cached.capacity.max(1) {
            let oldest = cached.objects.iter().min_by_key(|(_, (_, used))| *used).map(|o| *o.0);
            oldest.and_then(|id| cached.objects.remove(&id));
        }
        let now = self.clock.fetch_add(1, Relaxed);
        cached.objects.insert(object.id(), (object.clone(), now));
    }

    /// The entries of a kind that fit, by number.
    pub(crate) fn entries(&self, kind: Kind, fits: impl Fn(&Entry) -> bool) -> Vec<Entry> {
        let names = self.names.read();
        let all = names.entries.range((kind, 0)..=(kind, ObjectId::MAX));
        all.map(|e| e.1).filter(|e| fits(e)).cloned().collect()
    }

    /// `get_table_by_se_private_id`, `get_table_by_partition_se_private_id`, for the engine itself: the committed table that has this number of
    /// the engine's, or has a partition with it.
    pub fn table_by_se_private_id(&self, engine: &str, se_private_id: ObjectId) -> Option<Arc<Table>> {
        let fits = |e: &Entry| {
            e.engine == engine && (e.se_private_id == se_private_id || e.partition_ids.contains(&se_private_id))
        };
        let found = self.entries(Kind::AbstractTable, fits).into_iter().next()?;
        match self.get(Kind::AbstractTable, found.id) {
            Ok(Some(Object::Table(t))) => Some(t),
            _ => None,
        }
    }

    /// The committed table with this name, for the engine itself
    pub fn table_by_name(&self, schema: &str, name: &str) -> Result<Option<Arc<Table>>, StorageError> {
        let schema = self.find_id(&name_key(Kind::Schema, 0, None, schema));
        let id = schema.and_then(|s| self.find_id(&name_key(Kind::AbstractTable, s, None, name)));
        match id.map(|id| self.get(Kind::AbstractTable, id)).transpose()?.flatten() {
            Some(Object::Table(t)) => Ok(Some(t)),
            _ => Ok(None),
        }
    }

    /// [`StorageAdapter::is_user_definer`]
    pub fn is_user_definer(&self, user: &str, host: &str) -> Result<[bool; 4], StorageError> {
        self.storage.is_user_definer(&format!("{user}@{host}"))
    }

    /// Stores the changes of a session, then shows them to all. What is only prepared then is hidden by the locks on the names, and its reader
    /// must not ask the tables.
    pub(crate) fn commit(
        &self,
        changes: Vec<Change>,
        of: u32,
        xid: Option<u64>,
    ) -> Result<Option<Prepared>, StorageError> {
        let prepared = self.storage.commit(&changes, of, xid)?;
        let mut names = self.names.write();
        VERSION.fetch_add(1, Relaxed);
        for change in changes {
            let (kind, id) = change.target();
            names.remove(kind, id);
            self.cached[Self::place(kind)].lock().objects.remove(&id);
            if let Change::Store(mut object) = change {
                // As the next reader of the tables would find it. The storage may have the table as well, and then this copies it.
                if let Object::Table(table) = &mut object
                    && !table.has_sorted_constraints()
                {
                    Arc::make_mut(table).sort_constraints();
                }
                names.insert(kind, Entry::of(&object));
                self.keep(&object);
                if prepared.is_some() {
                    self.prepared.lock().push(object);
                }
            }
        }
        Ok(prepared)
    }

    /// The transaction that these objects were prepared in has ended.
    pub(crate) fn end_prepared(&self, objects: &[(Kind, ObjectId)], committed: bool) {
        if !committed {
            let mut names = self.names.write();
            VERSION.fetch_add(1, Relaxed);
            for &(kind, id) in objects {
                names.remove(kind, id);
                self.cached[Self::place(kind)].lock().objects.remove(&id);
                self.storage.forget(kind, id);
            }
        }
        self.prepared.lock().retain(|o| !objects.contains(&(o.kind(), o.id())));
    }

    /// `false`: a change of an object that was there before, which cannot be taken back here.
    pub(crate) fn is_new(&self, change: &Change) -> bool {
        matches!(change, Change::Store(_)) && !self.names.read().entries.contains_key(&change.target())
    }

    /// `Shared_dictionary_cache::reset`: forgets what can be read again.
    pub fn reset_cache(&self) {
        self.cached.iter().for_each(|c| c.lock().objects.clear());
    }
}

/// `update_name_key`
pub(crate) fn entry_key(kind: Kind, entry: &Entry) -> NameKey {
    name_key(kind, entry.schema_id, entry.routine_type, &entry.name)
}

pub(crate) fn name_key(kind: Kind, schema_id: ObjectId, routine_type: Option<EnumRoutineType>, name: &str) -> NameKey {
    NameKey {
        kind,
        schema_id,
        routine_type,
        name: name_for_key(kind, name),
    }
}

impl Names {
    fn insert(&mut self, kind: Kind, entry: Entry) {
        self.by_name.insert(entry_key(kind, &entry), entry.id);
        self.entries.insert((kind, entry.id), entry);
    }

    fn remove(&mut self, kind: Kind, id: ObjectId) {
        if let Some(entry) = self.entries.remove(&(kind, id)) {
            let key = entry_key(kind, &entry);
            // A name may have gone to another object in the same transaction.
            if self.by_name.get(&key) == Some(&id) {
                self.by_name.remove(&key);
            }
        }
    }
}

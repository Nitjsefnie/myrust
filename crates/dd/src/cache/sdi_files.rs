// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/sdi_file.cc, as far as MySQL has this.

//! The dictionary as files: `#dd/KIND_ID.sdi` in the data directory, one for each object. The text is MySQL's SDI, in an
//! object with what MySQL's leaves out.
//!
//! A transaction writes its new files as `….new` and then `#dd/commit`, which lists what is to be renamed and removed.
//! From that moment on the transaction is done: whoever finds the list, after a crash, does the rest.

use super::storage_adapter::*;
use crate::object_id::ObjectId;
use crate::rj::{Json, Writer};
use crate::sdi::{NoTablespaces, SdiContext, SdiError, SdiField, SdiObject, deserialize, serialize};
use crate::types::*;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DIRECTORY: &str = "#dd";
const COMMIT: &str = "commit";

/// The kinds of files.
const NAMES: [(&str, Kind); 6] = [
    ("schema", Kind::Schema),
    ("table", Kind::AbstractTable),
    ("view", Kind::AbstractTable),
    ("tablespace", Kind::Tablespace),
    ("routine", Kind::Routine),
    ("event", Kind::Event),
];

pub struct SdiFiles {
    dir: PathBuf,
    /// Which of the two kinds of tables a number is.
    views: RwLock<Vec<ObjectId>>,
    /// The tablespaces by number, for the texts that name them.
    tablespaces: RwLock<HashMap<ObjectId, String>>,
}

impl SdiContext for SdiFiles {
    fn tablespace_name(&self, id: ObjectId) -> Option<String> {
        self.tablespaces.read().get(&id).cloned()
    }
    fn tablespace_id(&self, name: &str) -> Option<ObjectId> {
        let all = self.tablespaces.read();
        all.iter().find(|(_, n)| *n == name).map(|(id, _)| *id)
    }
}

fn type_name(object: &Object) -> &'static str {
    match object {
        Object::Schema(_) => "Schema",
        Object::Table(_) => "Table",
        Object::View(_) => "View",
        Object::Tablespace(_) => "Tablespace",
        Object::Routine(_) => "Routine",
        Object::Event(_) => "Event",
    }
}

fn read_error(path: &Path) -> impl Fn(io::Error) -> StorageError {
    move |e| StorageError::Read(path.into(), e)
}

fn write_error(path: &Path) -> impl Fn(io::Error) -> StorageError {
    move |e| StorageError::Write(path.into(), e)
}

/// So that the names in a directory are on the disk, too.
fn sync_directory(dir: &Path) -> Result<(), StorageError> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(write_error(dir))
}

fn write_file(path: &Path, text: &[u8]) -> Result<(), StorageError> {
    let written = File::create(path).and_then(|mut f| f.write_all(text).and_then(|()| f.sync_all()));
    written.map_err(write_error(path))
}

impl SdiFiles {
    /// For an empty data directory.
    pub fn create(datadir: &Path) -> Result<SdiFiles, StorageError> {
        let dir = datadir.join(DIRECTORY);
        fs::create_dir(&dir).map_err(write_error(&dir))?;
        sync_directory(datadir)?;
        SdiFiles::open(datadir)
    }

    pub fn open(datadir: &Path) -> Result<SdiFiles, StorageError> {
        let files = SdiFiles {
            dir: datadir.join(DIRECTORY),
            views: RwLock::default(),
            tablespaces: RwLock::default(),
        };
        files.finish_commit()?;
        Ok(files)
    }

    fn path(&self, kind: &str, id: ObjectId) -> PathBuf {
        self.dir.join(format!("{kind}_{id}.sdi"))
    }

    fn file_kind(&self, kind: Kind, id: ObjectId) -> &'static str {
        match kind {
            Kind::AbstractTable if self.views.read().contains(&id) => "view",
            _ => NAMES.iter().find(|n| n.1 == kind).expect("every kind has a name").0,
        }
    }

    /// Does what the list says, if there is one.
    fn finish_commit(&self) -> Result<(), StorageError> {
        let list = self.dir.join(COMMIT);
        let text = match fs::read_to_string(&list) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(StorageError::Read(list, e)),
        };
        for line in text.lines() {
            let missing_is_done = |path: &Path, done: io::Result<()>| match done {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(StorageError::Write(path.into(), e)),
                _ => Ok(()),
            };
            if let Some(name) = line.strip_prefix('+') {
                let path = self.dir.join(name);
                missing_is_done(&path, fs::rename(self.dir.join(format!("{name}.new")), &path))?;
            } else if let Some(name) = line.strip_prefix('-') {
                let path = self.dir.join(name);
                missing_is_done(&path, fs::remove_file(&path))?;
            }
        }
        sync_directory(&self.dir)?;
        fs::remove_file(&list).map_err(write_error(&list))
    }

    fn text(&self, object: &Object) -> Vec<u8> {
        let mut w = Writer::default();
        w.start_object();
        object.schema_id().write("schema_id", &mut w, self);
        let sdi = match object {
            Object::Schema(o) => serialize(type_name(object), &**o, self),
            Object::Table(o) => {
                o.triggers.write("triggers", &mut w, self);
                serialize(type_name(object), &**o, self)
            }
            Object::View(o) => serialize(type_name(object), &**o, self),
            Object::Tablespace(o) => serialize(type_name(object), &**o, self),
            Object::Routine(o) => serialize(type_name(object), &**o, self),
            Object::Event(o) => serialize(type_name(object), &**o, self),
        };
        w.key("sdi");
        w.raw(&sdi);
        w.end_object();
        w.into_bytes()
    }

    fn read_file(&self, path: &Path, kind: &str, id: ObjectId) -> Result<Object, StorageError> {
        let text = fs::read(path).map_err(read_error(path))?;
        self.object(&text, kind, id)
            .map_err(|e| StorageError::Invalid(path.into(), e))
    }

    fn object(&self, text: &[u8], kind: &str, id: ObjectId) -> Result<Object, SdiError> {
        // The SDI stands at the end, as it is.
        let key = b"\"sdi\":";
        let doc = Json::parse(text).ok_or(SdiError::Invalid)?;
        let schema_id = u64::read(&doc, "schema_id", &NoTablespaces).ok_or(SdiError::Invalid)?;
        let sdi = text
            .windows(key.len())
            .position(|w| w == key)
            .and_then(|at| text.get(at + key.len()..text.len() - 1))
            .ok_or(SdiError::Invalid)?;
        fn of<T: SdiObject>(name: &str, sdi: &[u8], files: &SdiFiles) -> Result<T, SdiError> {
            deserialize(name, sdi, files)
        }
        Ok(match kind {
            "schema" => Object::Schema(Arc::new(Schema {
                id,
                ..of("Schema", sdi, self)?
            })),
            "table" => Object::Table(Arc::new(Table {
                id,
                schema_id,
                triggers: SdiField::read(&doc, "triggers", self).ok_or(SdiError::Invalid)?,
                ..of("Table", sdi, self)?
            })),
            "view" => Object::View(Arc::new(View {
                id,
                schema_id,
                ..of("View", sdi, self)?
            })),
            "tablespace" => Object::Tablespace(Arc::new(Tablespace {
                id,
                ..of("Tablespace", sdi, self)?
            })),
            "routine" => Object::Routine(Arc::new(Routine {
                id,
                schema_id,
                ..of("Routine", sdi, self)?
            })),
            _ => Object::Event(Arc::new(Event {
                id,
                schema_id,
                ..of("Event", sdi, self)?
            })),
        })
    }
}

impl StorageAdapter for SdiFiles {
    fn entries(&self) -> Result<Vec<(Kind, Entry)>, StorageError> {
        let mut files = Vec::new();
        for file in fs::read_dir(&self.dir).map_err(read_error(&self.dir))? {
            let path = file.map_err(read_error(&self.dir))?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            // What a transaction left that was never committed.
            if name.ends_with(".new") {
                fs::remove_file(&path).map_err(write_error(&path))?;
                continue;
            }
            let parts = name.strip_suffix(".sdi").and_then(|n| n.rsplit_once('_'));
            let Some((kind, Ok(id))) = parts.map(|(k, id)| (k, id.parse())) else {
                continue;
            };
            if let Some(place) = NAMES.iter().position(|n| n.0 == kind) {
                files.push((place, id, path));
            }
        }
        // The tables name tablespaces.
        files.sort_unstable_by_key(|f| (NAMES[f.0].0 != "tablespace", f.0, f.1));
        let mut entries = Vec::with_capacity(files.len());
        for (place, id, path) in files {
            let (name, kind) = NAMES[place];
            let object = self.read_file(&path, name, id)?;
            if name == "view" {
                self.views.write().push(id);
            }
            if name == "tablespace" {
                self.tablespaces.write().insert(id, object.name().into());
            }
            entries.push((kind, Entry::of(&object)));
        }
        Ok(entries)
    }

    fn read(&self, kind: Kind, id: ObjectId) -> Result<Object, StorageError> {
        let name = self.file_kind(kind, id);
        self.read_file(&self.path(name, id), name, id)
    }

    fn commit(&self, changes: &[Change], _of: u32, _xid: Option<u64>) -> Result<Option<Prepared>, StorageError> {
        for change in changes {
            match change {
                Change::Store(Object::Tablespace(t)) => {
                    self.tablespaces.write().insert(t.id, t.name.clone());
                }
                Change::Store(Object::View(v)) if !self.views.read().contains(&v.id) => self.views.write().push(v.id),
                _ => {}
            }
        }
        let mut list = String::new();
        for change in changes {
            let (kind, id) = change.target();
            let name = format!("{}_{id}.sdi", self.file_kind(kind, id));
            match change {
                Change::Store(object) => {
                    write_file(&self.dir.join(format!("{name}.new")), &self.text(object))?;
                    list += &format!("+{name}\n");
                }
                Change::Drop(..) => list += &format!("-{name}\n"),
            }
        }
        let new = self.dir.join("commit.new");
        write_file(&new, list.as_bytes())?;
        sync_directory(&self.dir)?;
        let commit = self.dir.join(COMMIT);
        fs::rename(&new, &commit).map_err(write_error(&commit))?;
        sync_directory(&self.dir)?;
        self.finish_commit()?;
        for change in changes {
            if let Change::Drop(kind, id) = change {
                match kind {
                    Kind::Tablespace => drop(self.tablespaces.write().remove(id)),
                    Kind::AbstractTable => self.views.write().retain(|v| v != id),
                    _ => {}
                }
            }
        }
        Ok(None)
    }
}

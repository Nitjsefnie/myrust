// Copyright (c) 2026, the myrust contributors.

//! What MySQL 9.7.4 stored for the tables of `tables.sql` (written by tools/sdi_cases.py) is read and written again.

use dd::sdi::{SdiContext, deserialize, serialize};
use dd::{ObjectId, Table, Tablespace};
use std::cell::RefCell;

/// Numbers the tablespaces as they come.
#[derive(Default)]
struct Names(RefCell<Vec<String>>);

impl SdiContext for Names {
    fn tablespace_name(&self, id: ObjectId) -> Option<String> {
        self.0.borrow().get(id as usize).cloned()
    }
    fn tablespace_id(&self, name: &str) -> Option<ObjectId> {
        self.0.borrow_mut().push(name.into());
        Some(self.0.borrow().len() as ObjectId - 1)
    }
}

#[test]
fn stored_tables_are_read_and_written_the_same() {
    let names = Names::default();
    for line in include_str!("sdi.tsv").lines() {
        let (name, sdi) = line.split_once('\t').unwrap();
        let table: Table = deserialize("Table", sdi.as_bytes(), &names).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!((table.name.as_str(), table.schema_ref.as_str()), (name, "sdi"));
        let again = String::from_utf8(serialize("Table", &table, &names)).unwrap();
        let first = again.bytes().zip(sdi.bytes()).position(|(a, b)| a != b);
        let near = |t: &str| {
            first.map(|i| {
                t.as_bytes()[i.saturating_sub(40)..]
                    .iter()
                    .take(80)
                    .map(|b| *b as char)
                    .collect::<String>()
            })
        };
        assert_eq!(near(&again), near(sdi), "{name}");
        assert_eq!(again.len(), sdi.len(), "{name}");
    }
}

#[test]
fn a_tablespace_too() {
    let sdi = r#"{"mysqld_version_id":90704,"dd_version":90200,"sdi_version":80019,"dd_object_type":"Tablespace","dd_object":{"name":"sdi/no_key","comment":"","options":"autoextend_size=0;encryption=N;","se_private_data":"flags=16417;id=226;server_version=90704;space_version=1;state=normal;","engine":"InnoDB","engine_attribute":"","files":[{"ordinal_position":1,"filename":"./sdi/no_key.ibd","se_private_data":"id=226;"}]}}"#;
    let space: Tablespace = deserialize("Tablespace", sdi.as_bytes(), &Names::default()).unwrap();
    assert_eq!(space.se_private_data.get::<u32>("flags"), Some(16417));
    assert_eq!(serialize("Tablespace", &space, &Names::default()), sdi.as_bytes());
}

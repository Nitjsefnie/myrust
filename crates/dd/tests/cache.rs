// Copyright (c) 2026, the myrust contributors.

//! Objects through a session, a transaction, a restart and a crash.

use dd::cache::{Change, Dictionary, Object, SdiFiles, StorageAdapter, dictionary, set_dictionary};
use dd::*;
use session::Thd;
use std::fs;
use std::sync::Arc;

type Client = DictionaryClient;

#[test]
fn objects_are_kept() {
    let dir = std::env::temp_dir().join(format!("myrust-dd-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    set_dictionary(Dictionary::new(Box::new(SdiFiles::create(&dir).unwrap())).unwrap_or_else(|e| panic!("{e:?}")));
    let (mut thd, mut other) = (Thd::new(1), Thd::new(2));

    let schema = Arc::new(Schema {
        name: "s".into(),
        default_collation_id: 255,
        ..Schema::default()
    });
    let schema_id = Client::store(&mut thd, schema.clone()).unwrap();
    assert!(Client::store(&mut thd, schema).is_err());
    let space = Client::store(
        &mut thd,
        Arc::new(Tablespace {
            name: "space".into(),
            ..Tablespace::default()
        }),
    )
    .unwrap();
    let table = |name: &str, parent: &str| {
        let mut table = Table {
            name: name.into(),
            schema_ref: "s".into(),
            schema_id,
            tablespace_id: TablespaceId(space),
            ..Table::default()
        };
        table.add_column().name = "a".into();
        table.triggers.push(Trigger {
            name: format!("on_{name}"),
            action_statement: b"SET @a = 1".into(),
            ..Trigger::default()
        });
        table.foreign_keys.push(ForeignKey {
            name: format!("fk_{name}"),
            referenced_table_schema_name: "s".into(),
            referenced_table_name: parent.into(),
            ..ForeignKey::default()
        });
        Arc::new(table)
    };
    let id = Client::store(&mut thd, table("t", "p")).unwrap();
    Client::store(&mut thd, table("T", "t")).unwrap();
    Client::store(
        &mut thd,
        Arc::new(View {
            name: "v".into(),
            schema_id,
            ..View::default()
        }),
    )
    .unwrap();
    // Nobody else sees it before the end of the transaction.
    assert!(Client::acquire_table(&mut thd, "s", "t").unwrap().is_some());
    assert!(Client::acquire_schema(&mut other, "s").unwrap().is_none());
    Client::commit_modified_objects(&mut thd).unwrap();
    let stored = Client::acquire_table(&mut other, "s", "t").unwrap().unwrap();
    assert_eq!(
        (stored.id, stored.schema_id, stored.tablespace_id.0),
        (id, schema_id, space)
    );
    assert!(Client::acquire_table(&mut other, "s", "v").unwrap().is_none());
    assert!(Client::acquire_view(&mut other, "s", "v").unwrap().is_some());
    let names = |thd: &mut Thd| Client::fetch_schema_component_names(thd, schema_id, Kind::AbstractTable);
    assert_eq!(names(&mut other), ["t", "T", "v"]);

    // Another name, and a drop: seen by the session, then taken back.
    let renamed = Table {
        name: "u".into(),
        ..(*stored).clone()
    };
    Client::update(&mut thd, Arc::new(renamed.clone()));
    assert!(Client::acquire_table(&mut thd, "s", "t").unwrap().is_none());
    let big = Client::acquire_table(&mut thd, "s", "T").unwrap().unwrap();
    Client::drop(&mut thd, Kind::AbstractTable, big.id);
    assert_eq!(
        (names(&mut thd).join(" "), names(&mut other).join(" ")),
        ("u v".into(), "t T v".into())
    );
    Client::rollback_modified_objects(&mut thd);
    assert_eq!(names(&mut thd), ["t", "T", "v"]);

    let parents = Client::fetch_foreign_key_parents(&mut thd, "s", "t").unwrap();
    assert_eq!((parents.len(), parents[0].child_table_name.as_str()), (1, "T"));
    let of_trigger = Client::get_table_name_by_trigger_name(&mut thd, schema_id, "on_T").unwrap();
    assert_eq!(of_trigger.as_deref(), Some("T"));

    // Read again from the files.
    dictionary().reset_cache();
    let again = Client::acquire_table(&mut other, "s", "t").unwrap().unwrap();
    assert_eq!(*again, *stored);
    let restarted = SdiFiles::open(&dir).unwrap();
    assert_eq!(restarted.entries().unwrap().len(), 5);

    // A crash after the list is written, and one before.
    restarted
        .commit(&[Change::Store(Object::Table(Arc::new(renamed)))])
        .unwrap();
    let files = dir.join("#dd");
    let file = files.join(format!("table_{id}.sdi"));
    let text = fs::read_to_string(&file).unwrap();
    fs::write(
        files.join(format!("table_{id}.sdi.new")),
        text.replace("\"name\":\"u\"", "\"name\":\"w\""),
    )
    .unwrap();
    fs::write(
        files.join("commit"),
        format!("+table_{id}.sdi\n-view_3.sdi\n-view_9.sdi\n"),
    )
    .unwrap();
    fs::write(files.join("table_7.sdi.new"), "half").unwrap();
    let names: Vec<String> = SdiFiles::open(&dir)
        .unwrap()
        .entries()
        .unwrap()
        .into_iter()
        .map(|e| e.1.name)
        .collect();
    assert_eq!(names, ["space", "s", "w", "T"]);
    assert!(!files.join("commit").exists() && !files.join("table_7.sdi.new").exists());
    fs::remove_dir_all(&dir).unwrap();
}

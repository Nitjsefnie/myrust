// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sp.cc (show_create_routine_from_dd_routine), sql/sql_trigger.cc (show_create_trigger_impl).

//! The result set of `SHOW CREATE PROCEDURE`, `FUNCTION`, `LIBRARY` and `TRIGGER`.

use dd::ObjectId;
use item::{Item, ItemId, Items};
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS};
use session::charset::CollationId;
use session::sys_vars::set_to_string;
use session::{Reported, SQL_MODE_NAMES, Thd};
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info};

/// `Item_empty_string(name, length)`: a column of text.
pub fn empty_string(items: &mut Items, name: &str, length: u32, cs: &'static CharsetInfo) -> ItemId {
    let mut item = Item::string(Vec::new(), cs, item::Derivation::Coercible);
    item.base.item_name.set(name.as_bytes());
    item.base.max_length = length * cs.mbmaxlen;
    item.base.nullable = false;
    item.base.fixed = true;
    items.add(item)
}

/// One row: the name, the SQL mode, the statement (in the character set it was made with), the names of the collations if it has any, and for a
/// trigger the time it was made.
pub fn show_create(
    thd: &mut Thd,
    protocol: &mut Protocol,
    (what, title): (&str, &str),
    name: &[u8],
    sql_mode: u64,
    (source, client): (Option<&[u8]>, Option<&'static CharsetInfo>),
    collations: Option<[ObjectId; 3]>,
    created: Option<u64>,
) -> Result<(), Reported> {
    // MySQL takes the length in bytes for a trigger.
    let name_length = if created.is_some() { 64 * 3 } else { 64 };
    const MY_CS_NAME_SIZE: u32 = 32;
    let mode = set_to_string(sql_mode, SQL_MODE_NAMES);
    let mut items = Items::default();
    let cs = system_charset_info;
    let names = collations.map(|ids| ids.map(|id| CollationId(id as u16).get()));
    let mut fields = vec![
        empty_string(&mut items, what, name_length, cs),
        empty_string(&mut items, "sql_mode", mode.len() as u32, cs),
        empty_string(&mut items, title, (source.map_or(0, <[u8]>::len) as u32).max(1024), cs),
    ];
    items[fields[2]].base.nullable = true;
    if names.is_some() {
        let titles = ["character_set_client", "collation_connection", "Database Collation"];
        fields.extend(titles.map(|title| empty_string(&mut items, title, MY_CS_NAME_SIZE, cs)));
    }
    if created.is_some() {
        let mut item = Item::null();
        item.base.set_data_type_timestamp(2);
        item.base.item_name.set(b"Created");
        item.base.nullable = false;
        fields.push(items.add(item));
    }
    items.send_result_metadata(thd, protocol, &fields, SEND_NUM_ROWS | SEND_EOF)?;
    protocol.start_row();
    protocol.store_string(name, cs);
    protocol.store_string(mode.as_bytes(), cs);
    match source {
        Some(source) => protocol.store_string(source, client.unwrap_or(cs)),
        // Who may only run the program does not see it.
        None => protocol.store_null(),
    }
    if let Some([client, connection, database]) = names {
        protocol.store_string(client.map_or("", |cs| cs.csname).as_bytes(), cs);
        protocol.store_string(connection.map_or("", |cs| cs.m_coll_name).as_bytes(), cs);
        protocol.store_string(database.map_or("", |cs| cs.m_coll_name).as_bytes(), cs);
    }
    if let Some(created) = created {
        let zone = thd.time_zone();
        let mut time = zone.gmt_sec_to_TIME((created / 1_000_000) as i64);
        time.second_part = (created % 1_000_000) as _;
        protocol.store_datetime(&time, 2);
    }
    protocol.end_row(thd)?;
    thd.my_eof();
    Ok(())
}

/// A column of text: its title, its width in characters, its value and the character set of that.
pub type ShownColumn<'a> = (&'a str, usize, &'a [u8], &'static CharsetInfo);

pub fn show_row(thd: &mut Thd, protocol: &mut Protocol, row: &[ShownColumn]) -> Result<(), Reported> {
    let mut items = Items::default();
    let field = |(name, length, ..): &ShownColumn| empty_string(&mut items, name, *length as u32, system_charset_info);
    let fields: Vec<ItemId> = row.iter().map(field).collect();
    items.send_result_metadata(thd, protocol, &fields, SEND_NUM_ROWS | SEND_EOF)?;
    protocol.start_row();
    for (_, _, value, cs) in row {
        protocol.store_string(value, cs);
    }
    protocol.end_row(thd)?;
    thd.my_eof();
    Ok(())
}
